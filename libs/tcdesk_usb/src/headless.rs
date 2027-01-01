//! One locally authorized device on a single authenticated CLI desktop connection.
//! The caller verifies desktop identity and encrypted transport before starting USB.
use crate::{tickets::Publish, Grant};
use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};
use usb_tunnel_platform::Backend;
use usb_tunnel_proto::{Device, Platform, StreamProvider, StreamRole};
use usb_tunnel_proxy::session::{self, Command, Event, Session, SessionConfig};

#[cfg(target_os = "linux")]
pub mod lease;
#[cfg(windows)]
mod windows;

enum State {
    Starting,
    Active,
    Ended(io::Result<()>),
}

pub struct HeadlessParent {
    revoke: watch::Sender<bool>,
    receive_grant: Option<Publish>,
    state: watch::Receiver<State>,
}

impl Drop for HeadlessParent {
    fn drop(&mut self) {
        self.revoke.send_replace(true);
    }
}

impl HeadlessParent {
    /// The viewer verifies the grant's peer ID against its own desktop login ID.
    pub fn grant(&self, grant: Grant) -> io::Result<()> {
        self.receive_grant.as_ref().ok_or_else(denied)?(grant)
    }

    pub async fn wait_active(&self, limit: Duration) -> Result<(), String> {
        let mut state = self.state.clone();
        let ready = timeout(limit, state.wait_for(|s| !matches!(s, State::Starting)))
            .await
            .map_err(|_| "USB attachment timed out")?
            .map_err(|_| "USB session stopped unexpectedly")?;
        match &*ready {
            State::Active => Ok(()),
            State::Ended(Err(error)) => Err(error.to_string()),
            _ => Err("USB session closed before attachment".into()),
        }
    }

    pub async fn ended(&self) -> Result<(), String> {
        self.wait_end(false).await
    }

    async fn wait_end(&self, expect_disconnect: bool) -> Result<(), String> {
        let mut state = self.state.clone();
        let end = state
            .wait_for(|s| matches!(s, State::Ended(_)))
            .await
            .map_err(|_| "USB session stopped unexpectedly")?;
        match &*end {
            State::Ended(Ok(())) => Ok(()),
            State::Ended(Err(error)) if expect_disconnect && disconnected(error) => Ok(()),
            State::Ended(Err(error)) => Err(error.to_string()),
            _ => Err("USB session is still running".into()),
        }
    }

    pub async fn shutdown(&mut self) -> Result<(), String> {
        self.revoke.send_replace(true);
        timeout(Duration::from_secs(4), self.ended())
            .await
            .map_err(|_| "USB shutdown timed out")?
    }

    /// After sending the desktop CloseReason, let the host initiate USB shutdown.
    #[cfg(windows)]
    pub async fn finish_after_close(&mut self) -> Result<(), String> {
        match timeout(Duration::from_secs(4), self.wait_end(true)).await {
            Ok(result) => result,
            Err(_) => {
                self.shutdown().await?;
                Err("USB host did not close the connection".into())
            }
        }
    }
}

fn disconnected(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
    )
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "USB operation outside the authorized desktop session",
    )
}

fn next_scope(generation: u32, reconnect: bool) -> Option<(u64, u32)> {
    if generation == 0 || reconnect {
        Some((1, generation.checked_add(1)?))
    } else {
        None
    }
}

fn scoped_grants(reconnect: bool, send: Publish) -> Publish {
    let next = Mutex::new(Some((0, 0)));
    Arc::new(move |grant| {
        let mut expected = next.lock().unwrap();
        if *expected != Some((grant.device_id, grant.generation)) {
            return Err(denied());
        }
        let generation = grant.generation;
        send(grant)?;
        *expected = next_scope(generation, reconnect);
        Ok(())
    })
}

fn check_peer(peer: &str) -> Result<(), String> {
    if peer.trim().is_empty() || peer.len() > 256 || peer.chars().any(char::is_control) {
        return Err("Invalid USB desktop peer ID".into());
    }
    Ok(())
}

