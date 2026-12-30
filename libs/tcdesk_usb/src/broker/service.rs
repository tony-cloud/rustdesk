use super::*;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    thread,
};
use tokio::{
    sync::{oneshot, watch},
    task::JoinSet,
    time::{self, timeout},
};
use usb_tunnel_platform::{native_backend, Backend, Lease};

mod approval;

pub struct Service {
    stop: watch::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
    #[cfg(target_os = "linux")]
    termination: (signal_hook::SigId, Arc<std::sync::atomic::AtomicBool>),
}

#[cfg(target_os = "linux")]
impl Service {
    pub fn terminated(&self) -> bool {
        self.termination.1.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop.send_replace(());
        if self.thread.take().is_some_and(|join| join.join().is_err()) {
            log::error!("USB service stopped unexpectedly");
        }
        #[cfg(target_os = "linux")]
        signal_hook::low_level::unregister(self.termination.0);
    }
}

pub fn start() -> Option<Service> {
    // systemd uses SIGTERM. Let the Linux supervisor exit through its cleanup path.
    #[cfg(target_os = "linux")]
    let termination = {
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let id = signal_hook::flag::register(signal_hook::consts::SIGTERM, flag.clone())
            .map_err(|error| log::error!("Cannot arm USB shutdown: {error}"))
            .ok()?;
        (id, flag)
    };
    let (stop, stopped) = watch::channel(());
    let thread = thread::Builder::new()
        .name("usb-service".into())
        .spawn(move || {
            if let Err(error) = service_main(stopped) {
                log::error!("USB service unavailable: {error}");
            }
        })
        .map_err(|error| log::error!("Cannot start USB service: {error}"))
        .ok();
    Some(Service {
        stop,
        thread,
        #[cfg(target_os = "linux")]
        termination,
    })
}

struct State {
    backend: Arc<dyn Backend>,
    secret: Token,
    pending: Mutex<HashMap<Token, oneshot::Sender<(BoxStream, auth::Caller)>>>,
    ports: Mutex<HashSet<String>>,
    stop: watch::Receiver<()>,
}

