#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use super::authority::AuthorityScope;
use super::{
    authority::{
        AuthorityCheck, AuthorityError, AuthorityLease, AuthorityReservation,
        AuthorityTerminalGuard, ProfileFingerprint,
    },
    config::Profile,
    host::{DesktopHostProfile, RecoveryHostProfile},
    policy::{files_recovery_enabled, PeerProfile, Purpose},
    valid_identity, MAX_FRAME_BYTES, QUIC_FEATURE, VERSION,
};
use crate::platform::transport_v1::{
    self as routes, RouteBinding, RouteCandidate, RouteLease, RoutePolicyDecision,
};
use hbb_common::{
    anyhow::{anyhow, ensure, Context, Error},
    protobuf::{rt::WireType, CodedInputStream, Enum, Message, MessageField},
    rendezvous_proto::{
        relay_attachment, RegisterPkResponse, RelayAttachment, RelayReady, RelayRedeem,
        RendezvousMessage, RequestRelay, TransportAdmission, TransportAdmissionClaims,
        TransportGrant, TransportLegKind, TransportOffer, TransportRelayEndpoint, TransportRole,
        TransportSessionReady, TransportStatus,
    },
    sodiumoxide::crypto::{secretbox, sign},
    thiserror,
    tokio::{
        self,
        time::{self, Instant},
    },
    transport_v1::{
        control::{ControlClient, ControlError, Trust},
        quic::{self, LegControl, QuicError},
    },
    ResultType, Stream,
};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::Arc,
};

const ADMISSION_DOMAIN: &[u8] = b"RustDesk relay admission v1\0";
const CLOCK_SKEW_SECS: u64 = 5;
const MAX_LIFETIME_SECS: u64 = 30;
const QUIC_LEG: TransportLegKind = TransportLegKind::TRANSPORT_LEG_KIND_QUIC;
const SERVICE_FEATURES: u64 = 0b11;
const PEER_SELECTION_SERVICE: u64 = 0x4;
const SCOPED_HOST_SERVICE: u64 = 0x8;
const SESSION_READY_BYTES: usize = 64;
const RELAY_FIELDS: WireFields<'static> = WireFields::leaf(&[10, 18, 26, 32]);
const TICKET_FIELDS: WireFields<'static> = WireFields::leaf(&[10, 18]);
const INVITATION_FIELDS: WireFields<'static> = WireFields {
    allowed: &[10, 18, 26, 34, 40],
    children: &[(26, RELAY_FIELDS), (34, TICKET_FIELDS)],
};
pub(crate) type Id = [u8; 16];

pub(crate) enum ControlPhase<'a> {
    Discover(&'a Id),
    Prepare(&'a Id),
    Result(&'a Id),
    RegistrationChallenge,
    Invitation,
}

pub(crate) enum ControlReply {
    Offer(TransportOffer),
    Grant(TransportGrant),
    Result(TransportStatus),
    RegistrationChallenge(RegisterPkResponse),
    Invitation(RequestRelay),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ControlReceiveError {
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error("Invalid Transport V1 control reply: {0}")]
    Protocol(#[source] Error),
}

pub(crate) async fn recv_control(
    control: &mut ControlClient,
    phase: ControlPhase<'_>,
) -> Result<Option<ControlReply>, ControlReceiveError> {
    control
        .recv_binary()
        .await?
        .map(|bytes| decode_control(&bytes, phase))
        .transpose()
        .map_err(ControlReceiveError::Protocol)
}

fn decode_control(raw: &[u8], phase: ControlPhase<'_>) -> ResultType<ControlReply> {
    let (attempt, payloads) = match phase {
        ControlPhase::Discover(id) => (id, &[34, 66][..]),
        ControlPhase::Prepare(id) => (id, &[50, 66][..]),
        ControlPhase::Result(id) => (id, &[66][..]),
        ControlPhase::RegistrationChallenge => {
            let bytes = outer_message(raw, 130)?;
            unique_fields_with_children(&bytes, &[8018], &[(8018, WireFields::leaf(&[10]))])?;
            let response = RegisterPkResponse::parse_from_bytes(&bytes)?;
            ensure!(
                response.transport_challenge.is_some(),
                "Missing Transport V1 registration challenge"
            );
            return Ok(ControlReply::RegistrationChallenge(response));
        }
        ControlPhase::Invitation => {
            let bytes = outer_message(raw, 146)?;
            unique_fields_with_children(
                &bytes,
                &[10, 26, 40, 56, 8018],
                &[(8018, INVITATION_FIELDS)],
            )?;
            let invitation = RequestRelay::parse_from_bytes(&bytes)?;
            ensure!(
                invitation.transport_invitation.is_some(),
                "Missing Transport V1 invitation"
            );
            return Ok(ControlReply::Invitation(invitation));
        }
    };
    let bytes = outer_message(raw, 242)?;
    let (tag, reply) = correlated_payload(&bytes, attempt, payloads)?;
    match tag {
        34 => {
            unique_fields_with_children(&reply, &[10, 16], &[(10, RELAY_FIELDS)])?;
            Ok(ControlReply::Offer(TransportOffer::parse_from_bytes(
                &reply,
            )?))
        }
        50 => {
            unique_fields_with_children(
                &reply,
                &[10, 18, 26, 34, 42, 48],
                &[(18, RELAY_FIELDS), (42, TICKET_FIELDS)],
            )?;
            check_grant_host_peer_features(&reply)?;
            Ok(ControlReply::Grant(TransportGrant::parse_from_bytes(
                &reply,
            )?))
        }
        66 => Ok(ControlReply::Result(result_status(&reply, true)?)),
        _ => Err(anyhow!("Unexpected Transport V1 control reply")),
    }
}

fn check_grant_host_peer_features(grant: &[u8]) -> ResultType<()> {
    let mut wire = CodedInputStream::from_bytes(grant);
    wire.push_limit(grant.len() as u64)?;
    while let Some(tag) = wire.read_raw_tag_or_eof()? {
        if tag == 26 {
            let length = wire.read_raw_varint32()?;
            wire.push_limit(u64::from(length))?;
            let mut seen = false;
            while let Some(tag) = wire.read_raw_tag_or_eof()? {
                if tag >> 3 == 1 {
                    ensure!(
                        tag == 8 && !seen,
                        "Invalid Transport V1 host peer features field"
                    );
                    seen = true;
                }
                wire.skip_field(
                    WireType::new(tag & 7)
                        .context("Invalid Transport V1 capabilities field type")?,
                )?;
            }
            return Ok(());
        }
        wire.skip_field(WireType::new(tag & 7).context("Invalid Transport V1 grant field type")?)?;
    }
    Ok(())
}

fn result_status(bytes: &[u8], has_reason: bool) -> ResultType<TransportStatus> {
    let mut wire = CodedInputStream::from_bytes(bytes);
    let (mut status, mut reason) = (None, false);
    while let Some(tag) = wire.read_raw_tag_or_eof()? {
        match tag {
            8 if status.is_none() => status = Some(i32::try_from(wire.read_uint64()?)?),
            18 if has_reason && !reason => {
                wire.read_string()?;
                reason = true;
            }
            _ => return Err(anyhow!("Unexpected or repeated Transport V1 result field")),
        }
    }
    status
        .and_then(TransportStatus::from_i32)
        .filter(|status| *status != TransportStatus::TRANSPORT_STATUS_UNSPECIFIED)
        .context("Missing or unknown Transport V1 result status")
}

fn outer_message(bytes: &[u8], expected_tag: u32) -> ResultType<Vec<u8>> {
    ensure!(
        bytes.len() <= MAX_FRAME_BYTES,
        "Oversized Transport V1 message"
    );
    let mut wire = CodedInputStream::from_bytes(bytes);
    ensure!(
        wire.read_raw_tag_or_eof()? == Some(expected_tag),
        "Unexpected Transport V1 message"
    );
    let body = wire.read_bytes()?;
    wire.check_eof()?;
    Ok(body)
}

fn correlated_payload(bytes: &[u8], attempt: &Id, allowed: &[u32]) -> ResultType<(u32, Vec<u8>)> {
    // The generated oneof decoder would discard an earlier competing payload.
    let mut wire = CodedInputStream::from_bytes(bytes);
    let (mut version, mut correlation, mut payload) = (false, false, None);
    while let Some(tag) = wire.read_raw_tag_or_eof()? {
        match tag {
            8 if !version => {
                ensure!(
                    wire.read_uint64()? == u64::from(VERSION),
                    "Unexpected Transport V1 version"
                );
                version = true;
            }
            18 if !correlation => {
                ensure!(
                    wire.read_bytes()?.as_slice() == attempt,
                    "Unexpected Transport V1 attempt ID"
                );
                correlation = true;
            }
            tag if payload.is_none() && allowed.contains(&tag) => {
                payload = Some((tag, wire.read_bytes()?));
            }
            _ => return Err(anyhow!("Unexpected or repeated Transport V1 field")),
        }
    }
    ensure!(
        version && correlation,
        "Missing Transport V1 version or attempt ID"
    );
    payload.context("Missing Transport V1 payload")
}

pub(super) fn unique_fields(bytes: &[u8], allowed: &[u32]) -> ResultType<()> {
    unique_fields_with_children(bytes, allowed, &[])
}

struct WireFields<'a> {
    allowed: &'a [u32],
    children: &'a [(u32, WireFields<'a>)],
}