#[cfg(windows)]
pub fn viewer_export(
    peer: String,
    dial: Arc<dyn crate::Dial>,
    instance: String,
    port: String,
    vid: u16,
    pid: u16,
    reconnect: bool,
) -> Result<HeadlessParent, String> {
    check_peer(&peer)?;
    let backend =
        windows::exporter(instance, port, vid, pid, reconnect).map_err(|e| e.to_string())?;
    let (revoke, stop) = watch::channel(false);
    let provider = Arc::new(crate::tickets::Connector::new(dial, stop));
    let connector = provider.clone();
    Ok(launch(
        revoke,
        Some(scoped_grants(
            reconnect,
            Arc::new(move |g| connector.grant(g)),
        )),
        provider,
        backend,
        (vid, pid),
        reconnect,
    ))
}

#[cfg(target_os = "linux")]
pub fn host_import(
    peer: String,
    publish: Publish,
    vid: u16,
    pid: u16,
    socket: std::os::unix::net::UnixStream,
    reconnect: bool,
) -> Result<HeadlessParent, String> {
    check_peer(&peer)?;
    let backend = lease::backend(socket, vid, pid, reconnect).map_err(|e| e.to_string())?;
    let (revoke, stop) = watch::channel(false);
    let provider = Arc::new(crate::tickets::Listener {
        peer,
        publish: scoped_grants(reconnect, publish),
        revoked: stop,
    });
    Ok(launch(
        revoke,
        None,
        provider,
        backend,
        (vid, pid),
        reconnect,
    ))
}

fn launch(
    revoke: watch::Sender<bool>,
    receive_grant: Option<Publish>,
    provider: Arc<dyn StreamProvider>,
    backend: Arc<dyn Backend>,
    target: (u16, u16),
    reconnect: bool,
) -> HeadlessParent {
    let (status, state) = watch::channel(State::Starting);
    let parent = HeadlessParent {
        revoke: revoke.clone(),
        receive_grant,
        state,
    };
    let mut stop = revoke.subscribe();
    tokio::spawn(async move {
        let result = run(provider, backend, target, reconnect, &mut stop, &status).await;
        revoke.send_replace(true);
        status.send_replace(State::Ended(result));
    });
    parent
}

async fn run(
    provider: Arc<dyn StreamProvider>,
    backend: Arc<dyn Backend>,
    target: (u16, u16),
    reconnect: bool,
    stop: &mut watch::Receiver<bool>,
    status: &watch::Sender<State>,
) -> io::Result<()> {
    let config = SessionConfig {
        dialer: cfg!(windows),
        #[cfg(windows)]
        platform: Platform::Windows,
        #[cfg(target_os = "linux")]
        platform: Platform::Linux,
        export: cfg!(windows),
        import: cfg!(target_os = "linux"),
        lz4: true,
    };
    let setup = async {
        if config.dialer {
            provider.open(StreamRole::Control).await
        } else {
            provider.accept(StreamRole::Control).await
        }
    };
    let control = tokio::select! {
        biased;
        _ = stop.changed() => return Ok(()),
        result = timeout(Duration::from_secs(10), setup) => result??,
    };
    let (session, events, task) = session::start(control, provider, backend.clone(), config);
    let result = tokio::select! {
        biased;
        _ = stop.changed() => Ok(()),
        result = serve(&session, events, backend, target, reconnect, status) => result,
    };
    session.close();
    match task.await.map_err(io::Error::other)? {
        // A concurrent control EOF must not hide a driver failure from the event loop.
        Err(error) if disconnected(&error) => result.and(Err(error)),
        shutdown => shutdown.and(result),
    }
}

fn authorized(device: &Device, target: (u16, u16)) -> bool {
    device.device_id == 1 && device.warnings == 0 && (device.vid, device.pid) == target
}

