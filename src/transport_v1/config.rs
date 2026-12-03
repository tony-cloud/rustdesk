use super::valid_identity;
use base::config::{keys, transport::Preference};
use hbb_common::{
    anyhow::{anyhow, ensure},
    base64::{engine::general_purpose::STANDARD, Engine as _},
    config::{option2bool, Config},
    sodiumoxide::crypto::sign,
    transport_v1::control::{ControlClient, Trust},
    ResultType,
};
use serde_derive::{Deserialize, Serialize};
use std::collections::HashMap;
use url::Url;

const MAX_SETTINGS_BYTES: usize = 256 * 1024;
pub(crate) const MAX_IPC_REPLY_BYTES: usize = MAX_SETTINGS_BYTES * 6 + 1024;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ServiceSnapshot {
    control_url: Option<String>,
    authority_id: Option<String>,
    deployment_key: Option<String>,
    ca_pem: Option<String>,
    legacy_fallback: Option<String>,
    incoming_preference: Option<String>,
    pub(crate) socks_required: bool,
    pub(crate) websocket_required: bool,
    pub(crate) host_ip_restricted: bool,
}

impl ServiceSnapshot {
    /// Call in the process that owns the effective settings.
    pub(crate) fn read_local() -> ResultType<Self> {
        Self::read(true)
    }

    pub(crate) fn read_host() -> ResultType<Self> {
        Self::read(false)
    }

    pub(crate) fn configured(&self) -> bool {
        self.control_url.is_some() || self.authority_id.is_some()
    }

    fn read(include_viewer_fallback: bool) -> ResultType<Self> {
        let (settings, socks_required) = Config::get_options_with_proxy(&[
            keys::OPTION_TRANSPORT_V1_CONTROL_URL,
            keys::OPTION_TRANSPORT_V1_AUTHORITY_ID,
            keys::OPTION_KEY,
            keys::OPTION_TRANSPORT_V1_CA_PEM,
            keys::OPTION_TRANSPORT_V1_ALLOW_LEGACY_FALLBACK,
            keys::OPTION_INCOMING_TRANSPORT_PREFERENCE,
            keys::OPTION_ALLOW_WEBSOCKET,
            keys::OPTION_WHITELIST,
        ]);
        Self::from_effective_options(settings, socks_required, include_viewer_fallback)
    }

    fn from_effective_options(
        mut settings: HashMap<String, String>,
        socks_required: bool,
        include_viewer_fallback: bool,
    ) -> ResultType<Self> {
        let websocket_required = settings
            .get(keys::OPTION_ALLOW_WEBSOCKET)
            .is_some_and(|value| option2bool(keys::OPTION_ALLOW_WEBSOCKET, value));
        let host_ip_restricted = settings
            .get(keys::OPTION_WHITELIST)
            .is_some_and(|value| value.split(',').any(|entry| !entry.trim().is_empty()));
        let snapshot = Self {
            control_url: settings.remove(keys::OPTION_TRANSPORT_V1_CONTROL_URL),
            authority_id: settings.remove(keys::OPTION_TRANSPORT_V1_AUTHORITY_ID),
            socks_required,
            websocket_required,
            host_ip_restricted,
            ..Default::default()
        };
        if !snapshot.configured() {
            return Ok(snapshot);
        }
        let snapshot = Self {
            deployment_key: settings.remove(keys::OPTION_KEY),
            ca_pem: settings.remove(keys::OPTION_TRANSPORT_V1_CA_PEM),
            legacy_fallback: if include_viewer_fallback {
                settings.remove(keys::OPTION_TRANSPORT_V1_ALLOW_LEGACY_FALLBACK)
            } else {
                None
            },
            incoming_preference: settings.remove(keys::OPTION_INCOMING_TRANSPORT_PREFERENCE),
            ..snapshot
        };
        snapshot.validate_size()?;
        Ok(snapshot)
    }

    pub(crate) fn profile(&self) -> ResultType<Option<Profile>> {
        let (Some(control_url), Some(authority_id)) = (&self.control_url, &self.authority_id)
        else {
            if !self.configured() {
                return Ok(None);
            }
            return Err(anyhow!(
                "Transport V1 requires both a control URL and an authority ID"
            ));
        };
        self.validate_size()?;
        ensure!(
            valid_identity(authority_id),
            "Invalid Transport V1 authority ID"
        );
        ensure!(
            control_url
                .strip_prefix("wss://")
                .and_then(|rest| rest.split_once('/'))
                .is_some_and(|(authority, path)| {
                    path == "ws/transport-v1"
                        && !authority.contains(['@', '\\'])
                        && !authority
                            .chars()
                            .any(|ch| ch.is_control() || ch.is_whitespace())
                }),
            "Invalid Transport V1 control URL"
        );
        let control_url =
            Url::parse(control_url).map_err(|_| anyhow!("Invalid Transport V1 control URL"))?;
        ControlClient::validate_url(&control_url)?;

        let licence_key = self
            .deployment_key
            .as_deref()
            .ok_or_else(|| anyhow!("Transport V1 requires a configured deployment public key"))?;
        let key = STANDARD
            .decode(licence_key)
            .map_err(|_| anyhow!("Invalid Transport V1 deployment public key"))?;
        let issuer_key = sign::PublicKey::from_slice(&key)
            .filter(|public_key| {
                STANDARD.encode(&key) == licence_key && sign::to_curve25519_pk(public_key).is_ok()
            })
            .ok_or_else(|| anyhow!("Invalid Transport V1 deployment public key"))?;
        let trust = self.ca_pem.as_ref().map_or(Trust::Platform, |pem| {
            Trust::ProvisionedPem(pem.as_bytes().to_vec())
        });
        trust.validate()?;
        let allow_legacy_fallback = match self.legacy_fallback.as_deref() {
            None | Some("N") => false,
            Some("Y") => true,
            Some(_) => return Err(anyhow!("Invalid Transport V1 legacy fallback setting")),
        };
        let incoming_preference =
            Preference::parse(self.incoming_preference.as_deref().unwrap_or(""))?;
        Ok(Some(Profile {
            control_url,
            authority_id: authority_id.clone(),
            licence_key: licence_key.to_owned(),
            issuer_key,
            trust,
            allow_legacy_fallback,
            incoming_preference,
        }))
    }