impl<'a> WireFields<'a> {
    const fn leaf(allowed: &'a [u32]) -> Self {
        Self {
            allowed,
            children: &[],
        }
    }
}

fn unique_fields_with_children(
    bytes: &[u8],
    allowed: &[u32],
    children: &[(u32, WireFields<'_>)],
) -> ResultType<()> {
    let mut wire = CodedInputStream::from_bytes(bytes);
    let mut seen = 0u32;
    while let Some(tag) = wire.read_raw_tag_or_eof()? {
        let field = allowed
            .iter()
            .position(|allowed| *allowed == tag)
            .context("Unexpected Transport V1 field")?;
        let bit = 1 << field;
        ensure!(seen & bit == 0, "Repeated Transport V1 field");
        seen |= bit;
        match children.iter().find(|(field, _)| *field == tag) {
            Some((_, fields)) => {
                unique_fields_with_children(&wire.read_bytes()?, fields.allowed, fields.children)?
            }
            None => {
                wire.skip_field(WireType::new(tag & 7).context("Invalid Transport V1 field type")?)?
            }
        }
    }
    Ok(())
}

pub(crate) struct OfferedRelay {
    descriptor: TransportRelayEndpoint,
    address: SocketAddr,
    pub(super) selects_peer_features: bool,
    scopes_host_peer_features: bool,
}

impl OfferedRelay {
    pub(crate) fn from_offer(mut offer: TransportOffer) -> ResultType<Option<Self>> {
        ensure!(
            offer.service_features & SERVICE_FEATURES == SERVICE_FEATURES,
            "Incomplete Transport V1 service features"
        );
        let Some(endpoint) = offer.endpoints.pop() else {
            return Ok(None);
        };
        ensure!(
            offer.endpoints.is_empty(),
            "Multiple Transport V1 relays were offered"
        );
        ensure!(
            valid_identity(&endpoint.authority_id)
                && endpoint.leg_features == QUIC_FEATURE
                && endpoint.profile_id.is_empty()
                && endpoint
                    .special_fields
                    .unknown_fields()
                    .iter()
                    .next()
                    .is_none(),
            "Unsupported Transport V1 relay descriptor"
        );
        let address: SocketAddr = endpoint
            .address
            .parse()
            .context("Invalid Transport V1 relay address")?;
        let ip = address.ip().to_canonical();
        ensure!(
            address.port() != 0
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && ip != Ipv4Addr::BROADCAST,
            "Invalid Transport V1 relay address"
        );
        let tls_name = &endpoint.tls_name;
        let labels = tls_name.strip_suffix('.').unwrap_or(tls_name);
        ensure!(
            tls_name.len() <= 253
                && labels
                    .rsplit('.')
                    .next()
                    .is_some_and(|label| { !label.bytes().all(|b| b.is_ascii_digit()) })
                && labels.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }),
            "Invalid Transport V1 relay TLS name"
        );
        Ok(Some(Self {
            descriptor: endpoint,
            address,
            selects_peer_features: offer.service_features & PEER_SELECTION_SERVICE != 0,
            scopes_host_peer_features: offer.service_features
                & (PEER_SELECTION_SERVICE | SCOPED_HOST_SERVICE)
                == (PEER_SELECTION_SERVICE | SCOPED_HOST_SERVICE),
        }))
    }

    pub(crate) fn require_match(&self, relay: Option<&TransportRelayEndpoint>) -> ResultType<()> {
        ensure!(
            relay == Some(&self.descriptor),
            "Transport V1 relay descriptor changed"
        );
        Ok(())
    }

    pub(crate) fn authority_id(&self) -> &str {
        &self.descriptor.authority_id
    }

    pub(crate) fn address(&self) -> SocketAddr {
        self.address
    }

    pub(super) fn supports_files_recovery(&self, profile: &Profile) -> bool {
        self.scopes_host_peer_features
            && files_recovery_enabled()
            && matches!(&profile.trust, Trust::ProvisionedPem(_))
            && Purpose::Files.recovery_relay_supported(self.address)
    }
}

