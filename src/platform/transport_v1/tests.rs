use super::*;
use crate::platform::transport_v1::{Prefix, RouteNextHop, ScopedIp};
use hbb_common::tokio::{self, runtime::Builder};
use std::{net::IpAddr, sync::mpsc, time::Duration};

fn relay() -> SocketAddr {
    "127.0.0.1:41000".parse().unwrap()
}

fn route(relay: SocketAddr, interface: u32) -> IdentifiedRoute {
    let prefix = Prefix {
        ip: relay.ip(),
        bits: 32,
    };
    let source = ScopedIp {
        ip: relay.ip(),
        scope: 0,
    };
    IdentifiedRoute {
        key: RouteKey {
            relay,
            source,
            interface,
            next_hop: RouteNextHop::Direct,
            table: None,
        },
        identity: RouteIdentity {
            prefix,
            interface,
            next_hop: Some(RouteNextHop::Direct),
            table: None,
        },
    }
}

fn binding(route: IdentifiedRoute) -> (RouteBinding, IdentifiedRoute) {
    (
        RouteBinding {
            key: route.key,
            local_port: 1234,
            revision: 0,
            lease: 0,
            policy_generation: 1,
        },
        route,
    )
}

#[test]
fn coalesced_route_loss_survives_restore_at_the_original_deadline() {
    let installed = route(relay(), 3);
    let mut lease = LeaseState::new(installed.key.relay, Arc::new(Notify::new()));
    lease.installed = Some(binding(installed));

    for at in 1..4 {
        lease.observe(Hint::Lookup, BootInstant(at));
    }
    let unchanged = lease.notice.take().unwrap();
    assert_eq!(unchanged.observed_at, Some(BootInstant(1)));
    assert_eq!(unchanged.invalidated_at, None);

    let mut other = installed.identity;
    other.prefix = Prefix {
        ip: "127.0.0.0".parse().unwrap(),
        bits: 24,
    };
    lease.observe(Hint::RouteRemoved(other), BootInstant(4));
    assert_eq!(lease.notice.take().unwrap().invalidated_at, None);

    lease.observe(Hint::RouteRemoved(installed.identity), BootInstant(5));
    lease.observe(Hint::Lookup, BootInstant(6));
    lease.observe(Hint::Gap, BootInstant(8));
    lease.observe(Hint::Gap, BootInstant(7));
    let deadline = BootInstant(5).checked_add(Duration::from_secs(30)).unwrap();
    lease.due(deadline);
    lease.due(deadline.checked_add(Duration::from_secs(2)).unwrap());
    let notice = lease.notice.take().unwrap();
    assert_eq!(notice.invalidated_at, Some(BootInstant(5)));
    assert_eq!(notice.gap_at, Some(BootInstant(7)));
    assert_eq!(notice.alarm, Some(deadline));
    assert!(lease.notice.is_none());

    lease.installed = Some(binding(route(relay(), 4)));
    lease.observe(Hint::InterfaceDown(installed.key.interface), BootInstant(9));
    assert_eq!(lease.notice.unwrap().invalidated_at, None);

    lease.policy = Some((1, RoutePolicyDecision::System));
    lease.notice = None;
    let revision = lease.revision;
    lease.observe(Hint::Lookup, BootInstant(11));
    let (wake, _listener) = UnixDatagram::pair().unwrap();
    let observer = Observer {
        state: Mutex::new(State {
            leases: BTreeMap::from([(0, lease)]),
            ..State::default()
        }),
        wake,
    };
    let (reply, mut result) = oneshot::channel();
    observer.complete(
        0,
        revision,
        Work {
            query: Query::Inspect(1234),
            policy_generation: 1,
            cancelled: Arc::new(AtomicBool::new(false)),
            reply,
        },
        Err(RouteError::NoRoute),
        Some(BootInstant(10)),
    );
    assert!(matches!(result.try_recv().unwrap(), Err(RouteError::Stale)));
    let state = observer.state.lock().unwrap();
    assert_eq!(
        state.leases[&0].notice.unwrap().invalidated_at,
        Some(BootInstant(10))
    );
}

#[test]
fn installed_checks_keep_notices_and_reject_a_restored_route_after_loss() {
    let (binding, identified) = binding(route(relay(), 3));
    let mut lease = LeaseState::new(relay(), Arc::new(Notify::new()));
    lease.policy = Some((1, RoutePolicyDecision::System));
    lease.installed = Some((binding, identified));
    lease.observe(Hint::Lookup, BootInstant(1));
    assert!(lease
        .check_installed(0, binding, Some(binding.revision))
        .is_err());
    lease.check_installed(0, binding, None).unwrap();
    lease
        .check_installed(0, binding, Some(lease.revision))
        .unwrap();
    assert!(lease.notice.unwrap().observed_at.is_some());
    lease.observe(Hint::Gap, BootInstant(2));
    let notice = lease.notice.take().unwrap();
    assert!(notice.gap_at.is_some());
    assert!(lease.check_installed(0, binding, None).is_err());
    assert!(lease
        .check_installed(0, binding, Some(lease.revision))
        .is_err());
}

