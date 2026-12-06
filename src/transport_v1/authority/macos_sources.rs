use super::{
    desktop::{finish, Receipt, Request, Source},
    *,
};
use crate::{
    managed_policy::desktop_source::{self, VerifiedPolicy},
    platform::transport_v1::macos_sources::{
        installed_watch,
        vnode::{Notice, Vnodes},
        ConsoleWatch,
    },
};
use hbb_common::{
    libc,
    tokio::{
        self,
        io::unix::AsyncFd,
        runtime::Handle,
        sync::{mpsc, oneshot, watch},
        task::JoinHandle,
        time::{self, Instant},
    },
    ResultType,
};
use std::{future::pending, io, time::Duration};

const VERIFY_BUDGET: Duration = Duration::from_millis(250);
const RETRY_DIRTY: Duration = Duration::from_millis(10);
const SEAT_BUDGET: Duration = Duration::from_secs(1);

type Ack = oneshot::Sender<Option<Receipt>>;
type Requests = mpsc::Receiver<Ack>;
type Requester = mpsc::Sender<Ack>;

static SEAT_REQUESTS: Mutex<Option<Requester>> = Mutex::new(None);
static STORE_REQUESTS: Mutex<Option<Requester>> = Mutex::new(None);
static STORE_VERIFIER: Semaphore = Semaphore::const_new(1);
static SEAT_PROBE: Semaphore = Semaphore::const_new(1);
static SEAT_STARTUP: Semaphore = Semaphore::const_new(1);

#[derive(Clone)]
struct SourceOwner {
    runtime: Handle,
    lifetime: watch::Receiver<()>,
}

impl SourceOwner {
    fn spawn(
        self,
        run: impl std::future::Future<Output = ResultType<()>> + Send + 'static,
    ) -> JoinHandle<ResultType<()>> {
        let mut lifetime = self.lifetime;
        self.runtime.spawn(async move {
            tokio::select! {
                biased;
                _ = lifetime.changed() => Ok(()),
                result = run => result,
            }
        })
    }
}

static SOURCE_OWNER: Mutex<Option<SourceOwner>> = Mutex::new(None);

pub(super) fn bind_main_owner(lifetime: watch::Receiver<()>) {
    let mut owner = SOURCE_OWNER.lock().unwrap();
    if owner
        .as_ref()
        .is_none_or(|owner| owner.lifetime.has_changed().is_err())
    {
        *owner = Some(SourceOwner {
            runtime: Handle::current(),
            lifetime,
        });
    }
}

fn unqualified(source: Source) -> AuthorityError {
    AuthorityError::Unqualified(match source {
        Source::InstallationAndSeat => MissingPublisher::SystemRouteAndTrust,
        Source::Store => MissingPublisher::ManagedPolicy,
    })
}

fn request_source(source: Source) -> Result<Requester, AuthorityError> {
    let runtime = SOURCE_OWNER
        .lock()
        .unwrap()
        .as_ref()
        .filter(|owner| owner.lifetime.has_changed().is_ok())
        .cloned()
        .ok_or_else(|| unqualified(source))?;
    let owner = match source {
        Source::InstallationAndSeat => &SEAT_REQUESTS,
        Source::Store => &STORE_REQUESTS,
    };
    let mut owner = owner.lock().unwrap();
    if let Some(requester) = owner.as_ref().filter(|requester| !requester.is_closed()) {
        return Ok(requester.clone());
    }
    let receipt = local_publisher()
        .issuer
        .lock()
        .unwrap()
        .start_desktop_source(source)?;
    let lifetime = WatchLifetime { source, receipt };
    let (send, receive) = mpsc::channel(SUBSCRIPTION_LIMIT);
    *owner = Some(send.clone());
    drop(owner);
    runtime.spawn(async move {
        let _lifetime = lifetime;
        let result = match source {
            Source::InstallationAndSeat => watch_seat(receipt, receive).await,
            Source::Store => watch_store(receipt, receive).await,
        };
        if let Err(error) = result {
            hbb_common::log::trace!("Desktop authority source {source:?} closed: {error}");
        }
        Ok(())
    });
    Ok(send)
}

struct WatchLifetime {
    source: Source,
    receipt: Receipt,
}

impl Drop for WatchLifetime {
    fn drop(&mut self) {
        end_watch(self.source, self.receipt);
    }
}

fn end_watch(source: Source, receipt: Receipt) {
    let wake = local_publisher()
        .issuer
        .lock()
        .unwrap()
        .publish_gap(source, receipt);
    finish(((), wake));
}