pub(crate) struct ExpectedAdmission<'a> {
    pub(crate) issuer: &'a str,
    pub(crate) audience: &'a str,
    pub(crate) attempt: Id,
    pub(crate) pairing: Id,
    pub(crate) role: TransportRole,
    pub(crate) target: &'a str,
    pub(crate) purpose: Purpose,
    pub(crate) expires: Option<u64>,
}

pub(crate) struct VerifiedAdmission {
    ticket: TransportAdmission,
    claims: TransportAdmissionClaims,
    issuer_key: sign::PublicKey,
    recovery_handshake: Option<RecoveryHandshake>,
}

impl VerifiedAdmission {
    pub(crate) fn expires(&self) -> u64 {
        self.claims.expires
    }

    pub(super) fn peer_profile(&self) -> PeerProfile {
        if self.claims.negotiated_peer_features.is_some() {
            PeerProfile::Recovery
        } else {
            PeerProfile::Base
        }
    }

    pub(super) fn take_recovery_handshake(&mut self) -> Option<RecoveryHandshake> {
        self.recovery_handshake.take()
    }
}

pub(crate) fn verify_ticket(
    ticket: TransportAdmission,
    issuer_key: &sign::PublicKey,
    expected: &ExpectedAdmission<'_>,
    now_unix: u64,
) -> ResultType<VerifiedAdmission> {
    ensure!(
        !ticket.claims.is_empty() && ticket.claims.len() <= MAX_FRAME_BYTES,
        "Invalid Transport V1 admission claims length"
    );
    let signature = sign::Signature::from_bytes(&ticket.signature)
        .map_err(|_| anyhow!("Invalid Transport V1 admission signature encoding"))?;
    ensure!(
        sign::verify_detached(
            &signature,
            &[ADMISSION_DOMAIN, &ticket.claims].concat(),
            issuer_key
        ),
        "Invalid Transport V1 admission signature"
    );
    unique_fields(
        &ticket.claims,
        &[8, 18, 26, 34, 42, 48, 58, 64, 72, 80, 88, 98, 106, 112],
    )?;
    let claims = TransportAdmissionClaims::parse_from_bytes(&ticket.claims)?;
    if let Some(mask) = claims.negotiated_peer_features {
        ensure!(
            PeerProfile::from_mask(mask)? == PeerProfile::Recovery,
            "Invalid signed Transport V1 peer selection"
        );
    }
    ensure!(
        claims.version == VERSION
            && valid_identity(&claims.issuer)
            && claims.issuer == expected.issuer
            && valid_identity(&claims.relay_audience)
            && claims.relay_audience == expected.audience
            && claims.attempt_id.as_ref() == expected.attempt
            && claims.pairing_id.as_ref() == expected.pairing
            && claims.nonce.len() == 16
            && matches!(
                expected.role,
                TransportRole::TRANSPORT_ROLE_VIEWER | TransportRole::TRANSPORT_ROLE_HOST
            )
            && claims.role.enum_value() == Ok(expected.role)
            && valid_identity(&claims.target)
            && claims.target == expected.target
            && claims.purpose.enum_value() == Ok(expected.purpose.conn_type())
            && claims.allowed_leg_mask == QUIC_FEATURE as u32
            && claims.mixed_alias_sha256.is_none(),
        "Transport V1 admission does not match this exchange"
    );
    ensure!(
        claims
            .expires
            .checked_sub(claims.issued_at)
            .is_some_and(|lifetime| (1..=MAX_LIFETIME_SECS).contains(&lifetime))
            && now_unix
                .checked_add(CLOCK_SKEW_SECS)
                .is_some_and(|latest| claims.issued_at <= latest)
            && claims
                .expires
                .checked_add(CLOCK_SKEW_SECS)
                .is_some_and(|expiry| now_unix < expiry)
            && expected
                .expires
                .map_or(true, |expires| claims.expires == expires),
        "Invalid Transport V1 admission lifetime"
    );
    Ok(VerifiedAdmission {
        ticket,
        recovery_handshake: claims.negotiated_peer_features.map(|_| RecoveryHandshake {
            attempt: expected.attempt,
            pairing: expected.pairing,
            role: expected.role,
            purpose: expected.purpose,
        }),
        claims,
        issuer_key: *issuer_key,
    })
}

pub(super) struct RecoveryHandshake {
    attempt: Id,
    pairing: Id,
    role: TransportRole,
    purpose: Purpose,
}

/// The bilateral selection on this encrypted leg. Activation also needs the original login.
pub(crate) struct VerifiedRecovery {
    role: TransportRole,
    purpose: Purpose,
    peer_features: u64,
    host: String,
    host_key: sign::PublicKey,
    leg: LegControl,
}

#[allow(dead_code)]
impl VerifiedRecovery {
    pub(crate) fn purpose(&self) -> Purpose {
        self.purpose
    }

    pub(crate) fn peer_features(&self) -> u64 {
        self.peer_features
    }

    pub(crate) fn host_identity(&self) -> (&str, &sign::PublicKey) {
        (&self.host, &self.host_key)
    }

    pub(crate) fn into_leg(self) -> LegControl {
        self.leg
    }

