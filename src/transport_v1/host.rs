use super::{
    admission::{
        self, ControlPhase, ControlReceiveError, ControlReply, ExpectedAdmission, Id, OfferedRelay,
        RecoveryAuthority, RecoveryHandshake, RecoverySetup, RelayDial, VerifiedAdmission,
    },
    authority::{
        AuthorityError, AuthorityScope, HostPermission, HostRequirements, ProfileFingerprint,
    },
    config::{Profile, ServiceSnapshot},
    policy::{HostAdvertisement, PeerCapabilities, PeerProfile, Purpose, RoutePolicy},
    valid_identity, VERSION,
};
use crate::server::{self, Connection, ConnectionMeta, ServerPtr};
use base::{
    config::{keys, transport::WireSet},
    message_proto::{login_request, LoginRequest, Message, PublicKey, SignedId},
};
use hbb_common::{
    anyhow::{anyhow, bail, ensure, Context, Error},
    config::{self, Config, CONNECT_TIMEOUT},
    log,
    protobuf::{CodedInputStream, Message as _},
    rendezvous_proto::{
        transport_negotiation::Payload, IdPk, RegisterPk, RendezvousMessage, RequestRelay,
        TransportDiscover, TransportHostProof, TransportNegotiation, TransportRegistrationClaims,
        TransportRole, TransportStatus,
    },
    sodiumoxide::{
        crypto::{box_, hash::sha256, sign},
        randombytes::randombytes_into,
    },
    tcp, thiserror,
    tokio::{
        self,
        sync::watch,
        task::JoinSet,
        time::{self, Instant},
    },
    transport_v1::control::{ControlClient, ControlError},
    ResultType, Stream,
};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const HOST_PROOF_DOMAIN: &[u8] = b"RustDesk transport host proof v1\0";
const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const CONNECT_DEADLINE: Duration = Duration::from_secs(5);
const REGISTRATION_DEADLINE: Duration = Duration::from_secs(10);
const PROVEN_CONTROL_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const CHALLENGE_CLOCK_SKEW: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(30);
const MAX_PENDING_INVITATIONS: usize = 8;

#[derive(PartialEq, Eq)]
struct HostSettings {
    service: ServiceSnapshot,
    target: String,
    device_pk: Option<sign::PublicKey>,
    allow_files: bool,
    id_whitelist: String,
    require_connection_window: bool,
}

pub(crate) struct RecoveryHostProfile {
    pub(super) device_key: sign::PublicKey,
    ceiling: RecoveryHostCeiling,
}

enum RecoveryHostCeiling {
    Files(HostRequirements),
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    Desktop(DesktopHostProfile),
}

#[derive(Clone)]
pub(crate) struct DesktopHostProfile {
    requirements: HostRequirements,
    incoming_recording_veto: bool,
}

impl DesktopHostProfile {
    #[cfg(target_os = "macos")]
    pub(super) fn from_authority(requirements: HostRequirements, incoming_recording_veto: bool) -> Self {
        Self { requirements, incoming_recording_veto }
    }

    pub(crate) fn requirements(&self) -> &HostRequirements {
        &self.requirements
    }

    pub(crate) fn incoming_recording_veto(&self) -> bool {
        self.incoming_recording_veto
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn session_restrictions(
        &self,
    ) -> (crate::managed_policy::Denials, crate::managed_policy::host::SessionRestrictions) {
        use crate::managed_policy::{host::SessionRestrictions, Denials};

        let denials = Denials::desktop_ceiling(|key| {
            HostPermission::ALL.into_iter().any(|permission| {
                permission.key() == key && self.requirements.permits(permission)
            })
        });
        (denials, SessionRestrictions {
            one_way_clipboard: !self.requirements.host_to_viewer_clipboard(),
            one_way_file_transfer: !self.requirements.host_to_viewer_files(),
            incoming_recording_veto: self.incoming_recording_veto,
        })
    }
}

impl RecoveryHostProfile {
    #[cfg(test)]
    pub(super) fn desktop_for_test(
        device_key: sign::PublicKey,
        requirements: HostRequirements,
    ) -> Self {
        Self {
            device_key,
            ceiling: RecoveryHostCeiling::Desktop(DesktopHostProfile {
                requirements,
                incoming_recording_veto: false,
            }),
        }
    }

    pub(super) fn purpose(&self) -> Purpose {
        match &self.ceiling {
            RecoveryHostCeiling::Files(_) => Purpose::Files,
            RecoveryHostCeiling::Desktop(_) => Purpose::Desktop,
        }
    }

    pub(super) fn scope(
        &self,
        target: &str,
        relay: SocketAddr,
        fingerprint: ProfileFingerprint,
    ) -> Result<AuthorityScope, AuthorityError> {
        match &self.ceiling {
            RecoveryHostCeiling::Files(requirements) => AuthorityScope::host(
                target.to_owned(),
                Purpose::Files,
                relay,
                fingerprint,
                requirements.clone(),
            ),
            RecoveryHostCeiling::Desktop(profile) => AuthorityScope::desktop_host(
                target.to_owned(),
                relay,
                fingerprint,
                profile.requirements().clone(),
                profile.incoming_recording_veto(),
            ),
        }
    }