#[tokio::main(flavor = "current_thread")]
async fn service_main(mut stop: watch::Receiver<()>) -> io::Result<()> {
    let mut listener: auth::Listener = auth::bind()?;
    let state = Arc::new(State {
        backend: native_backend(),
        secret: token()?,
        pending: Mutex::default(),
        ports: Mutex::default(),
        stop: stop.clone(),
    });
    let mut jobs = JoinSet::new();
    loop {
        // Once accept has a socket, let its identity check finish.
        while let Some(result) = jobs.try_join_next() {
            if let Err(error) = result {
                log::trace!("USB service connection stopped: {error}");
            }
        }
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            result = jobs.join_next(), if jobs.len() >= 128 => {
                if let Some(Err(error)) = result {
                    log::trace!("USB service connection stopped: {error}");
                }
            }
            accepted = listener.accept(), if jobs.len() < 128 => match accepted {
                Ok((stream, caller)) => {
                    let state = state.clone();
                    jobs.spawn(async move {
                        if let Err(error) = state.request(stream, caller).await {
                            log::trace!("USB request stopped: {error}");
                        }
                    });
                }
                Err(error) => {
                    log::trace!("USB IPC rejected: {error}");
                    if error.kind() != io::ErrorKind::PermissionDenied {
                        time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }
    if timeout(Duration::from_secs(2), async {
        while jobs.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        log::error!("USB service shutdown exceeded the driver restoration deadline");
    }
    Ok(())
}

async fn capabilities() -> io::Result<(bool, bool)> {
    #[cfg(target_os = "linux")]
    return tokio::task::spawn_blocking(|| {
        use std::path::Path;
        let host = Path::new("/sys/bus/usb/drivers/usbip-host");
        let vhci = Path::new("/sys/devices/platform/vhci_hcd.0");
        (
            ["bind", "unbind", "match_busid", "rebind"]
                .iter()
                .all(|f| host.join(f).exists()),
            ["attach", "detach", "status"]
                .iter()
                .all(|f| vhci.join(f).exists()),
        )
    })
    .await
    .map_err(io::Error::other);
    #[cfg(target_os = "macos")]
    return tokio::task::spawn_blocking(|| {
        (true, usb_tunnel_platform::MacBackend::import_available())
    })
    .await
    .map_err(io::Error::other);
    #[cfg(windows)]
    return Ok(usb_tunnel_platform::WindowsBackend::capabilities().await);
}

impl State {
    async fn bounded<T>(
        &self,
        limit: Duration,
        job: impl std::future::Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        let mut stop = self.stop.clone();
        tokio::select! {
            biased;
            _ = stop.changed() => Err(io::Error::new(io::ErrorKind::Interrupted, "USB service stopped")),
            result = timeout(limit, job) => result?,
        }
    }

    async fn request(&self, mut control: BoxStream, caller: auth::Caller) -> io::Result<()> {
        let request = self.bounded(DEADLINE, receive(&mut control)).await?;
        if let Request::Data(ticket) = request {
            let tx = self
                .pending
                .lock()
                .unwrap()
                .remove(&ticket)
                .ok_or_else(denied)?;
            return tx.send((control, caller)).map_err(|_| denied());
        }
        if let Err(error) = self.command(&mut control, &caller, request).await {
            log::trace!("USB command failed: {error}");
            self.bounded(
                DEADLINE,
                send(&mut control, &Reply::Error(error.to_string())),
            )
            .await?;
        }
        Ok(())
    }

    async fn command(
        &self,
        control: &mut BoxStream,
        caller: &auth::Caller,
        request: Request,
    ) -> io::Result<()> {
        match request {
            Request::Ping => self.bounded(DEADLINE, send(control, &Reply::Ok)).await,
            Request::SessionCapabilities => {
                let (export, import) = self.bounded(DEADLINE, capabilities()).await?;
                send(control, &Reply::Capabilities(export, import)).await
            }
            Request::Enumerate => {
                let devices = self.bounded(DEADLINE, self.backend.enumerate()).await?;
                let devices = devices
                    .into_iter()
                    .take(256)
                    .map(|d| self.expose(d))
                    .collect::<io::Result<_>>()?;
                self.bounded(DEADLINE, send(control, &Reply::Devices(devices)))
                    .await
            }
            Request::AuthorizeExport {
                peer,
                id,
                warnings,
                rtt,
                importer_macos,
            } => {
                self.export(
                    control,
                    caller,
                    &peer,
                    id,
                    warnings,
                    PolicyContext {
                        rtt,
                        importer_macos,
                    },
                )
                .await
            }
            Request::AuthorizeImport { peer, device, rtt } => {
                self.import(control, caller, &peer, device, rtt).await
            }
            _ => Err(denied()),
        }
    }

    async fn data(&self, control: &mut BoxStream, caller: &auth::Caller) -> io::Result<BoxStream> {
        let ticket = token()?;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(ticket, tx);
        let result = self
            .bounded(DEADLINE, async {
                send(control, &Reply::Channel(ticket)).await?;
                let (data, other) = rx.await.map_err(|_| denied())?;
                if !caller.matches(&other) {
                    return Err(denied());
                }
                Ok(data)
            })
            .await;
        self.pending.lock().unwrap().remove(&ticket);
        result
    }

    async fn forward(
        &self,
        control: &mut BoxStream,
        caller: &auth::Caller,
        mut data: BoxStream,
        mut driver: BoxStream,
        lease: Lease,
        snapshot: Option<DescriptorSnapshot>,
    ) -> io::Result<()> {
        let mut stop = self.stop.clone();
        let logout = async {
            loop {
                time::sleep(Duration::from_secs(1)).await;
                if !matches!(
                    timeout(Duration::from_secs(1), caller.active()).await,
                    Ok(true)
                ) {
                    return;
                }
            }
        };
        let result = tokio::select! {
            _ = stop.changed() => Err(denied()),
            _ = logout => Err(denied()),
            result = async {
                self.bounded(DEADLINE, async {
                    send(control, &Reply::Ok).await?;
                    if let Some(snapshot) = snapshot {
                        send_snapshot(control, snapshot).await?;
                    }
                    Ok(())
                }).await?;
                forward_data(control, &mut data, &mut driver).await
            } => result,
        };
        drop((driver, data));
        timeout(Duration::from_secs(2), lease.release()).await??;
        if result? {
            // The driver's EOF may beat the client's release on the other pipe.
            self.bounded(DEADLINE, released(control)).await?;
        }
        send(control, &Reply::Ok).await
    }
}

async fn released(control: &mut BoxStream) -> io::Result<()> {
    loop {
        match timeout(DEADLINE, control.read_u8()).await?? {
            0 => return Ok(()),
            1 => continue,
            _ => return Err(invalid()),
        }
    }
}

async fn forward_data(
    control: &mut BoxStream,
    data: &mut BoxStream,
    driver: &mut BoxStream,
) -> io::Result<bool> {
    let (mut from_client, mut to_client) = tokio::io::split(data);
    let (mut from_driver, mut to_driver) = tokio::io::split(driver);
    let requests = tokio::io::copy(&mut from_client, &mut to_driver);
    tokio::pin!(requests);
    tokio::select! {
        result = released(control) => {
            result?;
            // Flush any final local unlink completions queued before release.
            if let Ok(Err(error)) = timeout(Duration::from_millis(100), requests).await {
                log::trace!("USB driver drain stopped: {error}");
            }
            Ok(false)
        }
        result = &mut requests => {
            if let Err(error) = result {
                log::trace!("USB driver write stopped: {error}");
            }
            Ok(true)
        }
        result = tokio::io::copy(&mut from_driver, &mut to_client) => {
            if let Err(error) = result {
                log::trace!("USB driver read stopped: {error}");
            }
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (BoxStream, BoxStream) {
        let (a, b) = tokio::io::duplex(16);
        (Box::new(a), Box::new(b))
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_driver_cannot_extend_an_expired_lease() {
        let (mut control, mut client) = pair();
        let (mut data, mut proxy) = pair();
        let (mut driver, mut kernel) = pair();
        let started = time::Instant::now();
        let worker =
            tokio::spawn(async move { forward_data(&mut control, &mut data, &mut driver).await });
        kernel.write_all(b"response").await.unwrap();
        let mut received = [0; 8];
        proxy.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"response");
        proxy.write_all(b"request").await.unwrap();
        let mut bytes = [0; 7];
        kernel.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"request");
        proxy.write_all(&[0; 32]).await.unwrap();
        time::sleep(Duration::from_secs(2)).await;
        client.write_u8(1).await.unwrap();
        assert_eq!(
            worker.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(started.elapsed(), Duration::from_secs(5));
    }

    #[tokio::test]
    async fn closing_the_approval_socket_interrupts_idle_data() {
        let (mut control, client) = pair();
        let (mut data, _proxy) = pair();
        let (mut driver, _kernel) = pair();
        drop(client);
        assert_eq!(
            forward_data(&mut control, &mut data, &mut driver)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}