    pub(crate) fn matches_leg(&self, stream: &Stream) -> bool {
        stream.is_secured()
            && !self.leg.is_closed()
            && stream.quic_control().map(LegControl::stable_id) == Some(self.leg.stable_id())
    }
}

impl RecoveryHandshake {
    pub(super) async fn exchange(
        self,
        stream: &mut Stream,
        host: &str,
        host_key: sign::PublicKey,
    ) -> ResultType<VerifiedRecovery> {
        let leg = stream
            .quic_control()
            .filter(|leg| stream.is_secured() && !leg.is_closed())
            .context("Transport V1 Ready requires a live encrypted QUIC leg")?
            .clone();
        let ready = TransportSessionReady {
            attempt_id: self.attempt.to_vec().into(),
            pairing_id: self.pairing.to_vec().into(),
            role: self.role.into(),
            negotiated_peer_features: PeerProfile::Recovery.mask(),
            purpose: self.purpose.conn_type().into(),
            ..Default::default()
        };
        stream.set_max_packet_length(SESSION_READY_BYTES + secretbox::MACBYTES);
        stream.send(&ready).await?;
        let bytes = stream
            .next()
            .await
            .context("The peer closed before Transport V1 session Ready")??;
        self.verify_ready(&bytes)?;
        ensure!(!leg.is_closed(), "The Transport V1 relay leg closed");
        Ok(VerifiedRecovery {
            role: self.role,
            purpose: self.purpose,
            peer_features: ready.negotiated_peer_features,
            host: host.to_owned(),
            host_key,
            leg,
        })
    }

    fn verify_ready(&self, bytes: &[u8]) -> ResultType<()> {
        ensure!(
            bytes.len() <= SESSION_READY_BYTES,
            "Oversized Transport V1 session Ready"
        );
        let peer_role = match self.role {
            TransportRole::TRANSPORT_ROLE_VIEWER => TransportRole::TRANSPORT_ROLE_HOST,
            TransportRole::TRANSPORT_ROLE_HOST => TransportRole::TRANSPORT_ROLE_VIEWER,
            _ => return Err(anyhow!("Invalid local Transport V1 Ready role")),
        };
        let mut wire = CodedInputStream::from_bytes(bytes);
        let mut seen = 0;
        let expected_fields = if self.purpose == Purpose::Desktop {
            0b01111
        } else {
            0b11111
        };
        while let Some(tag) = wire.read_raw_tag_or_eof()? {
            let matches = match tag {
                10 => ready_id_matches(&mut wire, &self.attempt)?,
                18 => ready_id_matches(&mut wire, &self.pairing)?,
                24 => wire.read_uint64()? == peer_role.value() as u64,
                32 => wire.read_uint64()? == PeerProfile::Recovery.mask(),
                40 => {
                    self.purpose == Purpose::Files
                        && wire.read_uint64()? == self.purpose.conn_type().value() as u64
                }
                _ => false,
            };
            ensure!(
                matches,
                "Transport V1 session Ready failed its binding checks"
            );
            let bit = 1 << ((tag >> 3) - 1);
            ensure!(seen & bit == 0, "Repeated Transport V1 session Ready field");
            seen |= bit;
        }
        ensure!(
            seen == expected_fields,
            "Incomplete Transport V1 session Ready"
        );
        Ok(())
    }
}

fn ready_id_matches(wire: &mut CodedInputStream<'_>, expected: &Id) -> ResultType<bool> {
    ensure!(
        wire.read_uint64()? == expected.len() as u64,
        "Invalid Transport V1 session Ready ID length"
    );
    Ok(wire.read_raw_bytes(expected.len() as u32)?.as_slice() == expected)
}

pub(crate) enum RecoveryAuthority {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    Viewer(crate::ipc::transport_authority::ViewerAuthority),
    Host(AuthorityLease, RecoveryHostProfile),
}

impl RecoveryAuthority {
    pub(super) async fn viewer(
        target: &str,
        purpose: Purpose,
        relay: SocketAddr,
        profile: &Profile,
        deadline: Instant,
    ) -> ResultType<Self> {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        {
            Ok(Self::Viewer(
                crate::ipc::transport_authority::subscribe(
                    target.to_owned(),
                    purpose,
                    relay,
                    ProfileFingerprint::of(profile),
                    deadline,
                )
                .await?,
            ))
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            let _ = (target, purpose, relay, profile, deadline);
            Err(anyhow!(
                "Recovery requires a native route observer and settings owner"
            ))
        }
    }

    pub(super) fn host(
        target: &str,
        relay: SocketAddr,
        profile: &Profile,
        host_profile: RecoveryHostProfile,
    ) -> ResultType<Self> {
        let scope = host_profile.scope(target, relay, ProfileFingerprint::of(profile))?;
        let lease = AuthorityReservation::local()?.subscribe(scope)?;
        Ok(Self::Host(lease, host_profile))
    }

    fn matches_scope(
        &self,
        role: TransportRole,
        target: &str,
        purpose: Purpose,
        relay: SocketAddr,
        fingerprint: ProfileFingerprint,
    ) -> ResultType<bool> {
        match self {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            Self::Viewer(owner) => Ok(role == TransportRole::TRANSPORT_ROLE_VIEWER
                && *owner.scope()
                    == AuthorityScope::viewer(target.to_owned(), purpose, relay, fingerprint)?),
            Self::Host(lease, host) => Ok(role == TransportRole::TRANSPORT_ROLE_HOST
                && purpose == host.purpose()
                && *lease.scope() == host.scope(target, relay, fingerprint)?),
        }
    }

    pub(crate) fn check(&self) -> AuthorityCheck {
        match self {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            Self::Viewer(owner) => owner.check(),
            Self::Host(lease, _) => lease.check(),
        }
    }