    pub(super) fn desktop(&self) -> Option<&DesktopHostProfile> {
        match &self.ceiling {
            RecoveryHostCeiling::Files(_) => None,
            RecoveryHostCeiling::Desktop(profile) => Some(profile),
        }
    }
}

impl HostSettings {
    fn read() -> ResultType<Option<Self>> {
        if config::is_outgoing_only()
            || config::option2bool("stop-service", &Config::get_option("stop-service"))
            || crate::platform::installing_service()
        {
            return Ok(None);
        }
        let service = ServiceSnapshot::read_host()?;
        if !service.configured()
            || !host_route(&service).quic_eligible(Purpose::Desktop, None, None)
        {
            return Ok(None);
        }
        let target = Config::get_id_or(String::new());
        let device_pk = read_device_key().map(|(pk, _)| pk);
        Ok(Some(Self {
            service,
            target,
            device_pk,
            allow_files: files_allowed(),
            id_whitelist: Config::get_option(keys::OPTION_ID_WHITELIST),
            require_connection_window: Config::get_option(keys::OPTION_ALLOW_ONLY_CONN_WINDOW_OPEN)
                == "Y",
        }))
    }

    fn current(&self) -> bool {
        Self::read().is_ok_and(|current| current.as_ref() == Some(self))
    }

    async fn recovery_authority(
        &self,
        purpose: Purpose,
        relay: SocketAddr,
        profile: &Profile,
        deadline: Instant,
    ) -> ResultType<RecoveryAuthority> {
        let device_key = self
            .device_pk
            .context("Missing registered device identity")?;
        #[cfg(target_os = "macos")]
        {
            use super::authority::{
                subscribe_desktop_host, subscribe_files, AuthorityReservation,
                DesktopHostCandidate,
            };
            return match purpose {
                Purpose::Files => {
                    let requirements = HostRequirements::new(
                        device_key.0,
                        None,
                        &[HostPermission::Files],
                        false,
                        true,
                    )?;
                    let host_profile = RecoveryHostProfile {
                        device_key,
                        ceiling: RecoveryHostCeiling::Files(requirements),
                    };
                    let scope = host_profile.scope(
                        &self.target,
                        relay,
                        ProfileFingerprint::of(profile),
                    )?;
                    let lease =
                        subscribe_files(AuthorityReservation::local()?, scope, deadline).await?;
                    Ok(RecoveryAuthority::Host(lease, host_profile))
                }
                Purpose::Desktop => {
                    let lease = subscribe_desktop_host(
                        AuthorityReservation::local()?,
                        DesktopHostCandidate {
                            target: self.target.clone(),
                            relay,
                            profile: ProfileFingerprint::of(profile),
                            device_key: device_key.0,
                        },
                        deadline,
                    )
                    .await?;
                    let desktop = lease
                        .scope()
                        .desktop_host_profile()
                        .context("Missing Desktop host profile")?;
                    Ok(RecoveryAuthority::Host(
                        lease,
                        RecoveryHostProfile {
                            device_key,
                            ceiling: RecoveryHostCeiling::Desktop(desktop),
                        },
                    ))
                }
            };
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = deadline;
            let ceiling = match purpose {
                Purpose::Files => RecoveryHostCeiling::Files(HostRequirements::new(
                    device_key.0,
                    None,
                    &[HostPermission::Files],
                    false,
                    true,
                )?),
                #[cfg(target_os = "linux")]
                Purpose::Desktop => {
                    RecoveryHostCeiling::Desktop(DesktopHostProfile::read(&device_key)?)
                }
                #[cfg(not(target_os = "linux"))]
                Purpose::Desktop => bail!("Desktop recovery requires a native route observer"),
            };
            RecoveryAuthority::host(
                &self.target,
                relay,
                profile,
                RecoveryHostProfile {
                    device_key,
                    ceiling,
                },
            )
        }
    }

