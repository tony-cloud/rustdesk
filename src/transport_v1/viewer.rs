use super::{
    admission::{
        self, ControlPhase, ControlReceiveError, ControlReply, ExpectedAdmission, Id, OfferedRelay,
        RecoveryAuthority, RecoveryHandshake, RedeemError, RelayDial, VerifiedRecovery,
    },
    authority::AuthorityError,
    config::{Profile, ServiceSnapshot},
    policy::{Choice, PeerCapabilities, PeerProfile, Purpose, RoutePolicy, ViewerPreferences},
    MAX_FRAME_BYTES, QUIC_FEATURE, VERSION,
};
use crate::ui_session_interface::ConnectionRoundState;
use base::{
    config::transport::{Preference, WireSet},
    message_proto::{Message as PeerMessage, PublicKey, SignedId},
};
use hbb_common::{
    anyhow::{anyhow, ensure, Context, Error},
    protobuf::{CodedInputStream, Message, MessageField},
    rand,
    rendezvous_proto::{
        transport_negotiation::Payload, RendezvousMessage, TransportCommit, TransportDiscover,
        TransportGrant, TransportLegKind, TransportNegotiation, TransportPrepare, TransportRole,
        TransportStatus,
    },
    sodiumoxide::crypto::{scalarmult, sign},
    tcp::{kx_version_for, KxTranscript},
    thiserror,
    tokio::{
        self,
        sync::watch,
        time::{self, Instant},
    },
    transport_v1::{
        control::{ControlClient, ControlError, Trust},
        quic::QuicError,
    },
    ResultType, Stream,
};
use std::{
    future::Future,
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_AUTH_WINDOW: Duration = Duration::from_secs(10);
const RELAY_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const PEER_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_GRANT_LIFETIME: Duration = Duration::from_secs(30);
const QUIC_LEG: TransportLegKind = TransportLegKind::TRANSPORT_LEG_KIND_QUIC;

pub(crate) struct ViewerIntent {
    pub(crate) purpose: Purpose,
    pub(crate) allow_quic: bool,
    pub(crate) saved_preference: String,
    pub(crate) relay_only: bool,
}

pub(crate) struct ViewerSetup<'a> {
    pub(crate) round: u32,
    pub(crate) round_state: &'a Mutex<ConnectionRoundState>,
    pub(crate) cancellation: watch::Receiver<bool>,
    pub(crate) desktop_sender_ready: bool,
    pub(crate) file_sender_ready: bool,
}

#[cfg(feature = "flutter")]
pub(crate) fn quic_configured() -> Option<bool> {
    // The picker can inspect local configuration. Only start() can verify the service profile.
    let snapshot = ServiceSnapshot::read_local().ok()?;
    snapshot.profile().ok()??;
    Some(!snapshot.socks_required && !snapshot.websocket_required)
}

