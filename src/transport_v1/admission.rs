use super::{
    config::Profile, policy::Purpose, valid_identity, MAX_FRAME_BYTES, QUIC_FEATURE, VERSION,
};
use hbb_common::{
    anyhow::{anyhow, ensure, Context, Error},
    protobuf::{rt::WireType, CodedInputStream, Enum, Message, MessageField},
    rendezvous_proto::{
        relay_attachment, RegisterPkResponse, RelayAttachment, RelayReady, RelayRedeem,
        RendezvousMessage, RequestRelay, TransportAdmission, TransportAdmissionClaims,
        TransportGrant, TransportLegKind, TransportOffer, TransportRelayEndpoint, TransportRole,
        TransportStatus,
    },
    sodiumoxide::crypto::sign,
    thiserror,
    tokio::time::{self, Instant},
    transport_v1::{
        control::{ControlClient, ControlError},
        quic::{self, QuicError},
    },
    ResultType, Stream,
};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
};

const ADMISSION_DOMAIN: &[u8] = b"RustDesk relay admission v1\0";
const CLOCK_SKEW_SECS: u64 = 5;
const MAX_LIFETIME_SECS: u64 = 30;
const QUIC_LEG: TransportLegKind = TransportLegKind::TRANSPORT_LEG_KIND_QUIC;
const SERVICE_FEATURES: u64 = 0b11;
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
            Ok(ControlReply::Grant(TransportGrant::parse_from_bytes(
                &reply,
            )?))
        }
        66 => Ok(ControlReply::Result(result_status(&reply, true)?)),
        _ => Err(anyhow!("Unexpected Transport V1 control reply")),
    }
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
}

impl VerifiedAdmission {
    pub(crate) fn expires(&self) -> u64 {
        self.claims.expires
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
        &[8, 18, 26, 34, 42, 48, 58, 64, 72, 80, 88, 98, 106],
    )?;
    let claims = TransportAdmissionClaims::parse_from_bytes(&ticket.claims)?;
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
        claims,
        issuer_key: *issuer_key,
    })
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

pub(crate) async fn redeem(
    profile: &Profile,
    offered_relay: &OfferedRelay,
    verified: VerifiedAdmission,
    socket: UdpSocket,
    deadline: Instant,
) -> Result<Stream, RedeemError> {
    let VerifiedAdmission {
        ticket,
        claims,
        issuer_key,
    } = verified;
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
    let local_addr = socket.local_addr()?;
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or(RedeemError::Deadline)?;
    time::timeout_at(deadline, async {
        let (control, duplex) = quic::dial(
            socket,
            offered_relay.address(),
            &offered_relay.descriptor.tls_name,
            &profile.trust,
            remaining,
        )
        .await?;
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