    async fn wait_for_change(&self) {
        while self.current() {
            time::sleep(CHECK_INTERVAL).await;
        }
    }
}

#[cfg(target_os = "linux")]
impl DesktopHostProfile {
    fn read(device_key: &sign::PublicKey) -> ResultType<Self> {
        let (denials, directions) = crate::managed_policy::host::SessionRestrictions::admit();
        let permissions: Vec<_> = HostPermission::ALL
            .into_iter()
            .filter(|permission| {
                // Camera, terminal and tunnels require a separate login scope.
                !matches!(
                    permission,
                    HostPermission::Camera | HostPermission::Terminal | HostPermission::Tunnel
                ) && !denials.blocks_option(permission.key())
                    && Connection::is_permission_enabled_locally(permission.key())
            })
            .collect();
        let clipboard_export = !directions.one_way_clipboard
            && permissions
                .iter()
                .any(|p| matches!(p, HostPermission::Clipboard));
        let file_export = !directions.one_way_file_transfer
            && permissions
                .iter()
                .any(|p| matches!(p, HostPermission::Files));
        Ok(Self {
            requirements: HostRequirements::new(
                device_key.0,
                None,
                &permissions,
                clipboard_export,
                file_export,
            )?,
            incoming_recording_veto: directions.incoming_recording_veto,
        })
    }
}

fn host_route(service: &ServiceSnapshot) -> RoutePolicy {
    RoutePolicy {
        deployment_wires: WireSet::Both,
        local_wires: WireSet::Udp,
        relay_only: true,
        proxy_required: service.socks_required,
        websocket_only: service.websocket_required,
        masking_required: false,
        data_origin_required: service.host_ip_restricted,
        unimplemented_mandatory_rule: false,
        ipv4: true,
        ipv6: true,
    }
}

fn files_allowed() -> bool {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if crate::managed_policy::Denials::current().blocks_switch("file") {
        return false;
    }
    Connection::is_permission_enabled_locally(keys::OPTION_ENABLE_FILE_TRANSFER)
}

fn read_device_key() -> Option<(sign::PublicKey, sign::SecretKey)> {
    let (secret, public) = Config::get_existing_key_pair()?;
    let seed = sign::Seed::from_slice(secret.get(..sign::SEEDBYTES)?)?;
    let (public_key, secret_key) = sign::keypair_from_seed(&seed);
    (public_key.0.as_slice() == public && secret_key.0.as_slice() == secret)
        .then_some((public_key, secret_key))
}

#[derive(Debug, thiserror::Error)]
enum RegistrationError {
    #[error("{0}")]
    Retry(Error),
    #[error("{0}")]
    Hold(Error),
}

impl From<ControlError> for RegistrationError {
    fn from(error: ControlError) -> Self {
        match error {
            ControlError::Timeout(_) | ControlError::Io(_) | ControlError::WebSocket(_) => {
                Self::Retry(error.into())
            }
            _ => Self::Hold(error.into()),
        }
    }
}

impl From<ControlReceiveError> for RegistrationError {
    fn from(error: ControlReceiveError) -> Self {
        match error {
            ControlReceiveError::Control(error) => error.into(),
            ControlReceiveError::Protocol(error) => Self::Hold(error),
        }
    }
}

pub(crate) async fn run_registration(server: ServerPtr) {
    loop {
        let settings = match HostSettings::read() {
            Ok(Some(settings)) => Arc::new(settings),
            Ok(None) => {
                time::sleep(CHECK_INTERVAL).await;
                continue;
            }
            Err(error) => {
                hbb_common::throttled_log!(
                    MAX_RETRY,
                    warn,
                    "Transport V1 host settings: {error:#}"
                );
                time::sleep(CHECK_INTERVAL).await;
                continue;
            }
        };
        let profile = match settings.service.profile() {
            Ok(Some(profile)) => Arc::new(profile),
            Ok(None) => {
                settings.wait_for_change().await;
                continue;
            }
            Err(error) => {
                log::warn!("Transport V1 host settings: {error:#}");
                settings.wait_for_change().await;
                continue;
            }
        };
        let Some(device_pk) = settings
            .device_pk
            .filter(|_| valid_identity(&settings.target))
        else {
            log::warn!("Transport V1 host needs an existing matching device ID and key pair");
            settings.wait_for_change().await;
            continue;
        };
        let mut delay = CHECK_INTERVAL;
        loop {
            let setup = tokio::select! {
                biased;
                _ = settings.wait_for_change() => break,
                setup = register(&profile, &settings, &device_pk) => setup,
            };
            let failure = match setup {
                Ok((control, relay, advertisement)) => {
                    let registered_at = Instant::now();
                    let failure = tokio::select! {
                        biased;
                        _ = settings.wait_for_change() => break,
                        failure = serve_invitations(&server, &profile, &settings, control, relay, advertisement) => failure,
                    };
                    if registered_at.elapsed() >= MAX_RETRY {
                        delay = CHECK_INTERVAL;
                    }
                    failure
                }
                Err(error) => error,
            };
            hbb_common::throttled_log!(
                MAX_RETRY,
                warn,
                "Transport V1 host registration: {failure:#}"
            );
            if matches!(failure, RegistrationError::Hold(_)) {
                settings.wait_for_change().await;
                break;
            }
            tokio::select! {
                _ = settings.wait_for_change() => break,
                _ = time::sleep(delay) => {},
            }
            delay = (2 * delay).min(MAX_RETRY);
        }
    }
}

async fn register(
    profile: &Profile,
    settings: &HostSettings,
    device_pk: &sign::PublicKey,
) -> Result<(ControlClient, OfferedRelay, HostAdvertisement), RegistrationError> {
    let mut control =
        ControlClient::connect(&profile.control_url, &profile.trust, CONNECT_DEADLINE).await?;
    let registration_deadline = Instant::now() + REGISTRATION_DEADLINE;
    let operation = async {
        let mut discover = [0; 16];
        randombytes_into(&mut discover);
        control
            .send(&negotiation(
                discover,
                Payload::Discover(TransportDiscover::new()),
            ))
            .await?;
        let ControlReply::Offer(offer) =
            read_registration(&mut control, ControlPhase::Discover(&discover)).await?
        else {
            return Err(RegistrationError::Hold(anyhow!(
                "Expected Transport V1 Offer"
            )));
        };
        let relay = OfferedRelay::from_offer(offer)
            .and_then(|offer| offer.context("Transport V1 Offer contains no QUIC relay"))
            .map_err(RegistrationError::Hold)?;
        let route = host_route(&settings.service);
        if !route.quic_eligible(Purpose::Desktop, None, Some(relay.address())) {
            return Err(RegistrationError::Hold(anyhow!(
                "Host policy excludes the offered relay"
            )));
        }
        let purposes = if settings.allow_files {
            &[Purpose::Desktop, Purpose::Files][..]
        } else {
            &[Purpose::Desktop][..]
        };
        let mut advertisement = HostAdvertisement::Base;
        if settings.allow_files
            && relay.supports_files_recovery(profile)
            && route.quic_eligible(Purpose::Files, None, Some(relay.address()))
        {
            // Keep time for Base registration if the optional recovery probe fails.
            let now = Instant::now();
            let probe_deadline = now + registration_deadline.saturating_duration_since(now) / 2;
            let probe = async {
                let authority = settings
                    .recovery_authority(Purpose::Files, relay.address(), profile, probe_deadline)
                    .await?;
                authority.probe_relay(relay.address()).await
            };
            match time::timeout_at(probe_deadline, probe).await {
                Ok(Ok(())) => advertisement = HostAdvertisement::FilesRecovery,
                Ok(Err(error)) => log::trace!("Transport V1 Files registration probe: {error:#}"),
                Err(error) => log::trace!("Transport V1 Files registration probe: {error}"),
            }
        }
        let mut caps = PeerCapabilities::encode(
            purposes,
            profile.incoming_preference,
            route.local_wires,
            PeerProfile::Base,
        );
        caps.peer_features = advertisement.mask();
        let caps = caps
            .write_to_bytes()
            .map_err(|error| RegistrationError::Hold(error.into()))?;
        let mut request = RendezvousMessage::new();
        request.set_register_pk(RegisterPk {
            id: settings.target.clone(),
            pk: device_pk.0.to_vec().into(),
            transport_capabilities: caps.clone().into(),
            ..Default::default()
        });
        control.send(&request).await?;
        let ControlReply::RegistrationChallenge(response) =
            read_registration(&mut control, ControlPhase::RegistrationChallenge).await?
        else {
            return Err(RegistrationError::Hold(anyhow!(
                "Expected Transport V1 registration challenge"
            )));
        };
        let claims = &response.transport_challenge.claims;
        let now = unix_time().map_err(RegistrationError::Hold)?;
        let (challenge, expires) =
            check_challenge(claims, &profile.authority_id, &settings.target, &caps, now)
                .map_err(RegistrationError::Hold)?;
        let signature =
            current_proof(settings, device_pk, claims).map_err(RegistrationError::Hold)?;
        let proof = negotiation(
            challenge,
            Payload::HostProof(TransportHostProof {
                signature: signature.to_bytes().to_vec().into(),
                ..Default::default()
            }),
        );
        time::timeout(Duration::from_secs(expires - now), async {
            control.send(&proof).await?;
            let status = read_registration(&mut control, ControlPhase::Result(&challenge)).await?;
            if !matches!(
                status,
                ControlReply::Result(TransportStatus::TRANSPORT_STATUS_ACCEPTED)
            ) {
                return Err(RegistrationError::Hold(anyhow!(
                    "Transport V1 host proof was refused"
                )));
            }
            Ok((relay, advertisement))
        })
        .await
        .map_err(|error| RegistrationError::Retry(error.into()))?
    };
    let (relay, advertisement) = time::timeout_at(registration_deadline, operation)
        .await
        .map_err(|error| RegistrationError::Retry(error.into()))??;
    Ok((control, relay, advertisement))
}

async fn read_registration(
    control: &mut ControlClient,
    phase: ControlPhase<'_>,
) -> Result<ControlReply, RegistrationError> {
    admission::recv_control(control, phase)
        .await?
        .ok_or_else(|| RegistrationError::Retry(anyhow!("Transport V1 control connection closed")))
}

fn check_challenge(
    raw: &[u8],
    authority: &str,
    target: &str,
    capabilities: &[u8],
    now: u64,
) -> ResultType<(Id, u64)> {
    admission::unique_fields(raw, &[10, 18, 26, 32, 42, 50])?;
    let claims = TransportRegistrationClaims::parse_from_bytes(raw)?;
    let challenge = claims.challenge_id.as_ref().try_into()?;
    ensure!(
        claims.nonce.len() == 16
            && claims.authority == authority
            && claims.host_id == target
            && claims.claimed_capabilities_digest.as_ref() == sha256::hash(capabilities).0
            && claims.expires.checked_sub(now).is_some_and(|remaining| {
                (1..=(REGISTRATION_DEADLINE + CHALLENGE_CLOCK_SKEW).as_secs()).contains(&remaining)
            }),
        "Transport V1 registration challenge does not match this host"
    );
    Ok((challenge, claims.expires))
}

fn current_proof(
    settings: &HostSettings,
    device_pk: &sign::PublicKey,
    claims: &[u8],
) -> ResultType<sign::Signature> {
    ensure!(settings.current(), "Transport V1 host settings changed");
    let (current, secret) =
        read_device_key().context("Transport V1 device identity unavailable")?;
    ensure!(
        current == *device_pk,
        "Transport V1 device identity changed"
    );
    Ok(sign::sign_detached(
        &[HOST_PROOF_DOMAIN, claims].concat(),
        &secret,
    ))
}

fn negotiation(id: Id, payload: Payload) -> RendezvousMessage {
    let mut message = RendezvousMessage::new();
    message.set_transport_negotiation(TransportNegotiation {
        version: VERSION,
        attempt_id: id.to_vec().into(),
        payload: Some(payload),
        ..Default::default()
    });
    message
}

async fn serve_invitations(
    server: &ServerPtr,
    profile: &Arc<Profile>,
    settings: &Arc<HostSettings>,
    mut control: ControlClient,
    relay: OfferedRelay,
    advertisement: HostAdvertisement,
) -> RegistrationError {
    control.set_receive_idle_timeout(PROVEN_CONTROL_IDLE_TIMEOUT);
    let relay = Arc::new(relay);
    let (_generation, active) = watch::channel(());
    let mut pending = JoinSet::<ResultType<(Stream, HostAdmission)>>::new();
    loop {
        let incoming = {
            // Finishing an invitation must not cancel a Pong or Close flush in progress.
            let incoming = read_registration(&mut control, ControlPhase::Invitation);
            tokio::pin!(incoming);
            loop {
                tokio::select! {
                    incoming = &mut incoming => break incoming,
                    ready = pending.join_next(), if !pending.is_empty() => {
                        match ready {
                            Some(Ok(Ok((stream, admission)))) if admission.current() && admission.ready_for_handoff() => {
                                let server = server.clone();
                                let origin = admission.control_origin;
                                let meta = ConnectionMeta { transport_v1: Some(admission), ..Default::default() };
                                tokio::spawn(async move {
                                    if let Err(error) = server::create_tcp_connection(server, stream, origin, true, meta).await {
                                        hbb_common::throttled_log!(MAX_RETRY, warn, "Transport V1 host connection: {error:#}");
                                    }
                                });
                            }
                            Some(Ok(Err(error))) => hbb_common::throttled_log!(MAX_RETRY, warn, "Transport V1 host relay: {error:#}"),
                            Some(Err(error)) => log::warn!("Transport V1 host invitation task: {error}"),
                            _ => {},
                        }
                    }
                }
            }
        };
        let invitation = match incoming {
            Ok(ControlReply::Invitation(invitation)) => invitation,
            Ok(_) => {
                return RegistrationError::Hold(anyhow!("Unexpected protected host message"));
            }
            Err(error) => return error,
        };
        if pending.len() >= MAX_PENDING_INVITATIONS || !settings.current() {
            continue;
        }
        match admit_invitation(
            invitation,
            profile,
            settings,
            &relay,
            active.clone(),
            advertisement,
        ) {
            Ok((admission, ticket)) => {
                let profile = profile.clone();
                let relay = relay.clone();
                pending.spawn(redeem_invitation(profile, relay, admission, ticket));
            }
            Err(error) => hbb_common::throttled_log!(
                MAX_RETRY,
                warn,
                "Transport V1 host invitation: {error:#}"
            ),
        }
    }
}

fn admit_invitation(
    invitation: RequestRelay,
    profile: &Profile,
    settings: &Arc<HostSettings>,
    relay: &OfferedRelay,
    active: watch::Receiver<()>,
    advertisement: HostAdvertisement,
) -> ResultType<(HostAdmission, VerifiedAdmission)> {
    ensure!(
        invitation.id == settings.target
            && invitation.secure
            && invitation.uuid.is_empty()
            && invitation.relay_server.is_empty()
            && invitation.licence_key.is_empty()
            && invitation.token.is_empty()
            && invitation.switch_code.is_empty()
            && invitation.control_permissions.is_none()
            && invitation.controlled_context.is_none(),
        "Invalid Transport V1 invitation fields"
    );
    let mut details = invitation
        .transport_invitation
        .into_option()
        .context("Missing invitation")?;
    let purpose = Purpose::from_conn_type(
        details
            .purpose
            .enum_value()
            .map_err(|_| anyhow!("Unknown invitation purpose"))?,
    )
    .context("Unsupported Transport V1 invitation purpose")?;
    ensure!(
        invitation.conn_type.enum_value() == Ok(purpose.conn_type())
            && (purpose != Purpose::Files || settings.allow_files)
            && host_route(&settings.service).quic_eligible(purpose, None, Some(relay.address())),
        "Transport V1 invitation purpose is not permitted"
    );
    relay.require_match(details.relay.as_ref())?;
    let control_origin = decode_control_origin(&invitation.socket_addr)?;
    let mut ticket = admission::verify_ticket(
        details
            .host_ticket
            .take()
            .context("Missing host relay ticket")?,
        &profile.issuer_key,
        &ExpectedAdmission {
            issuer: &profile.authority_id,
            audience: relay.authority_id(),
            attempt: details.attempt_id.as_ref().try_into()?,
            pairing: details.pairing_id.as_ref().try_into()?,
            role: TransportRole::TRANSPORT_ROLE_HOST,
            target: &settings.target,
            purpose,
            expires: None,
        },
        unix_time()?,
    )?;
    let ceiling = advertisement.for_purpose(purpose);
    ensure!(
        ticket.peer_profile() == ticket.peer_profile().intersect(ceiling),
        "The signed Transport V1 peer selection exceeds the proven host advertisement"
    );
    let recovery = ticket
        .take_recovery_handshake()
        .map(|handshake| Arc::new(Mutex::new(Some(RecoveryHandoff::Pending(handshake)))));
    Ok((
        HostAdmission {
            settings: settings.clone(),
            purpose,
            control_origin,
            active,
            recovery,
        },
        ticket,
    ))
}

async fn redeem_invitation(
    profile: Arc<Profile>,
    relay: Arc<OfferedRelay>,
    admission: HostAdmission,
    ticket: VerifiedAdmission,
) -> ResultType<(Stream, HostAdmission)> {
    ensure!(
        admission.current(),
        "Transport V1 host registration changed"
    );
    let seconds = ticket
        .expires()
        .checked_sub(unix_time()?)
        .filter(|remaining| *remaining > 0)
        .context("Transport V1 host invitation expired")?;
    let deadline = Instant::now() + Duration::from_secs(seconds.min(30));
    if let Some(slot) = &admission.recovery {
        let handshake = match slot.lock().unwrap().take() {
            Some(RecoveryHandoff::Pending(handshake)) => handshake,
            _ => bail!("Missing original Transport V1 recovery selection"),
        };
        let expires = ticket.expires();
        let redeem = async {
            let authority = admission
                .settings
                .recovery_authority(admission.purpose, relay.address(), &profile, deadline)
                .await?;
            let (stream, selected) =
                admission::redeem_recovery(&profile, &relay, ticket, authority, deadline).await?;
            let installed = selected.inspect().await?;
            ensure!(
                admission.current() && unix_time()? < expires,
                "Transport V1 host invitation expired"
            );
            let mut slot = slot.lock().unwrap();
            let mut pending = Some(RecoveryHandoff::Redeemed(handshake, selected));
            installed.submit(|| *slot = pending.take())?;
            Ok::<_, Error>(stream)
        };
        let stream = tokio::select! {
            biased;
            _ = admission.registration_closed() => bail!("Transport V1 host registration changed"),
            result = time::timeout_at(deadline, redeem) => result??,
        };
        return Ok((stream, admission));
    }
    let local_ip = if relay.address().is_ipv4() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    };
    let socket = UdpSocket::bind(SocketAddr::new(local_ip, 0))?;
    let stream =
        admission::redeem(&profile, &relay, ticket, RelayDial::Base(socket), deadline).await?;
    Ok((stream, admission))
}