async fn recognize(source: Source, deadline: Instant) -> Result<Receipt, AuthorityError> {
    time::timeout_at(deadline, async {
        let mut retries = 0;
        loop {
            let (send, answer) = oneshot::channel();
            let reply = match request_source(source) {
                Ok(requester) => match requester.send(send).await {
                    Ok(()) => answer.await.ok(),
                    Err(_) => None,
                },
                Err(AuthorityError::Busy) => None,
                Err(error) => return Err(error),
            };
            match reply {
                Some(Some(receipt)) => return Ok(receipt),
                Some(None) => {}
                None => {
                    retries += 1;
                    if retries == BASELINE_ATTEMPTS {
                        return Err(unqualified(source));
                    }
                }
            }
            time::sleep(RETRY_DIRTY).await;
        }
    })
    .await
    .map_err(|_| unqualified(source))?
}

pub(super) async fn subscribe(
    reservation: AuthorityReservation,
    request: Request<'_>,
    deadline: Instant,
) -> Result<AuthorityLease, AuthorityError> {
    let uid = unsafe { libc::geteuid() };
    if !request.is_host() && uid == 0 {
        return Err(AuthorityError::Denied);
    }
    let owner_ready = SOURCE_OWNER
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|owner| owner.lifetime.has_changed().is_ok());
    if !owner_ready {
        return Err(unqualified(Source::InstallationAndSeat));
    }
    let issuer = settings_issuer().map_err(|_| unqualified(Source::InstallationAndSeat))?;
    settings::with_source_order(|| issuer.lock().unwrap().desktop_config(request).map(|_| ()))
        .ok_or_else(|| unqualified(Source::InstallationAndSeat))??;
    loop {
        let seat = recognize(Source::InstallationAndSeat, deadline);
        let store = async {
            if request.is_host() {
                recognize(Source::Store, deadline).await.map(Some)
            } else {
                Ok(None)
            }
        };
        let (seat, store) = tokio::try_join!(seat, store)?;
        let lease = settings::with_source_order(|| {
            if Instant::now() >= deadline {
                return Err(unqualified(Source::InstallationAndSeat));
            }
            issuer
                .lock()
                .unwrap()
                .desktop_grant(request, &reservation, seat, store, uid)
        })
        .ok_or_else(|| unqualified(Source::InstallationAndSeat))??;
        if let Some(lease) = lease {
            return Ok(lease);
        }
    }
}

async fn watch_seat(receipt: Receipt, mut requests: Requests) -> ResultType<()> {
    let changed = Arc::new(Notify::new());
    let observed = changed.clone();
    let permit = SEAT_STARTUP.try_acquire()?;
    let (console, watch) = time::timeout(
        SEAT_BUDGET,
        tokio::task::spawn_blocking(move || {
            let console = ConsoleWatch::start(move || {
                let _ = &permit;
                end_watch(Source::InstallationAndSeat, receipt);
                observed.notify_one();
            })?;
            let watch = installed_watch()?;
            Ok::<_, hbb_common::anyhow::Error>((console, watch))
        }),
    )
    .await???;
    let watch = watch.into_async()?;
    let Some(uid) = seat_uid(request_seat_uid(&console)?, &watch, &changed, receipt).await? else {
        return Ok(());
    };
    if watch.get_ref().drain_baseline()?.observed()
        || !local_publisher()
            .issuer
            .lock()
            .unwrap()
            .publish_seat(receipt, uid)
    {
        end_watch(Source::InstallationAndSeat, receipt);
        return Ok(());
    }

    loop {
        tokio::select! {
            biased;
            _ = changed.notified() => return Ok(()),
            event = notice(Some(&watch)) => {
                end_watch(Source::InstallationAndSeat, receipt);
                event?;
                return Ok(());
            }
            request = requests.recv() => {
                let Some(ack) = request else { return Ok(()) };
                if !ack.is_closed() {
                    if drain(Some(&watch))?.observed()
                        || seat_uid(request_seat_uid(&console)?, &watch, &changed, receipt).await? != Some(uid)
                        || drain(Some(&watch))?.observed()
                    {
                        end_watch(Source::InstallationAndSeat, receipt);
                        return Ok(());
                    }
                    let _ = ack.send(Some(receipt));
                }
            }
        }
    }
}

fn request_seat_uid(console: &ConsoleWatch) -> ResultType<oneshot::Receiver<Option<u32>>> {
    let permit = SEAT_PROBE.try_acquire()?;
    let (reply, uid) = oneshot::channel();
    console.request_uid(move |uid| {
        drop(permit);
        let _ = reply.send(uid);
    });
    Ok(uid)
}