async fn serve(
    session: &Session,
    mut events: mpsc::Receiver<Event>,
    _backend: Arc<dyn Backend>,
    target: (u16, u16),
    reconnect: bool,
    status: &watch::Sender<State>,
) -> io::Result<()> {
    let mut next_active = Some((1, 1));
    while let Some(event) = events.recv().await {
        match event {
            #[cfg(windows)]
            Event::Ready {
                platform: Platform::Linux,
                export: true,
                ..
            } => {
                let export = windows::offer(_backend.as_ref(), session.rtt()).await?;
                session
                    .send(Command::Share {
                        request_id: None,
                        export,
                    })
                    .await?;
            }
            #[cfg(target_os = "linux")]
            Event::Ready {
                platform: Platform::Windows,
                import: true,
                ..
            } => {}
            #[cfg(target_os = "linux")]
            Event::Offer {
                request_id,
                device,
                squelch: None,
            } if device.generation == 1 && authorized(&device, target) => {
                session
                    .send(Command::Accept {
                        request_id,
                        options: Default::default(),
                    })
                    .await?;
            }
            Event::Active {
                device_id,
                generation,
                device,
            } if next_active == Some((device_id, generation))
                && generation == device.generation
                && authorized(&device, target) =>
            {
                next_active = next_scope(generation, reconnect);
                status.send_replace(State::Active);
            }
            Event::Failure { error, .. } => return Err(error),
            Event::Detached { .. } => return Err(io::Error::other("USB device detached")),
            _ => return Err(denied()),
        }
    }
    // The proxy reports the reason for closing its event channel through the task.
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use tokio::io::duplex;
    use usb_tunnel_proto::{write_frame, Body, Control, Frame, Op};

    #[test]
    fn reconnect_allows_only_the_next_data_grant() {
        for reconnect in [false, true] {
            let send = scoped_grants(reconnect, Arc::new(|_| Ok(())));
            let grant = |device_id, generation| {
                send(Grant {
                    ticket: [generation as u8 + 1; 32],
                    device_id,
                    generation,
                    peer_id: "viewer".into(),
                })
            };
            assert!(grant(1, 1).is_err());
            grant(0, 0).unwrap();
            assert!(grant(0, 0).is_err());
            grant(1, 1).unwrap();
            assert!(grant(1, 1).is_err());
            assert!(grant(2, 2).is_err());
            assert!(grant(1, 3).is_err());
            assert_eq!(grant(1, 2).is_ok(), reconnect);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_approved_offer_receives_a_data_ticket() {
        for (pid, warnings, override_msc) in
            [(2, 0, false), (3, 0, false), (2, 1, false), (2, 0, true)]
        {
            let (socket, _owner) = UnixStream::pair().unwrap();
            let (tx, mut grants) = mpsc::channel(2);
            let parent = host_import(
                "viewer".into(),
                Arc::new(move |grant| tx.try_send(grant).map_err(|_| denied())),
                1,
                2,
                socket,
                false,
            )
            .unwrap();
            let (mut viewer, host) = duplex(4096);
            crate::redeem(grants.recv().await.unwrap(), Box::new(host)).unwrap();
            let hello = Op::Hello {
                version: 1,
                platform: Platform::Windows,
                export: true,
                import: false,
                lz4: false,
            };
            let device = Device {
                device_id: 1,
                generation: 1,
                label: "USB".into(),
                vid: 1,
                pid,
                warnings,
            };
            let offer = if override_msc {
                Op::OfferWithSquelch {
                    device,
                    squelch: false,
                }
            } else {
                Op::Offer(device)
            };
            for (request_id, op) in [(1, hello), (1, Op::Ack), (2, offer)] {
                let frame = Frame {
                    device_id: 0,
                    generation: 0,
                    body: Body::Control(Control { request_id, op }),
                };
                write_frame(&mut viewer, &frame, false, false)
                    .await
                    .unwrap();
            }
            if (pid, warnings, override_msc) == (2, 0, false) {
                let data = grants.recv().await.unwrap();
                assert_eq!((data.device_id, data.generation), (1, 1));
                drop(parent);
                assert!(crate::redeem(data, Box::new(duplex(1).0)).is_err());
            } else {
                assert_eq!(parent.ended().await.unwrap_err(), denied().to_string());
                assert!(grants.recv().await.is_none());
            }
        }
    }
}