fn unix_time() -> ResultType<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn decode_control_origin(bytes: &[u8]) -> ResultType<SocketAddr> {
    let (ip, port) = if bytes.len() == 18 {
        (
            IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(&bytes[..16])?)),
            u16::from_le_bytes(bytes[16..].try_into()?),
        )
    } else {
        ensure!(
            (1..=11).contains(&bytes.len()) && bytes.last() != Some(&0),
            "Invalid HBBS control address length"
        );
        let mut padded = [0; 16];
        padded[..bytes.len()].copy_from_slice(bytes);
        let encoded = u128::from_le_bytes(padded);
        let time = (encoded >> 17) & u128::from(u32::MAX);
        let ip = (encoded >> 49)
            .checked_sub(time)
            .context("Malformed HBBS control address")?;
        let port = (encoded & 0x1_ffff)
            .checked_sub(time & 0xffff)
            .context("Malformed HBBS control port")?;
        (
            IpAddr::V4(Ipv4Addr::from(u32::try_from(ip)?.to_le_bytes())),
            u16::try_from(port)?,
        )
    };
    let ip = ip.to_canonical();
    ensure!(
        port != 0 && !ip.is_unspecified() && !ip.is_multicast() && ip != Ipv4Addr::BROADCAST,
        "Invalid HBBS control address"
    );
    Ok(SocketAddr::new(ip, port))
}