    fn validate_size(&self) -> ResultType<()> {
        let bytes = [
            &self.control_url,
            &self.authority_id,
            &self.deployment_key,
            &self.ca_pem,
            &self.legacy_fallback,
            &self.incoming_preference,
        ]
        .into_iter()
        .filter_map(Option::as_deref)
        .map(str::len)
        .sum::<usize>();
        ensure!(
            bytes <= MAX_SETTINGS_BYTES,
            "Transport V1 settings exceed the size limit"
        );
        Ok(())
    }
}

pub(crate) struct Profile {
    pub(crate) control_url: Url,
    pub(crate) authority_id: String,
    pub(crate) licence_key: String,
    pub(crate) issuer_key: sign::PublicKey,
    pub(crate) trust: Trust,
    pub(crate) allow_legacy_fallback: bool,
    pub(crate) incoming_preference: Option<Preference>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_requires_explicit_settings_and_permits_fallback_only_with_y() {
        hbb_common::sodiumoxide::init().unwrap();
        assert!(ServiceSnapshot::default().profile().unwrap().is_none());
        let mut settings = ServiceSnapshot {
            control_url: Some("wss://control.example/ws/transport-v1".into()),
            ..Default::default()
        };
        assert!(settings.profile().is_err());
        settings.authority_id = Some("issuer".into());
        assert!(settings.profile().is_err());
        let (key, _) = sign::keypair_from_seed(&sign::Seed([7; sign::SEEDBYTES]));
        let valid_key = STANDARD.encode(key.0);
        settings.deployment_key = Some(valid_key.clone());

        for (value, expected) in [(None, false), (Some("N"), false), (Some("Y"), true)] {
            settings.legacy_fallback = value.map(str::to_owned);
            let profile = settings.profile().unwrap().unwrap();
            assert_eq!(profile.allow_legacy_fallback, expected);
            assert_eq!(
                &profile.licence_key,
                settings.deployment_key.as_ref().unwrap()
            );
        }
        settings.legacy_fallback = Some("true".into());
        assert!(settings.profile().is_err());
        settings.legacy_fallback = None;

        let effective = HashMap::from([
            (
                keys::OPTION_TRANSPORT_V1_CONTROL_URL.into(),
                settings.control_url.clone().unwrap(),
            ),
            (
                keys::OPTION_TRANSPORT_V1_AUTHORITY_ID.into(),
                settings.authority_id.clone().unwrap(),
            ),
            (keys::OPTION_KEY.into(), valid_key.clone()),
        ]);
        let host =
            ServiceSnapshot::from_effective_options(effective.clone(), false, false).unwrap();
        assert!(host.configured());
        for value in ["Y".into(), "invalid".into(), "Y".repeat(MAX_SETTINGS_BYTES)] {
            let mut effective = effective.clone();
            effective.insert(
                keys::OPTION_TRANSPORT_V1_ALLOW_LEGACY_FALLBACK.into(),
                value,
            );
            let current = ServiceSnapshot::from_effective_options(effective, false, false).unwrap();
            assert_eq!(current, host);
            assert!(!current.profile().unwrap().unwrap().allow_legacy_fallback);
        }

        let invalid_point = STANDARD.encode([0; sign::PUBLICKEYBYTES]);
        for invalid in ["", "AAAA", valid_key.trim_end_matches('='), &invalid_point] {
            settings.deployment_key = Some(invalid.into());
            assert!(settings.profile().is_err());
        }
        settings.deployment_key = Some(valid_key);
        for invalid in [
            "wss://control.example/other/../ws/transport-v1",
            "wss://@control.example/ws/transport-v1",
            "https://control.example/ws/transport-v1",
        ] {
            let url = settings.control_url.replace(invalid.into());
            assert!(settings.profile().is_err());
            settings.control_url = url;
        }
        settings.ca_pem = Some("not a certificate".into());
        assert!(settings.profile().is_err());
    }
}