pub(crate) fn may_offer_desktop_recovery() -> bool {
    const VIEWER_DESKTOP_IO_ENABLED: bool = false;
    VIEWER_DESKTOP_IO_ENABLED
        && cfg!(all(feature = "flutter", target_os = "macos"))
        && crate::ui_interface::use_texture_render()
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum StartFailure {
    #[error("Transport V1 setup canceled")]
    Cancelled,
    #[error("Could not verify Transport V1 settings: {0}")]
    Settings(#[source] Error),
    #[error("The current settings exclude this Transport V1 relay")]
    Policy,
    #[error("Transport V1 is unavailable during {0}: {1}")]
    Unavailable(&'static str, #[source] Error),
    #[error("{0}. This client cannot provide authenticated legacy fallback for this profile")]
    LegacyUnavailable(#[source] Box<Self>),
    #[error("Could not open Transport V1 control: {0}")]
    Connect(#[source] ControlError),
    #[error("Invalid Transport V1 {0} exchange: {1}")]
    Control(&'static str, #[source] Error),
    #[error("Transport V1 {0} was refused ({1:?})")]
    Refused(&'static str, TransportStatus),
    #[error("Invalid Transport V1 Grant: {0}")]
    Grant(#[source] Error),
    #[error("The Transport V1 Grant expired")]
    Expired,
    #[error(transparent)]
    Relay(#[from] RedeemError),
    #[error("Could not confirm Transport V1 Commit: {0}")]
    CommitUnconfirmed(#[source] Error),
    #[error("Transport V1 peer authentication failed: {0}")]
    Peer(#[source] Error),
}

pub(crate) async fn start(
    target: &str,
    token: &str,
    setup: Option<ViewerSetup<'_>>,
    intent: impl Fn() -> Option<ViewerIntent> + Send + Sync,
) -> Result<Option<(Stream, [u8; 32])>, StartFailure> {
    let Some(initial) = intent() else {
        return Ok(None);
    };
    let Some(snapshot) = effective_snapshot().await.map_err(StartFailure::Settings)? else {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        require_standalone_legacy()
            .await
            .map_err(StartFailure::Settings)?;
        return Ok(None);
    };
    let Some(profile) = snapshot.profile().map_err(StartFailure::Settings)? else {
        return Ok(None);
    };
    let current = intent().filter(|current| current.purpose == initial.purpose);
    check_policy(&snapshot, current, None, None)?;
    let setup = setup.ok_or(StartFailure::Cancelled)?;
    let negotiation = negotiate(&profile, target, initial.purpose, token, &intent, &setup);
    match during_setup(&setup.cancellation, negotiation).await {
        Ok(connected) => Ok(Some(connected)),
        Err(error @ StartFailure::Unavailable(..)) if profile.allow_legacy_fallback => {
            Err(StartFailure::LegacyUnavailable(Box::new(error)))
        }
        Err(error) => Err(error),
    }
}

async fn during_setup<T>(
    cancellation: &watch::Receiver<bool>,
    setup: impl Future<Output = Result<T, StartFailure>>,
) -> Result<T, StartFailure> {
    let mut cancellation = cancellation.clone();
    tokio::select! {
        biased;
        // Replacing the round drops the sender and also cancels pending setup.
        _ = cancellation.wait_for(|closed| *closed) => Err(StartFailure::Cancelled),
        result = setup => result,
    }
}

async fn effective_snapshot() -> ResultType<Option<ServiceSnapshot>> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if !crate::is_server_running() {
        return crate::ipc::get_transport_v1_snapshot().await;
    }
    ServiceSnapshot::read_local().map(Some)
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn require_standalone_legacy() -> ResultType<()> {
    // These launches do not start a local Main IPC owner. An installed or managed app still
    // expects service settings, including when it was relaunched with --no-server.
    let standalone_launch = {
        let mut args = std::env::args().skip(1);
        matches!(
            args.next().as_deref(),
            Some("--no-server" | "--connect" | "--play" | "--file-transfer")
        ) || args.any(|arg| arg == "--no-server")
    };
    ensure!(
        standalone_launch,
        "Transport V1 service settings are unavailable"
    );
    tokio::task::spawn_blocking(|| {
        ensure!(
            !crate::platform::is_installed()
                && !crate::platform::managed_service::is_enabled()
                && !crate::check_process("--server", true)
                && !crate::check_process("", true),
            "Transport V1 service settings are unavailable"
        );
        ensure!(
            ServiceSnapshot::read_local()?.profile()?.is_none(),
            "Configured Transport V1 requires an authoritative settings process"
        );
        Ok(())
    })
    .await?
}

fn check_policy(
    snapshot: &ServiceSnapshot,
    intent: Option<ViewerIntent>,
    host: Option<&PeerCapabilities>,
    relay: Option<SocketAddr>,
) -> Result<(RoutePolicy, Option<Preference>), StartFailure> {
    let intent = intent.ok_or(StartFailure::Policy)?;
    if !intent.allow_quic {
        return Err(StartFailure::Policy);
    }
    let saved_peer = Preference::parse(&intent.saved_preference)
        .map_err(|error| StartFailure::Settings(error.into()))?;
    let policy = RoutePolicy {
        deployment_wires: WireSet::Both,
        local_wires: WireSet::Both,
        relay_only: intent.relay_only,
        proxy_required: snapshot.socks_required,
        websocket_only: snapshot.websocket_required,
        masking_required: false,
        data_origin_required: false,
        unimplemented_mandatory_rule: false,
        ipv4: true,
        ipv6: true,
    };
    let preferences = ViewerPreferences {
        saved_peer,
        ..Default::default()
    };
    // The classic selector can send on unverified signaling and repair a failed peer identity
    // exchange. It cannot enforce the authenticated route requirements of this profile.
    if policy.choose(intent.purpose, host, relay, preferences, None) != Some(Choice::Quic) {
        return Err(StartFailure::Policy);
    }
    Ok((policy, saved_peer))
}

async fn refresh_policy(
    profile: &Profile,
    purpose: Purpose,
    intent: &(impl Fn() -> Option<ViewerIntent> + Sync),
    host: Option<&PeerCapabilities>,
    relay: SocketAddr,
) -> Result<(RoutePolicy, Option<Preference>), StartFailure> {
    let snapshot = effective_snapshot()
        .await
        .map_err(StartFailure::Settings)?
        .ok_or_else(|| {
            StartFailure::Settings(anyhow!("Transport V1 service settings are unavailable"))
        })?;
    let latest = snapshot
        .profile()
        .map_err(StartFailure::Settings)?
        .ok_or(StartFailure::Policy)?;
    let same_trust = match (&profile.trust, &latest.trust) {
        (Trust::Platform, Trust::Platform) => true,
        (Trust::ProvisionedPem(old), Trust::ProvisionedPem(new)) => old == new,
        _ => false,
    };
    if !same_trust
        || latest.control_url != profile.control_url
        || latest.authority_id != profile.authority_id
        || latest.issuer_key != profile.issuer_key
    {
        return Err(StartFailure::Policy);
    }
    check_policy(
        &snapshot,
        intent().filter(|current| current.purpose == purpose),
        host,
        Some(relay),
    )
}

async fn negotiate(
    profile: &Profile,
    target: &str,
    purpose: Purpose,
    token: &str,
    intent: &(impl Fn() -> Option<ViewerIntent> + Sync),
    setup: &ViewerSetup<'_>,
) -> Result<(Stream, [u8; 32]), StartFailure> {
    let mut control = ControlClient::connect(&profile.control_url, &profile.trust, CONNECT_TIMEOUT)
        .await
        .map_err(|error| match error {
            ControlError::Timeout(_) => {
                StartFailure::Unavailable("control connection", error.into())
            }
            _ => StartFailure::Connect(error),
        })?;
    let first_deadline = Instant::now() + CONTROL_AUTH_WINDOW;
    let attempt: Id = rand::random();
    let offer = exchange(
        &mut control,
        first_deadline,
        &attempt,
        Payload::Discover(TransportDiscover::new()),
        ControlPhase::Discover(&attempt),
    )
    .await
    .map_err(|error| precommit_error("Discover", true, error))?;
    let ControlReply::Offer(offer) = precommit_reply("Discover", offer)? else {
        return Err(StartFailure::Control(
            "Discover",
            anyhow!("Expected an Offer"),
        ));
    };
    let relay = OfferedRelay::from_offer(offer)
        .map_err(|error| StartFailure::Control("Discover", error))?
        .ok_or_else(|| {
            StartFailure::Unavailable("Discover", anyhow!("No QUIC relay was offered"))
        })?;
    let relay_address = relay.address();
    let (policy, preference) =
        refresh_policy(profile, purpose, intent, None, relay_address).await?;
    let recovery_candidate = match purpose {
        Purpose::Desktop => {
            relay.selects_peer_features
                && purpose.recovery_relay_supported(relay_address)
                && setup.desktop_sender_ready
                && may_offer_desktop_recovery()
        }
        Purpose::Files => setup.file_sender_ready && relay.supports_files_recovery(profile),
    };
    let authority = if recovery_candidate {
        let probe_deadline = if purpose == Purpose::Files {
            let now = Instant::now();
            now + first_deadline.saturating_duration_since(now) / 2
        } else {
            first_deadline
        };
        let mut authority = match time::timeout_at(
            probe_deadline,
            RecoveryAuthority::viewer(target, purpose, relay_address, profile, probe_deadline),
        )
        .await
        {
            Ok(Ok(authority)) => Some(authority),
            Ok(Err(error))
                if matches!(
                    error.downcast_ref::<AuthorityError>(),
                    Some(AuthorityError::Unqualified(_) | AuthorityError::Busy)
                ) =>
            {
                None
            }
            Ok(Err(error)) => return Err(StartFailure::Settings(error)),
            Err(error) => return Err(StartFailure::Settings(error.into())),
        };
        if let Some(owner) = authority.as_ref().filter(|_| purpose == Purpose::Files) {
            let check = owner.check();
            let probe = time::timeout_at(probe_deadline, owner.probe_relay(relay_address));
            let route = tokio::select! {
                biased;
                _ = check.revoked() => return Err(StartFailure::Policy),
                result = probe => result,
            };
            let route_error = match route {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(error) => Some(error.into()),
            };
            if let Some(error) = route_error {
                if check.current().is_none() {
                    return Err(StartFailure::Policy);
                }
                hbb_common::log::trace!("Transport V1 Files viewer route probe: {error:#}");
                tokio::select! {
                    biased;
                    _ = check.revoked() => return Err(StartFailure::Policy),
                    policy = refresh_policy(profile, purpose, intent, None, relay_address) => policy?,
                };
                if check.current().is_none() {
                    return Err(StartFailure::Policy);
                }
                authority = None;
            }
        } else if authority.is_none() {
            refresh_policy(profile, purpose, intent, None, relay_address).await?;
        }
        authority
    } else {
        None
    };
    let viewer_profile = if authority.is_some() {
        PeerProfile::Recovery
    } else {
        PeerProfile::Base
    };
    let prepare = TransportPrepare {
        target: target.to_owned(),
        purpose: purpose.conn_type().into(),
        licence_key: profile.licence_key.clone(),
        token: token.to_owned(),
        viewer: MessageField::some(PeerCapabilities::encode(
            &[purpose],
            preference,
            policy.allowed_wires(None),
            viewer_profile,
        )),
        required_peer_features: QUIC_FEATURE,
        required_leg_features: QUIC_FEATURE,
        ..Default::default()
    };
    let exchange = exchange(
        &mut control,
        first_deadline,
        &attempt,
        Payload::Prepare(prepare),
        ControlPhase::Prepare(&attempt),
    );
    let reply = if let Some(owner) = &authority {
        let check = owner.check();
        tokio::select! {
            biased;
            _ = check.revoked() => return Err(StartFailure::Policy),
            grant = exchange => grant,
        }
    } else {
        exchange.await
    };
    let grant = reply.map_err(|error| precommit_error("Prepare", false, error))?;
    let ControlReply::Grant(grant) = precommit_reply("Prepare", grant)? else {
        return Err(StartFailure::Control(
            "Prepare",
            anyhow!("Expected a Grant"),
        ));
    };
    let (pairing, host, device_key, mut ticket) = verify_grant(
        grant,
        profile,
        &relay,
        attempt,
        target,
        purpose,
        viewer_profile,
    )?;
    let recovery_handshake = ticket.take_recovery_handshake();
    let expires = ticket.expires();
    let deadline = Instant::now() + grant_remaining(expires)?.min(MAX_GRANT_LIFETIME);
    refresh_policy(profile, purpose, intent, Some(&host), relay_address).await?;
    check_grant_deadline(expires, deadline)?;
    if let Some(handshake) = recovery_handshake {
        let authority = authority.ok_or(StartFailure::Policy)?;
        let check = authority.check();
        let terminal = authority
            .terminal_guard()
            .map_err(|_| StartFailure::Policy)?;
        if !setup
            .round_state
            .lock()
            .unwrap()
            .select_transport_v1_recovery(setup.round, &setup.cancellation, purpose, terminal)
        {
            return Err(StartFailure::Cancelled);
        }
        let selected = async {
            let (mut stream, selected) = admission::redeem_recovery(
                profile,
                &relay,
                ticket,
                authority,
                deadline.min(Instant::now() + RELAY_SETUP_TIMEOUT),
            )
            .await
            .map_err(StartFailure::Peer)?;
            refresh_policy(profile, purpose, intent, Some(&host), relay_address).await?;
            let installed = time::timeout_at(deadline, selected.inspect())
                .await
                .map_err(|_| StartFailure::Expired)?
                .map_err(StartFailure::Peer)?;
            check_grant_deadline(expires, deadline)?;
            {
                let mut state = setup.round_state.lock().unwrap();
                installed
                    .submit(|| {
                        if stream.quic_control().map_or(true, |leg| leg.is_closed()) {
                            return Err(StartFailure::Peer(anyhow!(
                                "The recovery relay leg closed before Commit"
                            )));
                        }
                        state
                            .try_begin_transport_v1_commit(setup.round)
                            .then_some(())
                            .ok_or(StartFailure::Cancelled)
                    })
                    .map_err(StartFailure::Peer)??;
            }
            commit(&mut control, deadline, &attempt, pairing).await?;
            drop(control);
            let finish = async {
                let verified = secure_peer(&mut stream, target, &device_key, Some(handshake))
                    .await?
                    .context("Missing encrypted recovery Ready")?;
                let installed = selected.inspect().await?;
                let mut handoff = Some(selected.join(verified, &stream)?);
                let mut state = setup.round_state.lock().unwrap();
                let stored = installed.submit(|| {
                    state.install_transport_v1_recovery(
                        setup.round,
                        &setup.cancellation,
                        &stream,
                        &mut handoff,
                    )
                })?;
                ensure!(stored, "Transport V1 viewer round changed");
                Ok::<_, Error>(())
            };
            time::timeout(PEER_SETUP_TIMEOUT, finish)
                .await
                .map_err(|error| StartFailure::Peer(error.into()))?
                .map_err(StartFailure::Peer)?;
            Ok((stream, device_key.0))
        };
        return tokio::select! {
            biased;
            _ = check.revoked() => Err(StartFailure::Policy),
            result = selected => result,
        };
    }
    drop(authority);
    let source = relay_source(relay_address)
        .map_err(|error| StartFailure::Unavailable("relay routing", error.into()))?;
    let socket = UdpSocket::bind(source)
        .map_err(|error| StartFailure::Unavailable("relay routing", error.into()))?;
    let mut stream = admission::redeem(
        profile,
        &relay,
        ticket,
        RelayDial::Base(socket),
        deadline.min(Instant::now() + RELAY_SETUP_TIMEOUT),
    )
    .await
    .map_err(|error| match error {
        RedeemError::Deadline | RedeemError::Quic(QuicError::Timeout(_)) => {
            if Instant::now() >= deadline {
                StartFailure::Expired
            } else {
                StartFailure::Unavailable("relay setup", error.into())
            }
        }
        _ => StartFailure::Relay(error),
    })?;
    refresh_policy(profile, purpose, intent, Some(&host), relay_address).await?;
    check_grant_deadline(expires, deadline)?;
    let current_source = relay_source(relay_address)
        .map_err(|error| StartFailure::Unavailable("relay routing", error.into()))?;
    if current_source != source {
        return Err(StartFailure::Unavailable(
            "relay routing",
            anyhow!("The local route changed before Commit"),
        ));
    }
    if stream.quic_control().map_or(true, |leg| leg.is_closed()) {
        return Err(StartFailure::Unavailable(
            "relay setup",
            anyhow!("The relay leg closed before Commit"),
        ));
    }
    if !setup
        .round_state
        .lock()
        .unwrap()
        .try_begin_transport_v1_commit(setup.round)
    {
        return Err(StartFailure::Cancelled);
    }
    commit(&mut control, deadline, &attempt, pairing).await?;
    drop(control);

    time::timeout(
        PEER_SETUP_TIMEOUT,
        secure_peer(&mut stream, target, &device_key, None),
    )
    .await
    .map_err(|error| StartFailure::Peer(error.into()))?
    .map_err(StartFailure::Peer)?;
    if purpose == Purpose::Files {
        let leg = stream
            .quic_control()
            .filter(|leg| !leg.is_closed())
            .ok_or(StartFailure::Cancelled)?;
        if !setup
            .round_state
            .lock()
            .unwrap()
            .bind_transport_v1_files_leg(setup.round, leg.stable_id())
        {
            return Err(StartFailure::Cancelled);
        }
    }
    Ok((stream, device_key.0))
}

#[derive(Debug, thiserror::Error)]
enum ExchangeError {
    #[error("The phase timed out")]
    Deadline,
    #[error("The control connection closed")]
    Closed,
    #[error(transparent)]
    Send(#[from] ControlError),
    #[error(transparent)]
    Receive(#[from] ControlReceiveError),
}

async fn exchange(
    control: &mut ControlClient,
    deadline: Instant,
    attempt: &Id,
    payload: Payload,
    response: ControlPhase<'_>,
) -> Result<ControlReply, ExchangeError> {
    if Instant::now() >= deadline {
        return Err(ExchangeError::Deadline);
    }
    let mut message = RendezvousMessage::new();
    message.set_transport_negotiation(TransportNegotiation {
        version: VERSION,
        attempt_id: attempt.to_vec().into(),
        payload: Some(payload),
        ..Default::default()
    });
    time::timeout_at(deadline, async {
        control.send(&message).await?;
        admission::recv_control(control, response)
            .await?
            .ok_or(ExchangeError::Closed)
    })
    .await
    .map_err(|_| ExchangeError::Deadline)?
}

fn precommit_error(phase: &'static str, discover: bool, error: ExchangeError) -> StartFailure {
    if matches!(error, ExchangeError::Deadline)
        || (discover && matches!(error, ExchangeError::Closed))
    {
        return StartFailure::Unavailable(phase, error.into());
    }
    StartFailure::Control(phase, error.into())
}

fn precommit_reply(phase: &'static str, reply: ControlReply) -> Result<ControlReply, StartFailure> {
    match reply {
        ControlReply::Result(
            TransportStatus::TRANSPORT_STATUS_UNREACHABLE
            | TransportStatus::TRANSPORT_STATUS_UNSUPPORTED,
        ) => Err(StartFailure::Unavailable(
            phase,
            anyhow!("The authority reports that Transport V1 is unavailable"),
        )),
        ControlReply::Result(status) => Err(StartFailure::Refused(phase, status)),
        reply => Ok(reply),
    }
}

async fn commit(
    control: &mut ControlClient,
    deadline: Instant,
    attempt: &Id,
    pairing: Id,
) -> Result<(), StartFailure> {
    let commit = Payload::Commit(TransportCommit {
        pairing_id: pairing.to_vec().into(),
        selected_leg: QUIC_LEG.into(),
        ..Default::default()
    });
    // From the first write onward, a transport error does not establish that HBBS missed Commit.
    let reply = exchange(
        control,
        deadline,
        attempt,
        commit,
        ControlPhase::Result(attempt),
    );
    confirm_started_commit(reply.await)
}

fn confirm_started_commit(reply: Result<ControlReply, ExchangeError>) -> Result<(), StartFailure> {
    let reply = reply.map_err(|error| StartFailure::CommitUnconfirmed(error.into()))?;
    match reply {
        ControlReply::Result(TransportStatus::TRANSPORT_STATUS_ACCEPTED) => Ok(()),
        ControlReply::Result(status) => Err(StartFailure::Refused("Commit", status)),
        _ => Err(StartFailure::CommitUnconfirmed(anyhow!(
            "Expected a Commit result"
        ))),
    }
}

fn verify_grant(
    mut grant: TransportGrant,
    profile: &Profile,
    relay: &OfferedRelay,
    attempt: Id,
    target: &str,
    purpose: Purpose,
    viewer_profile: PeerProfile,
) -> Result<
    (
        Id,
        PeerCapabilities,
        sign::PublicKey,
        admission::VerifiedAdmission,
    ),
    StartFailure,
> {
    let mut verify = || -> ResultType<_> {
        relay.require_match(grant.relay.as_ref())?;
        let pairing: Id = grant
            .pairing_id
            .as_ref()
            .try_into()
            .context("Invalid pairing ID")?;
        let host = PeerCapabilities::parse(
            grant
                .host
                .as_ref()
                .context("Missing proven host capabilities")?,
        )?;
        ensure!(
            viewer_profile == PeerProfile::Recovery || host.profile == PeerProfile::Base,
            "Unexpected Transport V1 host capabilities"
        );
        let (id, key, fingerprint, version) =
            crate::decode_id_pk_dtls(&grant.signed_host_id_pk, &profile.issuer_key)?;
        let device_key = sign::PublicKey(key);
        ensure!(
            id == target
                && fingerprint.is_empty()
                && version == 0
                && sign::to_curve25519_pk(&device_key).is_ok(),
            "Invalid enrolled host identity"
        );
        let ticket = grant
            .viewer_ticket
            .take()
            .context("Missing viewer ticket")?;
        let verified = admission::verify_ticket(
            ticket,
            &profile.issuer_key,
            &ExpectedAdmission {
                issuer: &profile.authority_id,
                audience: relay.authority_id(),
                attempt,
                pairing,
                role: TransportRole::TRANSPORT_ROLE_VIEWER,
                target,
                purpose,
                expires: Some(grant.expires),
            },
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        )?;
        ensure!(
            verified.peer_profile() == viewer_profile.intersect(host.profile),
            "Unexpected signed Transport V1 peer selection"
        );
        Ok((pairing, host, device_key, verified))
    };
    verify().map_err(StartFailure::Grant)
}

fn grant_remaining(expires: u64) -> Result<Duration, StartFailure> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| StartFailure::Grant(error.into()))?;
    Duration::from_secs(expires)
        .checked_sub(now)
        .filter(|remaining| !remaining.is_zero())
        .ok_or(StartFailure::Expired)
}

fn check_grant_deadline(expires: u64, deadline: Instant) -> Result<(), StartFailure> {
    if Instant::now() >= deadline {
        return Err(StartFailure::Expired);
    }
    grant_remaining(expires).map(|_| ())
}

fn relay_source(relay: SocketAddr) -> io::Result<SocketAddr> {
    let probe = if relay.is_ipv4() {
        UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?
    } else {
        UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0))?
    };
    // UDP connect queries the kernel's selected route and source without sending a datagram.
    probe.connect(relay)?;
    let mut source = probe.local_addr()?;
    if source.ip().is_unspecified() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "No local address for the QUIC relay",
        ));
    }
    source.set_port(0);
    Ok(source)
}

async fn secure_peer(
    stream: &mut Stream,
    target: &str,
    device_key: &sign::PublicKey,
    recovery_handshake: Option<RecoveryHandshake>,
) -> ResultType<Option<VerifiedRecovery>> {
    stream.set_max_packet_length(MAX_FRAME_BYTES);
    let bytes = stream
        .next()
        .await
        .context("The host closed before SignedId")??;
    let (peer_ephemeral, advertised) = verify_signed_id(&bytes, target, device_key)?;
    let picked = kx_version_for(advertised);
    ensure!(
        picked != 0,
        "The enrolled host does not support directional peer keys"
    );
    let (asymmetric_value, symmetric_value, key) = crate::create_symmetric_key_msg(peer_ephemeral);
    let mut reply = PeerMessage::new();
    reply.set_public_key(PublicKey {
        asymmetric_value: asymmetric_value.clone(),
        symmetric_value,
        kx_version: picked,
        ..Default::default()
    });
    stream.send(&reply).await?;
    stream.set_negotiated_key(
        key,
        true,
        &KxTranscript {
            initiator_pk: &asymmetric_value,
            responder_pk: &peer_ephemeral,
            advertised,
            picked,
        },
    )?;
    ensure!(
        stream.is_secured(),
        "Could not install Transport V1 peer encryption"
    );
    let recovery = match recovery_handshake {
        Some(handshake) => Some(handshake.exchange(stream, target, *device_key).await?),
        None => None,
    };
    stream.set_max_packet_length(usize::MAX);
    Ok(recovery)
}

fn verify_signed_id(
    bytes: &[u8],
    target: &str,
    device_key: &sign::PublicKey,
) -> ResultType<([u8; 32], u32)> {
    let mut envelope = CodedInputStream::from_bytes(bytes);
    ensure!(
        envelope.read_raw_tag_or_eof()? == Some(26),
        "Expected SignedId from the enrolled host"
    );
    let signed = envelope.read_bytes()?;
    envelope.check_eof()?;
    admission::unique_fields(&signed, &[10])?;
    let signed = SignedId::parse_from_bytes(&signed)?;
    let (id, peer_ephemeral, fingerprint, advertised) =
        crate::decode_id_pk_dtls(&signed.id, device_key)?;
    ensure!(
        id == target && fingerprint.is_empty(),
        "The host identity does not match the Transport V1 Grant"
    );
    // The box helper assumes it receives a usable X25519 point.
    ensure!(
        scalarmult::scalarmult(
            &scalarmult::Scalar([1; 32]),
            &scalarmult::GroupElement(peer_ephemeral)
        )
        .is_ok(),
        "Invalid host X25519 public key"
    );
    Ok((peer_ephemeral, advertised))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{client::Data, ui_session_interface::Session};
    use hbb_common::{rendezvous_proto::IdPk, sodiumoxide::crypto::box_, tcp::KX_VERSION_LATEST};
    use tokio::sync::{mpsc, oneshot};

    #[cfg(any(feature = "flutter", target_os = "android", target_os = "ios"))]
    type TestHandler = crate::flutter::FlutterHandler;
    #[cfg(not(any(feature = "flutter", target_os = "android", target_os = "ios")))]
    type TestHandler = crate::ui::remote::SciterHandler;

    #[tokio::test]
    async fn ui_close_cancels_pending_setup_before_it_can_commit() {
        let session = Session::<TestHandler>::default();
        let (sender, mut data) = mpsc::unbounded_channel();
        *session.sender.write().unwrap() = Some(sender.into());
        let cancellation = {
            let mut state = session.connection_round_state.lock().unwrap();
            let round = state.new_round();
            state.transport_v1_close_for(round).unwrap()
        };
        let (prepared, prepared_rx) = oneshot::channel();
        let (continue_to_commit, commit_rx) = oneshot::channel();
        let setup = during_setup(&cancellation, async {
            prepared.send(()).unwrap();
            commit_rx.await.unwrap();
            Ok(())
        });
        let close = async {
            prepared_rx.await.unwrap();
            session.close();
            continue_to_commit.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(setup, close);
        assert!(matches!(result, Err(StartFailure::Cancelled)));
        assert!(matches!(data.try_recv().unwrap(), Data::Close));

        let session = Session::<TestHandler>::default();
        session.close();
        let cancellation = {
            let mut state = session.connection_round_state.lock().unwrap();
            let round = state.new_round();
            state.transport_v1_close_for(round).unwrap()
        };
        let result = during_setup(&cancellation, async { Ok(()) }).await;
        assert!(matches!(result, Err(StartFailure::Cancelled)));
    }

    #[test]
    fn desktop_classic_protocol_cannot_use_a_required_quic_relay() {
        let intent = ViewerIntent {
            purpose: Purpose::Desktop,
            allow_quic: false,
            saved_preference: String::new(),
            relay_only: false,
        };
        assert!(matches!(
            check_policy(&ServiceSnapshot::default(), Some(intent), None, None),
            Err(StartFailure::Policy)
        ));
    }

    #[test]
    fn a_lost_commit_receipt_remains_typed_and_nonretryable() {
        assert!(matches!(
            precommit_error("Discover", true, ExchangeError::Closed),
            StartFailure::Unavailable(..)
        ));
        assert!(matches!(
            precommit_reply(
                "Prepare",
                ControlReply::Result(TransportStatus::TRANSPORT_STATUS_REFUSED)
            ),
            Err(StartFailure::Refused(..))
        ));
        let error: Error = confirm_started_commit(Err(ExchangeError::Closed))
            .unwrap_err()
            .into();
        assert!(matches!(
            error.downcast_ref::<StartFailure>(),
            Some(StartFailure::CommitUnconfirmed(_))
        ));
        assert!(!crate::client::check_if_retry(
            "error",
            "Error",
            &error.to_string(),
            true
        ));
    }

    #[test]
    fn signed_id_requires_the_grant_key_and_one_peer_record() {
        hbb_common::sodiumoxide::init().unwrap();
        let (device_key, secret) = sign::keypair_from_seed(&sign::Seed([7; sign::SEEDBYTES]));
        let (other_key, _) = sign::keypair_from_seed(&sign::Seed([8; sign::SEEDBYTES]));
        let (ephemeral, _) = box_::gen_keypair();
        let identity = IdPk {
            id: "100".to_owned(),
            pk: ephemeral.0.to_vec().into(),
            kx_version: KX_VERSION_LATEST,
            ..Default::default()
        }
        .write_to_bytes()
        .unwrap();
        let mut message = PeerMessage::new();
        message.set_signed_id(SignedId {
            id: sign::sign(&identity, &secret).into(),
            ..Default::default()
        });
        let record = message.write_to_bytes().unwrap();
        assert_eq!(
            verify_signed_id(&record, "100", &device_key).unwrap(),
            (ephemeral.0, KX_VERSION_LATEST)
        );
        assert!(verify_signed_id(&record, "101", &device_key).is_err());
        assert!(verify_signed_id(&record, "100", &other_key).is_err());
        assert!(
            verify_signed_id(&[record.as_slice(), &record].concat(), "100", &device_key).is_err()
        );
    }
}