#[derive(Clone)]
pub(crate) struct HostAdmission {
    settings: Arc<HostSettings>,
    purpose: Purpose,
    control_origin: SocketAddr,
    active: watch::Receiver<()>,
    recovery: Option<Arc<Mutex<Option<RecoveryHandoff>>>>,
}

enum RecoveryHandoff {
    Pending(RecoveryHandshake),
    Redeemed(RecoveryHandshake, RecoverySetup),
    Verified(admission::RecoveryHandoff),
}

impl HostAdmission {
    pub(crate) fn is_selected_desktop(&self) -> bool {
        // The signed selection owns this slot for its lifetime, including after a take.
        self.purpose == Purpose::Desktop && self.recovery.is_some()
    }

    pub(crate) fn is_files(&self) -> bool {
        self.purpose == Purpose::Files
    }

    pub(crate) fn current(&self) -> bool {
        self.active.has_changed().is_ok() && self.settings.current()
    }

    pub(crate) async fn registration_closed(&self) {
        let mut active = self.active.clone();
        let _closed = active.changed().await;
    }

    fn ready_for_handoff(&self) -> bool {
        let Some(slot) = &self.recovery else {
            return true;
        };
        matches!(&*slot.lock().unwrap(), Some(RecoveryHandoff::Redeemed(_, setup)) if setup.valid_for_handoff())
    }