    pub(super) async fn probe_relay(&self, relay: SocketAddr) -> ResultType<()> {
        let check = self.check();
        let (_route, _candidate) = recovery_route(relay, &check).await?;
        ensure!(
            check.current().is_some(),
            "Transport V1 recovery authority expired"
        );
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn desktop_host_profile(&self) -> Option<&DesktopHostProfile> {
        match self {
            Self::Host(_, host) => host.desktop(),
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            Self::Viewer(_) => None,
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn desktop_host_facts(&self) -> Option<super::authority::DesktopHostFacts> {
        match self {
            Self::Host(lease, _) => lease.desktop_host_facts(),
            Self::Viewer(_) => None,
        }
    }

    pub(crate) fn terminal_guard(&self) -> Result<AuthorityTerminalGuard, AuthorityError> {
        match self {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            Self::Viewer(owner) => owner.terminal_guard(),
            Self::Host(lease, _) => Ok(lease.terminal_guard()),
        }
    }

    fn attach_terminal(
        &self,
        action: impl FnOnce(std::num::NonZeroU64) + Send + 'static,
    ) -> Result<(), AuthorityError> {
        match self {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            Self::Viewer(owner) => owner.attach_terminal(action),
            Self::Host(lease, _) => lease.attach_terminal(action),
        }
    }

    pub(crate) async fn confirm_current(&mut self) -> ResultType<()> {
        match self {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            Self::Viewer(owner) => owner.confirm_current().await,
            Self::Host(lease, _) => {
                ensure!(lease.check().current().is_some(), "Host authority expired");
                Ok(())
            }
        }
    }
}

pub(crate) struct RecoverySetup {
    pub(crate) authority: RecoveryAuthority,
    pub(crate) route: Arc<RouteLease>,
    pub(crate) binding: RouteBinding,
    leg_id: usize,
    profile: ProfileFingerprint,
}

impl RecoverySetup {
    pub(super) fn valid_for_handoff(&self) -> bool {
        self.authority
            .check()
            .with_current(|_| self.route.validate_handoff(self.binding))
            .is_some_and(|result| result.is_ok())
    }

    pub(crate) async fn inspect(&self) -> ResultType<InstalledCheck> {
        let check = self.authority.check();
        let revision = tokio::select! {
            biased;
            _ = check.revoked() => return Err(anyhow!("Transport V1 recovery authority expired")),
            revision = self.route.inspect_installed(self.binding) => revision?,
        };
        Ok(InstalledCheck {
            check,
            route: self.route.clone(),
            binding: self.binding,
            revision,
        })
    }

    pub(super) fn join(
        self,
        verified: VerifiedRecovery,
        stream: &Stream,
    ) -> ResultType<RecoveryHandoff> {
        let (target, key) = verified.host_identity();
        match &self.authority {
            RecoveryAuthority::Host(_, host) => ensure!(
                host.device_key == *key,
                "Mismatched Transport V1 recovery identity"
            ),
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            RecoveryAuthority::Viewer(_) => (),
        }
        ensure!(
            verified.peer_features() == PeerProfile::Recovery.mask()
                && self.authority.matches_scope(
                    verified.role,
                    target,
                    verified.purpose(),
                    self.binding.key.relay,
                    self.profile,
                )?
                && verified.matches_leg(stream)
                && verified.leg.stable_id() == self.leg_id
                && stream.local_addr().port() == self.binding.local_port,
            "Mismatched Transport V1 recovery setup"
        );
        Ok(RecoveryHandoff {
            verified,
            setup: self,
        })
    }
}

pub(crate) struct InstalledCheck {
    check: AuthorityCheck,
    route: Arc<RouteLease>,
    binding: RouteBinding,
    revision: u64,
}

impl InstalledCheck {
    /// Install already-prepared local state. The closure holds authority and observer locks
    /// and must not query either owner, start producers, or call application callbacks.
    pub(crate) fn submit<T>(&self, submit: impl FnOnce() -> T) -> ResultType<T> {
        Ok(self
            .check
            .with_current(|_| {
                self.route
                    .with_installed(self.binding, self.revision, submit)
            })
            .context("Transport V1 recovery authority expired")??)
    }
}

pub(crate) struct RecoveryHandoff {
    pub(crate) verified: VerifiedRecovery,
    pub(crate) setup: RecoverySetup,
}

impl RecoveryHandoff {
    pub(crate) fn matches_leg(&self, stream: &Stream) -> bool {
        self.verified.matches_leg(stream) && self.setup.valid_for_handoff()
    }
}

pub(super) async fn redeem_recovery(
    profile: &Profile,
    relay: &OfferedRelay,
    ticket: VerifiedAdmission,
    authority: RecoveryAuthority,
    deadline: Instant,
) -> ResultType<(Stream, RecoverySetup)> {
    let fingerprint = ProfileFingerprint::of(profile);
    let role = ticket
        .claims
        .role
        .enum_value()
        .map_err(|_| anyhow!("Unknown recovery role"))?;
    let purpose = ticket
        .claims
        .purpose
        .enum_value()
        .ok()
        .and_then(Purpose::from_conn_type)
        .context("Unsupported recovery purpose")?;
    ensure!(
        ticket.peer_profile() == PeerProfile::Recovery
            && authority.matches_scope(
                role,
                &ticket.claims.target,
                purpose,
                relay.address(),
                fingerprint,
            )?,
        "Mismatched Transport V1 recovery authority"
    );
    let check = authority.check();
    let redeem = async {
        let (route, candidate) = recovery_route(relay.address(), &check).await?;
        let route = Arc::new(route);
        let binding = candidate.binding;
        let stream = redeem(
            profile,
            relay,
            ticket,
            RelayDial::Guarded(candidate, &authority, &route),
            deadline,
        )
        .await?;
        route.installed(binding)?;
        let leg_id = stream
            .quic_control()
            .context("Missing Transport V1 recovery leg")?
            .stable_id();
        Ok((
            stream,
            RecoverySetup {
                authority,
                route,
                binding,
                leg_id,
                profile: fingerprint,
            },
        ))
    };
    tokio::select! {
        biased;
        _ = check.revoked() => Err(anyhow!("Transport V1 recovery authority expired")),
        result = time::timeout_at(deadline, redeem) => result?,
    }
}

async fn recovery_route(
    relay: SocketAddr,
    check: &AuthorityCheck,
) -> ResultType<(RouteLease, RouteCandidate)> {
    let route = routes::subscribe(relay).await?;
    check
        .with_current(|generation| {
            route.set_policy(generation.get(), RoutePolicyDecision::System)
        })
        .context("Transport V1 recovery authority expired")??;
    let candidate = route.socket_for(relay).await?;
    Ok((route, candidate))
}

pub(super) enum RelayDial<'a> {
    Base(UdpSocket),
    Guarded(RouteCandidate, &'a RecoveryAuthority, &'a Arc<RouteLease>),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RedeemError {
    #[error(transparent)]
    Quic(#[from] QuicError),
    #[error("Transport V1 relay admission timed out")]
    Deadline,
    #[error("Transport V1 relay I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("Invalid Transport V1 relay admission: {0}")]
    Protocol(#[source] Error),
    #[error("The relay refused Transport V1 admission ({0:?})")]
    Refused(TransportStatus),
}

pub(super) async fn redeem(
    profile: &Profile,
    offered_relay: &OfferedRelay,
    verified: VerifiedAdmission,
    socket: RelayDial<'_>,
    deadline: Instant,
) -> Result<Stream, RedeemError> {
    let VerifiedAdmission {
        ticket,
        claims,
        issuer_key,
        recovery_handshake,
    } = verified;
    if recovery_handshake.is_some() {
        return Err(RedeemError::Protocol(anyhow!(
            "Unclaimed Transport V1 recovery handshake"
        )));
    }
    if claims.issuer != profile.authority_id
        || claims.relay_audience != offered_relay.authority_id()
        || issuer_key != profile.issuer_key
    {
        return Err(RedeemError::Protocol(anyhow!(
            "Unexpected Transport V1 relay authority"
        )));
    }
    let attempt: &Id = claims
        .attempt_id
        .as_ref()
        .try_into()
        .map_err(|_| RedeemError::Protocol(anyhow!("Invalid Transport V1 attempt ID")))?;
    let mut request = RendezvousMessage::new();
    request.set_relay_attachment(RelayAttachment {
        version: VERSION,
        attempt_id: claims.attempt_id.clone(),
        payload: Some(relay_attachment::Payload::Redeem(RelayRedeem {
            ticket: MessageField::some(ticket),
            ..Default::default()
        })),
        ..Default::default()
    });
    if request.compute_size() > MAX_FRAME_BYTES as u64 {
        return Err(RedeemError::Protocol(anyhow!(
            "Oversized Transport V1 redemption"
        )));
    }
    let local_addr = match &socket {
        RelayDial::Base(socket) => socket.local_addr()?,
        RelayDial::Guarded(candidate, ..) => candidate.socket.local_addr()?,
    };
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or(RedeemError::Deadline)?;
    time::timeout_at(deadline, async {
        let relay = offered_relay.address();
        let tls_name = &offered_relay.descriptor.tls_name;
        let (control, duplex) = match socket {
            RelayDial::Base(socket) => {
                quic::dial(socket, relay, tls_name, &profile.trust, remaining).await?
            }
            RelayDial::Guarded(candidate, authority, route) => {
                let binding = candidate.binding;
                let dial =
                    quic::PreparedDial::new(candidate.socket, relay, tls_name, &profile.trust)?;
                let close = dial.close_handle();
                let terminal_route = route.clone();
                authority
                    .attach_terminal(move |denied| {
                        close();
                        if let Err(error) =
                            terminal_route.set_policy(denied.get(), RoutePolicyDecision::Denied)
                        {
                            hbb_common::log::trace!("Transport V1 retired route: {error}");
                        }
                    })
                    .map_err(|error| RedeemError::Protocol(error.into()))?;
                let connecting = authority
                    .check()
                    .with_current(|_| {
                        route.submit_candidate(binding, || {
                            if Instant::now() >= deadline
                                || std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map_or(true, |now| now.as_secs() >= claims.expires)
                            {
                                return Err(RedeemError::Deadline);
                            }
                            dial.start().map_err(RedeemError::Quic)
                        })
                    })
                    .context("Transport V1 recovery authority expired")
                    .map_err(RedeemError::Protocol)?
                    .map_err(|error| RedeemError::Protocol(error.into()))??;
                connecting.await?
            }
        };
        let mut stream = Stream::from_quic(duplex, local_addr, control);
        stream.set_max_packet_length(MAX_FRAME_BYTES);
        stream.send(&request).await.map_err(RedeemError::Protocol)?;
        let bytes = stream
            .next()
            .await
            .context("The relay closed before Ready")
            .map_err(RedeemError::Protocol)??;
        check_ready(&bytes, attempt, &claims.pairing_id)?;
        Ok(stream)
    })
    .await
    .map_err(|_| RedeemError::Deadline)?
}

fn check_ready(bytes: &[u8], attempt: &Id, pairing: &[u8]) -> Result<(), RedeemError> {
    let read = || -> ResultType<_> {
        let body = outer_message(bytes, 250)?;
        let (tag, payload) = correlated_payload(&body, attempt, &[34, 42])?;
        if tag == 42 {
            let status = result_status(&payload, false)?;
            ensure!(
                status != TransportStatus::TRANSPORT_STATUS_ACCEPTED,
                "Invalid relay refusal status"
            );
            return Ok(Some(status));
        }
        unique_fields(&payload, &[10, 16])?;
        let ready = RelayReady::parse_from_bytes(&payload)?;
        ensure!(
            ready.pairing_id.as_ref() == pairing && ready.local_leg.enum_value() == Ok(QUIC_LEG),
            "The relay Ready does not match this Transport V1 leg"
        );
        Ok(None)
    };
    match read().map_err(RedeemError::Protocol)? {
        Some(status) => Err(RedeemError::Refused(status)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::base64::{engine::general_purpose::STANDARD, Engine as _};

    #[test]
    fn scoped_host_advertisements_require_both_service_features() {
        for (features, selects, scopes) in [
            (0x03, false, false),
            (0x07, true, false),
            (0x0b, false, false),
            (0x0f, true, true),
        ] {
            let relay = OfferedRelay::from_offer(TransportOffer {
                service_features: features,
                endpoints: vec![TransportRelayEndpoint {
                    authority_id: "relay".into(),
                    address: "127.0.0.1:21117".into(),
                    tls_name: "relay.example".into(),
                    leg_features: QUIC_FEATURE,
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap()
            .unwrap();
            assert_eq!(relay.selects_peer_features, selects);
            assert_eq!(relay.scopes_host_peer_features, scopes);
        }
    }

    #[test]
    fn server_ticket_vector_binds_the_exact_claims_and_this_exchange() {
        hbb_common::sodiumoxide::init().unwrap();
        let (key, secret) = sign::keypair_from_seed(&sign::Seed([7; sign::SEEDBYTES]));
        let ticket = TransportAdmission {
            claims: STANDARD
                .decode("CAESBmlzc3VlchoFcmVsYXkiEAEBAQEBAQEBAQEBAQEBAQEqEAICAgICAgICAgICAgICAgIwAToDMTAwQAFIAVDoB1iGCGIQAwMDAwMDAwMDAwMDAwMDAw==")
                .unwrap()
                .into(),
            signature: STANDARD
                .decode("PkMPKYcrkEgYtTkjJGonW0reZ1l1ZW4YuyhbKCjlP5VKcxwnQDQyhV0RWEvXSq7GPgqz3AE37uhDIfwGzk2bBg==")
                .unwrap()
                .into(),
            ..Default::default()
        };
        let expected = ExpectedAdmission {
            issuer: "issuer",
            audience: "relay",
            attempt: [2; 16],
            pairing: [1; 16],
            role: TransportRole::TRANSPORT_ROLE_VIEWER,
            target: "100",
            purpose: Purpose::Files,
            expires: Some(1030),
        };
        for (now, valid) in [(994, false), (995, true), (1034, true), (1035, false)] {
            let verified = verify_ticket(ticket.clone(), &key, &expected, now);
            assert_eq!(verified.is_ok(), valid);
            if let Ok(verified) = verified {
                assert_eq!(verified.expires(), 1030);
                assert_eq!(verified.peer_profile(), PeerProfile::Base);
                assert_eq!(verified.ticket, ticket);
            }
        }
        for wrong in [
            ExpectedAdmission {
                audience: "other",
                ..expected
            },
            ExpectedAdmission {
                attempt: [4; 16],
                ..expected
            },
            ExpectedAdmission {
                pairing: [4; 16],
                ..expected
            },
            ExpectedAdmission {
                role: TransportRole::TRANSPORT_ROLE_HOST,
                ..expected
            },
            ExpectedAdmission {
                purpose: Purpose::Desktop,
                ..expected
            },
            ExpectedAdmission {
                expires: Some(1029),
                ..expected
            },
        ] {
            assert!(verify_ticket(ticket.clone(), &key, &wrong, 1000).is_err());
        }
        for (tail, valid) in [
            (&[112, 0x11][..], true),
            (&[112, 0], false),
            (&[112, 1], false),
            (&[112, 0x19], false),
            (&[112, 0x21], false),
            (&[112, 0x11, 112, 0x11], false),
            (&[114, 1, 0x11], false),
        ] {
            let claims = [ticket.claims.as_ref(), tail].concat();
            let signature = sign::sign_detached(&[ADMISSION_DOMAIN, &claims].concat(), &secret);
            let modified = TransportAdmission {
                claims: claims.into(),
                signature: signature.to_bytes().to_vec().into(),
                ..Default::default()
            };
            let verified = verify_ticket(modified, &key, &expected, 1000);
            assert_eq!(verified.is_ok(), valid, "signed suffix {tail:?}");
            if let Ok(mut verified) = verified {
                assert_eq!(verified.peer_profile(), PeerProfile::Recovery);
                assert!(verified.take_recovery_handshake().is_some());
                assert!(verified.take_recovery_handshake().is_none());
            }
        }
        let mut claims = TransportAdmissionClaims::parse_from_bytes(&ticket.claims).unwrap();
        claims.expires += 1;
        let claims = claims.write_to_bytes().unwrap();
        let signature = sign::sign_detached(&[ADMISSION_DOMAIN, &claims].concat(), &secret);
        let mut modified = TransportAdmission {
            claims: claims.into(),
            signature: signature.to_bytes().to_vec().into(),
            ..Default::default()
        };
        assert!(verify_ticket(
            modified.clone(),
            &key,
            &ExpectedAdmission {
                expires: None,
                ..expected
            },
            1000
        )
        .is_err());
        modified.signature = ticket.signature;
        assert!(verify_ticket(modified, &key, &expected, 1000).is_err());
    }

    fn ready_pair(purpose: Purpose) -> (RecoveryHandshake, TransportSessionReady) {
        (
            RecoveryHandshake {
                attempt: [2; 16],
                pairing: [1; 16],
                role: TransportRole::TRANSPORT_ROLE_VIEWER,
                purpose,
            },
            TransportSessionReady {
                attempt_id: vec![2; 16].into(),
                pairing_id: vec![1; 16].into(),
                role: TransportRole::TRANSPORT_ROLE_HOST.into(),
                negotiated_peer_features: PeerProfile::Recovery.mask(),
                purpose: purpose.conn_type().into(),
                ..Default::default()
            },
        )
    }

    #[test]
    fn session_ready_binds_the_opposite_role_exact_ids_mask_and_signed_purpose() {
        for purpose in [Purpose::Desktop, Purpose::Files] {
            let (binding, ready) = ready_pair(purpose);
            let bytes = ready.write_to_bytes().unwrap();
            assert!(binding.verify_ready(&bytes).is_ok());
            let mutations: [fn(&mut TransportSessionReady); 5] = [
                |ready| ready.attempt_id = vec![4; 16].into(),
                |ready| ready.pairing_id = vec![1; 15].into(),
                |ready| ready.role = TransportRole::TRANSPORT_ROLE_VIEWER.into(),
                |ready| ready.negotiated_peer_features = QUIC_FEATURE,
                |ready| {
                    ready.purpose =
                        if ready.purpose.enum_value() == Ok(Purpose::Desktop.conn_type()) {
                            Purpose::Files.conn_type().into()
                        } else {
                            Purpose::Desktop.conn_type().into()
                        };
                },
            ];
            for mutate in mutations {
                let mut invalid = ready.clone();
                mutate(&mut invalid);
                assert!(binding
                    .verify_ready(&invalid.write_to_bytes().unwrap())
                    .is_err());
            }
            for tail in [&[24, 2][..], &[34, 1, 0x11], &[40, 0]] {
                assert!(binding
                    .verify_ready(&[bytes.as_slice(), tail].concat())
                    .is_err());
            }
            assert!(binding.verify_ready(&[0; SESSION_READY_BYTES + 1]).is_err());
            for id_tag in [10, 18] {
                let oversized_id = [id_tag, 0xff, 0xff, 0xff, 0xff, 0x0f];
                assert_eq!(
                    binding.verify_ready(&oversized_id).unwrap_err().to_string(),
                    "Invalid Transport V1 session Ready ID length"
                );
            }
        }
    }

    #[tokio::test]
    async fn encrypted_ready_is_required_before_the_normal_peer_stream_continues() {
        use base::message_proto::{Message as PeerMessage, TestDelay};
        use std::time::Duration;

        let mut pair = super::super::session::tests::secured_pair().await;
        let (binding, ready) = ready_pair(Purpose::Desktop);
        let host_key = sign::gen_keypair().0;
        let mut ordinary = PeerMessage::new();
        ordinary.set_test_delay(TestDelay {
            time: 1,
            ..Default::default()
        });
        let (result, ()) = time::timeout(Duration::from_secs(5), async {
            hbb_common::tokio::join!(binding.exchange(&mut pair.client, "100", host_key), async {
                let bytes = pair.peer.next().await.unwrap().unwrap();
                let viewer = TransportSessionReady::parse_from_bytes(&bytes).unwrap();
                assert_eq!(
                    viewer.role.enum_value(),
                    Ok(TransportRole::TRANSPORT_ROLE_VIEWER)
                );
                pair.peer.send(&ready).await.unwrap();
                pair.peer.send(&ordinary).await.unwrap();
            },)
        })
        .await
        .unwrap();
        let verified = result.unwrap();
        assert_eq!(verified.purpose(), Purpose::Desktop);
        assert!(verified.matches_leg(&pair.client));
        let bytes = pair.client.next().await.unwrap().unwrap();
        assert_eq!(PeerMessage::parse_from_bytes(&bytes).unwrap(), ordinary);

        let mut pair = super::super::session::tests::secured_pair().await;
        assert!(!verified.matches_leg(&pair.client));
        let (binding, _) = ready_pair(Purpose::Files);
        let result = time::timeout(
            Duration::from_millis(100),
            binding.exchange(&mut pair.client, "100", host_key),
        )
        .await;
        assert!(result.is_err());
    }

    #[test]
    fn conflicting_control_replies_cannot_become_an_unsupported_result() {
        let attempt = [2; 16];
        let body = [vec![8, 1, 18, 16], attempt.to_vec()].concat();
        let message = |reply: &[u8]| {
            [
                vec![242, 1, (body.len() + reply.len()) as u8],
                body.clone(),
                reply.to_vec(),
            ]
            .concat()
        };
        let unsupported = [66, 2, 8, 2];
        assert!(matches!(
            decode_control(&message(&unsupported), ControlPhase::Discover(&attempt)),
            Ok(ControlReply::Result(
                TransportStatus::TRANSPORT_STATUS_UNSUPPORTED
            ))
        ));
        let refusal = [66, 2, 8, 4];
        for ambiguous in [
            [refusal, unsupported].concat(),
            vec![66, 4, 8, 4, 8, 2],
            vec![34, 0, 66, 2, 8, 2],
        ] {
            assert!(
                decode_control(&message(&ambiguous), ControlPhase::Discover(&attempt)).is_err()
            );
        }
        assert!(decode_control(&message(&unsupported), ControlPhase::Prepare(&[3; 16])).is_err());
    }

    #[test]
    fn grant_rejects_ambiguous_host_peer_features() {
        let attempt = [2; 16];
        let decode = |caps: &[u8]| {
            let reply = [
                vec![50, (caps.len() + 2) as u8, 26, caps.len() as u8],
                caps.to_vec(),
            ];
            let body = [vec![8, 1, 18, 16], attempt.to_vec(), reply.concat()].concat();
            let grant = [vec![242, 1, body.len() as u8], body].concat();
            decode_control(&grant, ControlPhase::Prepare(&attempt))
        };
        for mask in [1, 0x11] {
            assert!(matches!(
                decode(&[8, mask, 18, 2, 0, 1]),
                Ok(ControlReply::Grant(_))
            ));
        }
        for invalid in [
            &[8, 1, 8, 0x11][..],
            &[8, 0x11, 8, 1],
            &[8, 0x19, 8, 1],
            &[10, 1, 1],
            &[8, 1, 10, 1, 1],
        ] {
            assert!(decode(invalid).is_err(), "accepted {invalid:?}");
        }
    }

    #[test]
    fn host_control_rejects_unsupported_and_repeated_fields_before_parsing() {
        let field = |number, bytes: &[u8]| {
            let mut result = Vec::new();
            let mut wire = hbb_common::protobuf::CodedOutputStream::vec(&mut result);
            wire.write_bytes(number, bytes).unwrap();
            wire.flush().unwrap();
            drop(wire);
            result
        };
        let challenge = field(1002, &field(1, b"claims"));
        assert!(matches!(
            decode_control(&field(16, &challenge), ControlPhase::RegistrationChallenge),
            Ok(ControlReply::RegistrationChallenge(_))
        ));
        for unsupported in [[8, 0], [16, 0]] {
            let response = [challenge.as_slice(), &unsupported].concat();
            assert!(
                decode_control(&field(16, &response), ControlPhase::RegistrationChallenge).is_err()
            );
        }

        let relay = field(1, b"relay");
        let ticket = field(1, b"claims");
        let invitation = |relay: &[u8], ticket: &[u8]| {
            field(1002, &[field(3, relay), field(4, ticket)].concat())
        };
        let valid = invitation(&relay, &ticket);
        assert!(matches!(
            decode_control(&field(18, &valid), ControlPhase::Invitation),
            Ok(ControlReply::Invitation(_))
        ));
        for invalid in [
            [valid.as_slice(), &[18, 0]].concat(),
            invitation(&[relay.as_slice(), &relay].concat(), &ticket),
            invitation(&relay, &[ticket.as_slice(), &ticket].concat()),
        ] {
            assert!(decode_control(&field(18, &invalid), ControlPhase::Invitation).is_err());
        }
    }
}