async fn seat_uid(
    uid: oneshot::Receiver<Option<u32>>,
    watch: &AsyncFd<Vnodes>,
    changed: &Notify,
    receipt: Receipt,
) -> ResultType<Option<u32>> {
    let outcome: ResultType<Option<u32>> = tokio::select! {
        biased;
        _ = changed.notified() => Ok(None),
        event = notice(Some(watch)) => event.map(|_| None).map_err(Into::into),
        result = time::timeout(SEAT_BUDGET, uid) => match result {
            Ok(uid) => uid.map_err(Into::into),
            Err(error) => Err(error.into()),
        },
    };
    if !matches!(outcome, Ok(Some(_))) {
        end_watch(Source::InstallationAndSeat, receipt);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn desktop_source_owner_survives_caller_and_stops_with_main() {
        let (main, lifetime) = watch::channel(());
        let owner = SourceOwner {
            runtime: Handle::current(),
            lifetime,
        };
        let (started, running) = oneshot::channel();
        let source = std::thread::spawn(move || {
            owner.spawn(async move {
                let _ = started.send(());
                pending::<ResultType<()>>().await
            })
        })
        .join()
        .unwrap();
        running.await.unwrap();
        assert!(!source.is_finished());
        drop(main);
        source.await.unwrap().unwrap();
    }
}

struct Verified {
    watch: Vnodes,
    policy: VerifiedPolicy,
    named: bool,
}

fn verify_store() -> ResultType<JoinHandle<ResultType<Verified>>> {
    let permit = STORE_VERIFIER.try_acquire()?;
    Ok(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let (watch, policy, named) = desktop_source::read_watched()?;
        Ok(Verified {
            watch,
            policy,
            named,
        })
    }))
}

fn drain(watch: Option<&AsyncFd<Vnodes>>) -> io::Result<Notice> {
    watch.map_or_else(|| Ok(Notice::default()), |watch| watch.get_ref().drain())
}

async fn notice(watch: Option<&AsyncFd<Vnodes>>) -> io::Result<Notice> {
    let Some(watch) = watch else {
        return pending().await;
    };
    loop {
        let mut ready = watch.readable().await?;
        let update = watch.get_ref().drain()?;
        ready.clear_ready();
        if update.observed() {
            return Ok(update);
        }
    }
}

fn mark_write(receipt: Receipt, update: Notice) -> ResultType<Receipt> {
    if update.gap {
        end_watch(Source::Store, receipt);
        hbb_common::bail!("Protected Desktop policy path changed");
    }
    if update.write {
        let outcome = local_publisher()
            .issuer
            .lock()
            .unwrap()
            .begin_verification(receipt);
        finish(outcome)
            .ok_or_else(|| hbb_common::anyhow::anyhow!("Desktop policy continuity ended"))
    } else {
        Ok(receipt)
    }
}

fn verification_timeout(receipt: Receipt) -> hbb_common::anyhow::Error {
    end_watch(Source::Store, receipt);
    hbb_common::anyhow::anyhow!("Desktop policy verification timed out")
}

async fn watch_store(mut receipt: Receipt, mut requests: Requests) -> ResultType<()> {
    let mut watch = None;
    let mut deadline = Instant::now() + VERIFY_BUDGET;
    loop {
        if Instant::now() >= deadline {
            return Err(verification_timeout(receipt));
        }
        let verifying = receipt;
        let mut verifier = verify_store()?;
        let checked = loop {
            tokio::select! {
                biased;
                _ = time::sleep_until(deadline) => return Err(verification_timeout(receipt)),
                update = notice(watch.as_ref()) => {
                    receipt = mark_write(receipt, update?)?;
                }
                result = &mut verifier => break result??,
                request = requests.recv() => {
                    let Some(ack) = request else { return Ok(()) };
                    let _ = ack.send(None);
                }
            }
        };
        receipt = mark_write(receipt, drain(watch.as_ref())?)?;
        let candidate = checked.watch.drain_baseline()?;
        if candidate.gap {
            if watch.is_some() {
                end_watch(Source::Store, receipt);
                hbb_common::bail!("Protected Desktop policy changed during verification");
            }
            continue;
        }
        let drained = receipt == verifying && checked.named && !candidate.observed();
        if !drained && receipt == verifying {
            receipt = mark_write(
                receipt,
                Notice {
                    write: true,
                    gap: false,
                },
            )?;
        }
        if Instant::now() >= deadline {
            return Err(verification_timeout(receipt));
        }
        let current = checked.watch.into_async()?;
        let outcome = local_publisher().issuer.lock().unwrap().publish_verified(
            verifying,
            checked.policy,
            drained,
        );
        if !finish(outcome) {
            return Ok(());
        }
        watch = Some(current);
        if !drained {
            continue;
        }

        loop {
            let ack = tokio::select! {
                biased;
                update = notice(watch.as_ref()) => {
                    let observed = Instant::now();
                    receipt = mark_write(receipt, update?)?;
                    deadline = observed + VERIFY_BUDGET;
                    break;
                }
                request = requests.recv() => {
                    let Some(ack) = request else { return Ok(()) };
                    if ack.is_closed() { continue; }
                    ack
                }
            };
            let update = drain(watch.as_ref())?;
            if update.observed() {
                let observed = Instant::now();
                receipt = mark_write(receipt, update)?;
                deadline = observed + VERIFY_BUDGET;
                let _ = ack.send(None);
                break;
            }
            let _ = ack.send(Some(receipt));
        }
    }
}