    #[allow(dead_code)]
    pub(crate) fn take_verified_recovery(
        &self,
        expected: Purpose,
        stream: &Stream,
    ) -> ResultType<Option<admission::RecoveryHandoff>> {
        ensure!(
            self.purpose == expected
                && self.current()
                && stream.is_secured()
                && stream.quic_control().is_some_and(|leg| !leg.is_closed()),
            "Invalid Transport V1 {expected:?} admission"
        );
        let Some(slot) = &self.recovery else {
            return Ok(None);
        };
        let handoff = {
            let mut slot = slot.lock().unwrap();
            ensure!(
                !matches!(slot.as_ref(), Some(RecoveryHandoff::Verified(recovery)) if recovery.verified.purpose() != expected),
                "Mismatched Transport V1 recovery purpose"
            );
            slot.take()
        };
        let Some(RecoveryHandoff::Verified(recovery)) = handoff else {
            bail!("Missing original Transport V1 recovery handoff");
        };
        ensure!(
            recovery.matches_leg(stream),
            "Mismatched Transport V1 recovery leg"
        );
        Ok(Some(recovery))
    }

    pub(crate) fn matches_login(&self, login: &LoginRequest, files: bool, desktop: bool) -> bool {
        login.username == self.settings.target
            && login.os_login.is_none()
            && match self.purpose {
                Purpose::Desktop => desktop && login.union.is_none(),
                Purpose::Files => {
                    files && matches!(login.union, Some(login_request::Union::FileTransfer(_)))
                }
            }
    }

    pub(crate) fn check_prelogin_record(&self, bytes: &[u8], awaiting_2fa: bool) -> ResultType<()> {
        let check =
            check_prelogin_record(bytes, &self.settings.target, self.purpose, awaiting_2fa)?;
        if matches!(check, PreloginRecord::Login | PreloginRecord::Auth2fa) {
            ensure!(self.current(), "Transport V1 host admission is stale");
        }
        Ok(())
    }