async fn candidate(lease: &RouteLease, destination: SocketAddr) -> RouteCandidate {
    for _ in 0..20 {
        match lease.socket_for(destination).await {
            Ok(candidate) => return candidate,
            Err(RouteError::Stale | RouteError::Transient) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => panic!("Unable to resolve {destination}: {error:?}"),
        }
    }
    panic!("Route to {destination} kept changing");
}

async fn retired(observer: &Arc<Observer>) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let wake = OBSERVER_EXITED.notified();
            if !OBSERVER
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, observer))
            {
                return;
            }
            wake.await;
        }
    })
    .await
    .unwrap();
}

#[test]
fn macos_route_observer_outlives_first_runtime_and_restarts_after_last_lease() {
    let (origin_ready, first) = mpsc::channel();
    let (finish, origin_stop) = mpsc::channel();
    let origin = thread::spawn(move || {
        let runtime = Builder::new_current_thread().enable_all().build().unwrap();
        let lease = runtime.block_on(async { subscribe(relay()).await.unwrap() });
        origin_ready
            .send(Arc::as_ptr(&lease.observer) as usize)
            .unwrap();
        origin_stop.recv().ok();
        drop(runtime);
        drop(lease);
    });
    let first = first.recv_timeout(Duration::from_secs(3)).unwrap();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let lease = subscribe(relay()).await.unwrap();
        assert_eq!(Arc::as_ptr(&lease.observer) as usize, first);
        assert!(matches!(
            lease.socket_for(relay()).await,
            Err(RouteError::PolicyDenied)
        ));
        lease
            .set_policy(1, RoutePolicyDecision::Unsupported)
            .unwrap();
        assert!(matches!(
            lease.socket_for(relay()).await,
            Err(RouteError::Unsupported)
        ));
        lease.set_policy(2, RoutePolicyDecision::System).unwrap();
        let other: SocketAddr = "127.0.0.1:41001".parse().unwrap();
        assert!(matches!(
            lease.socket_for(other).await,
            Err(RouteError::PolicyDenied)
        ));

        let initial = candidate(&lease, relay()).await;
        lease.set_policy(3, RoutePolicyDecision::System).unwrap();
        assert!(matches!(
            lease.validate_candidate(&initial),
            Err(RouteError::Stale)
        ));
        assert!(matches!(
            lease.installed(initial.binding),
            Err(RouteError::Stale)
        ));
        drop(initial);

        let selected = candidate(&lease, relay()).await;
        assert!(selected.socket.local_addr().unwrap().ip().is_unspecified());
        assert!(selected.socket.peer_addr().is_err());
        assert_eq!(
            selected.binding.local_port,
            selected.socket.local_addr().unwrap().port()
        );
        assert_eq!(selected.binding.key.relay, relay());
        assert_eq!(selected.binding.key.source.ip, relay().ip());
        assert_ne!(selected.binding.key.interface, 0);
        lease.validate_candidate(&selected).unwrap();
        lease.installed(selected.binding).unwrap();
        assert_eq!(
            lease.inspect(selected.binding.local_port).await.unwrap(),
            selected.binding.key
        );

        let ipv6: SocketAddr = "[::1]:41000".parse().unwrap();
        let v6 = subscribe(ipv6).await.unwrap();
        v6.set_policy(1, RoutePolicyDecision::System).unwrap();
        let selected_v6 = candidate(&v6, ipv6).await;
        assert_eq!(
            selected_v6.binding.key.source.ip,
            IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        );
        assert!(selected_v6
            .socket
            .local_addr()
            .unwrap()
            .ip()
            .is_unspecified());
        assert!(selected_v6.socket.peer_addr().is_err());
        drop(v6);

        finish.send(()).unwrap();
        origin.join().unwrap();
        let alarm = BootInstant::now()
            .unwrap()
            .checked_add(Duration::from_millis(20))
            .unwrap();
        lease.arm(alarm).unwrap();
        let notice = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let notice = lease.changed().await.unwrap();
                if notice.alarm.is_some() {
                    return notice;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(notice.alarm, Some(alarm));
        assert!(BootInstant::now().unwrap() >= alarm);

        let observer = lease.observer.clone();
        drop(lease);
        let replacement = subscribe(relay()).await.unwrap();
        assert!(!Arc::ptr_eq(&replacement.observer, &observer));
        let observer = replacement.observer.clone();
        drop(replacement);
        retired(&observer).await;
    });
}