    pub(crate) async fn identity_handshake(
        &self,
        stream: &mut Stream,
        secure: bool,
    ) -> ResultType<()> {
        ensure!(
            secure && stream.quic_control().is_some() && self.current(),
            "Transport V1 host admission is stale"
        );
        let (current, secret) =
            read_device_key().context("Transport V1 device identity unavailable")?;
        ensure!(
            self.settings.device_pk == Some(current),
            "Transport V1 device identity changed"
        );
        let (ephemeral, ephemeral_secret) = box_::gen_keypair();
        let identity = IdPk {
            id: self.settings.target.clone(),
            pk: ephemeral.0.to_vec().into(),
            kx_version: tcp::KX_VERSION_LATEST,
            ..Default::default()
        };
        let mut message = Message::new();
        message.set_signed_id(SignedId {
            id: sign::sign(&identity.write_to_bytes()?, &secret).into(),
            ..Default::default()
        });
        drop(secret);
        let exchange = async {
            let exchange_timeout = Duration::from_millis(CONNECT_TIMEOUT);
            time::timeout(exchange_timeout, stream.send(&message)).await??;
            let deadline = Instant::now() + exchange_timeout;
            let bytes = time::timeout_at(deadline, stream.next())
                .await?
                .context("Missing Transport V1 peer exchange")??;
            install_peer_key(stream, &bytes, &ephemeral, &ephemeral_secret)?;
            if let Some(handoff) = &self.recovery {
                let Some(RecoveryHandoff::Redeemed(handshake, setup)) =
                    handoff.lock().unwrap().take()
                else {
                    bail!("Missing Transport V1 recovery handshake");
                };
                let finish = async {
                    let verified = handshake
                        .exchange(stream, &self.settings.target, current)
                        .await?;
                    let installed = setup.inspect().await?;
                    let recovery = setup.join(verified, stream)?;
                    Ok::<_, Error>((recovery, installed))
                };
                let (recovery, installed) = time::timeout_at(deadline, finish).await??;
                stream.set_max_packet_length(server::MAX_UNAUTHORIZED_MESSAGE);
                let mut slot = handoff.lock().unwrap();
                let mut pending = Some(RecoveryHandoff::Verified(recovery));
                installed.submit(|| *slot = pending.take())?;
            }
            ensure!(self.current(), "Transport V1 host registration changed");
            Ok(())
        };
        tokio::select! {
            biased;
            _ = self.registration_closed() => bail!("Transport V1 host registration changed"),
            result = exchange => result,
        }
    }
}

fn install_peer_key(
    stream: &mut Stream,
    bytes: &[u8],
    ephemeral: &box_::PublicKey,
    ephemeral_secret: &box_::SecretKey,
) -> ResultType<()> {
    let reply = peer_exchange_reply(bytes)?;
    let key = tcp::Encrypt::decode(
        &reply.symmetric_value,
        &reply.asymmetric_value,
        ephemeral_secret,
    )?;
    stream.set_negotiated_key(
        key,
        false,
        &tcp::KxTranscript {
            initiator_pk: &reply.asymmetric_value,
            responder_pk: &ephemeral.0,
            advertised: tcp::KX_VERSION_LATEST,
            picked: reply.kx_version,
        },
    )?;
    ensure!(
        stream.is_secured(),
        "Transport V1 peer encryption was not installed"
    );
    Ok(())
}

fn peer_exchange_reply(bytes: &[u8]) -> ResultType<PublicKey> {
    let (tag, body) = single_record(bytes)?;
    ensure!(tag == 34, "Expected a Transport V1 peer key exchange");
    admission::unique_fields(&body, &[10, 18, 24])?;
    let reply = PublicKey::parse_from_bytes(&body)?;
    ensure!(
        reply.asymmetric_value.len() == box_::PUBLICKEYBYTES
            && reply.symmetric_value.len()
                == box_::MACBYTES + hbb_common::sodiumoxide::crypto::secretbox::KEYBYTES
            && (1..=tcp::KX_VERSION_LATEST).contains(&reply.kx_version),
        "Invalid Transport V1 peer key exchange"
    );
    Ok(reply)
}

fn single_record(bytes: &[u8]) -> ResultType<(u32, Vec<u8>)> {
    let mut wire = CodedInputStream::from_bytes(bytes);
    let tag = wire
        .read_raw_tag_or_eof()?
        .context("Empty Transport V1 peer record")?;
    ensure!(tag & 7 == 2, "Invalid Transport V1 peer record");
    let payload = wire.read_bytes()?;
    wire.check_eof()?;
    Ok((tag, payload))
}

enum PreloginRecord {
    Login,
    Auth2fa,
    Control,
}

fn check_prelogin_record(
    bytes: &[u8],
    target: &str,
    purpose: Purpose,
    awaiting_2fa: bool,
) -> ResultType<PreloginRecord> {
    let (tag, body) = single_record(bytes)?;
    match tag {
        42 => {
            admission::unique_fields(&body, &[8, 16, 24, 32])?;
            Ok(PreloginRecord::Control)
        }
        154 => {
            admission::unique_fields(&body, &[74])?;
            ensure!(!body.is_empty(), "Expected a Transport V1 close reason");
            Ok(PreloginRecord::Control)
        }
        218 if awaiting_2fa => {
            admission::unique_fields(&body, &[10, 18, 24])?;
            Ok(PreloginRecord::Auth2fa)
        }
        58 => {
            check_login_record(&body, target, purpose)?;
            Ok(PreloginRecord::Login)
        }
        _ => bail!("Unexpected Transport V1 prelogin message"),
    }
}

fn check_login_record(bytes: &[u8], target: &str, purpose: Purpose) -> ResultType<()> {
    let fields = &[
        10, 18, 34, 42, 50, 58, 72, 80, 90, 106, 114, 138, 146, 152, 162,
    ];
    admission::unique_fields(bytes, fields)?;
    let login = LoginRequest::parse_from_bytes(bytes)?;
    if !login.remember_v2.is_empty() {
        crate::remembered::Request::parse(&login.remember_v2)?;
    }
    ensure!(
        login.username == target,
        "Transport V1 login target changed"
    );
    if let Some(options) = login.option.as_ref() {
        ensure!(
            purpose == Purpose::Desktop
                && options.terminal_persistent.value() == 0
                && options
                    .special_fields
                    .unknown_fields()
                    .iter()
                    .next()
                    .is_none(),
            "Unsupported Transport V1 login options"
        );
    }
    match (purpose, login.union) {
        (Purpose::Desktop, None) => Ok(()),
        (Purpose::Files, Some(login_request::Union::FileTransfer(files))) => {
            ensure!(
                files
                    .special_fields
                    .unknown_fields()
                    .iter()
                    .next()
                    .is_none(),
                "Unknown Transport V1 file login field"
            );
            Ok(())
        }
        _ => bail!("Transport V1 login purpose does not match the invitation"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{FileTransfer, OSLogin, PortForward, SwitchSidesResponse};

    #[test]
    fn transport_v1_prelogin_rejects_conflicting_purpose_and_alternate_authorization() {
        fn encode(login: LoginRequest) -> Vec<u8> {
            let mut message = Message::new();
            message.set_login_request(login);
            message.write_to_bytes().unwrap()
        }

        let target = "123456789";
        let desktop = LoginRequest {
            username: target.into(),
            ..Default::default()
        };
        let mut files = desktop.clone();
        files.set_file_transfer(FileTransfer::new());
        let desktop_record = encode(desktop.clone());
        let file_record = encode(files);
        let valid =
            |record: &[u8], purpose| check_prelogin_record(record, target, purpose, false).is_ok();
        assert!(valid(&desktop_record, Purpose::Desktop));
        assert!(valid(&file_record, Purpose::Files));
        assert!(!valid(&file_record, Purpose::Desktop));
        assert!(!valid(&desktop_record, Purpose::Files));

        let mut wrong_target = desktop.clone();
        wrong_target.username = "987654321".into();
        assert!(!valid(&encode(wrong_target), Purpose::Desktop));
        let mut terminal_scope = desktop.clone();
        terminal_scope.os_login = Some(OSLogin::default()).into();
        assert!(!valid(&encode(terminal_scope), Purpose::Desktop));
        let mut alternate = desktop;
        alternate.set_port_forward(PortForward::new());
        assert!(!valid(
            &[encode(alternate), desktop_record.clone()].concat(),
            Purpose::Desktop
        ));
        let mut competing = file_record.clone();
        competing[1] += 2;
        competing.splice(2..2, [66, 0]);
        assert!(!valid(&competing, Purpose::Files));
        let mut unknown = file_record;
        unknown[1] += 3;
        unknown.extend([0xaa, 0x01, 0]);
        assert!(!valid(&unknown, Purpose::Files));
        let mut switch = Message::new();
        switch.set_switch_sides_response(SwitchSidesResponse::new());
        assert!(!valid(&switch.write_to_bytes().unwrap(), Purpose::Desktop));
    }

    #[test]
    fn transport_v1_registration_checks_exact_capabilities_and_control_origin() {
        hbb_common::sodiumoxide::init().unwrap();
        let caps = b"exact capabilities";
        let claims = TransportRegistrationClaims {
            challenge_id: vec![3; 16].into(),
            nonce: vec![9; 16].into(),
            claimed_capabilities_digest: sha256::hash(caps).0.to_vec().into(),
            expires: 90,
            authority: "hbbs".into(),
            host_id: "123456789".into(),
            ..Default::default()
        };
        let raw = claims.write_to_bytes().unwrap();
        assert_eq!(
            check_challenge(&raw, "hbbs", "123456789", caps, 82).unwrap(),
            ([3; 16], 90)
        );
        assert!(check_challenge(&raw, "other", "123456789", caps, 82).is_err());
        assert!(check_challenge(&raw, "hbbs", "123456789", b"changed", 82).is_err());
        assert!(check_challenge(&raw, "hbbs", "123456789", caps, 90).is_err());

        for address in ["192.0.2.3:65535", "[2001:db8::a]:1"] {
            let address: SocketAddr = address.parse().unwrap();
            assert_eq!(
                decode_control_origin(&hbb_common::AddrMangle::encode(address)).unwrap(),
                address
            );
        }
        assert!(decode_control_origin(&[0, 0, 2]).is_err());
        assert!(decode_control_origin(&[255; 16]).is_err());
        assert!(decode_control_origin(&[0; 18]).is_err());
    }

    #[test]
    fn transport_v1_peer_exchange_rejects_plaintext_repair_and_shadowed_keys() {
        let mut key = Message::new();
        key.set_public_key(PublicKey::new());
        let empty = key.write_to_bytes().unwrap();
        assert!(peer_exchange_reply(&empty).is_err());
        key.set_public_key(PublicKey {
            asymmetric_value: vec![3; box_::PUBLICKEYBYTES].into(),
            symmetric_value: vec![
                4;
                box_::MACBYTES
                    + hbb_common::sodiumoxide::crypto::secretbox::KEYBYTES
            ]
            .into(),
            kx_version: tcp::KX_VERSION_LATEST,
            ..Default::default()
        });
        let current = key.write_to_bytes().unwrap();
        assert!(peer_exchange_reply(&current).is_ok());
        assert!(peer_exchange_reply(&[empty, current].concat()).is_err());
        key.mut_public_key().kx_version = 0;
        assert!(peer_exchange_reply(&key.write_to_bytes().unwrap()).is_err());
    }
}
