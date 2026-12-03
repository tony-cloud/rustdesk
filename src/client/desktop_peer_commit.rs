use super::{LoginConfigHandler, PeerInfo, PUBLIC_SERVER};
use crate::transport_v1::authority::AuthorityCheck;
use base::message_proto::KeyboardMode;
use hbb_common::{
    config::{PeerConfig, PeerInfoSerde, PreparedPeerReplace, NEW_STORED_PEER_CONFIG},
    get_version_number, tokio, ResultType,
};
use std::{
    str::FromStr,
    sync::{Arc, RwLock},
    time::Duration,
};

pub(crate) fn finish_replace(
    authority: &AuthorityCheck,
    mut prepared: PreparedPeerReplace,
) -> ResultType<bool> {
    if authority
        .with_current(|_| prepared.submit_replace())
        .is_none()
    {
        return Ok(false);
    }
    prepared.finish()?;
    Ok(true)
}

pub(crate) struct RecentUpdate {
    pub(crate) ab_event: Option<String>,
}

pub(crate) async fn save_recent(
    lc: Arc<RwLock<LoginConfigHandler>>,
    pi: PeerInfo,
    authority: AuthorityCheck,
) -> ResultType<Option<RecentUpdate>> {
    Ok(tokio::task::spawn_blocking(move || commit_recent(&lc, pi, &authority)).await?)
}

fn commit_recent(
    lc: &RwLock<LoginConfigHandler>,
    pi: PeerInfo,
    authority: &AuthorityCheck,
) -> Option<RecentUpdate> {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    let display_plan = display_plan();
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    let display_plan = display_plan
        .as_ref()
        .map(|(preserve, seeds)| (preserve.as_slice(), seeds.as_slice()));
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let display_plan = None;
    let allow_ab_sync = cfg!(feature = "flutter");
    #[cfg(all(
        feature = "flutter",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    let allow_ab_sync =
        allow_ab_sync && !crate::managed_policy::local_ui::automatic_ab_sync_denied();

    let mut lc = lc.write().unwrap();
    authority.current()?;
    let mut edited = false;
    let mut ab_event = None;
    let replacement = PeerConfig::prepare_recent_update(&lc.id, display_plan, |config| {
        edited = true;
        edit_recent(&lc, &pi, config);
        ab_event = address_book_event(&lc, config, allow_ab_sync);
    });
    let saved = match replacement {
        Ok((prepared, config)) => match finish_replace(authority, prepared) {
            Ok(true) => Ok(config),
            Ok(false) => return None,
            Err(error) => Err(error),
        },
        Err(error) => {
            if !edited && allow_ab_sync {
                let mut config = PeerConfig::default();
                edit_recent(&lc, &pi, &mut config);
                ab_event = address_book_event(&lc, &config, allow_ab_sync);
            }
            Err(error)
        }
    };
    let version = (!pi.version.is_empty()).then(|| get_version_number(&pi.version));
    let mut features = pi.features.clone().into_option();
    let mut encoding = pi.encoding.clone().unwrap_or_default();
    let mut peer_info = Some(pi);
    let mut apply_metadata = |lc: &mut LoginConfigHandler| {
        if let Some(version) = version {
            lc.version = version;
        }
        std::mem::swap(&mut lc.features, &mut features);
        std::mem::swap(&mut lc.supported_encoding, &mut encoding);
        std::mem::swap(&mut lc.peer_info, &mut peer_info);
    };
    match saved {
        Ok(mut config) => {
            let id = lc.id.clone();
            let mut recent = NEW_STORED_PEER_CONFIG.lock().unwrap();
            authority.with_current(|_| {
                recent.insert(id);
                std::mem::swap(&mut lc.config, &mut config);
                apply_metadata(&mut lc);
            })?;
        }
        Err(error) => {
            authority.with_current(|_| apply_metadata(&mut lc))?;
            hbb_common::throttled_log!(
                Duration::from_secs(30),
                error,
                "Failed to save selected desktop peer config '{}': {error}",
                lc.id
            );
        }
    }
    Some(RecentUpdate { ab_event })
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn display_plan() -> Option<(Vec<super::PeerDisplayOption>, Vec<super::PeerDisplayOption>)> {
    use super::PeerDisplayOption::{self, *};

    let rules = super::DisplayRules::current();
    let preserve_peer = rules.preserves_peer_preferences();
    if !preserve_peer
        && ![ViewStyle, ImageQuality, ShowRemoteCursor]
            .into_iter()
            .any(|option| rules.applies_to(option))
    {
        return None;
    }
    let preserve = PeerDisplayOption::ALL
        .into_iter()
        .filter(|&option| {
            (preserve_peer && !matches!(option, ViewStyle | ImageQuality | ShowRemoteCursor))
                || rules.applies_to(option)
                || (option == ImageQuality
                    && [CustomImageQuality, CustomFps]
                        .into_iter()
                        .any(|numeric| rules.applies_to(numeric)))
        })
        .collect();
    Some((preserve, rules.explicit_seed_options()))
}

fn edit_recent(lc: &LoginConfigHandler, pi: &PeerInfo, config: &mut PeerConfig) {
    config.info = PeerInfoSerde {
        username: pi.username.clone(),
        hostname: pi.hostname.clone(),
        platform: pi.platform.clone(),
    };
    if !lc.skips_saved_password() {
        if lc.remember {
            if !lc.password.is_empty()
                && lc.password != config.password
                && !lc.password_source.is_shared_ab(&lc.password, &lc.hash)
            {
                config.password.clone_from(&lc.password);
            }
        } else if lc.password_source.is_personal_ab(&lc.password) {
            config.password.clone_from(&lc.password);
        } else {
            config.password.clear();
        }
    }
    if let Some((_, server, key)) = &lc.other_server {
        if server != PUBLIC_SERVER {
            config
                .options
                .insert("other-server-key".to_owned(), key.clone());
        }
    }
    if lc.peer_relay {
        config
            .options
            .insert("force-always-relay".to_owned(), "Y".to_owned());
    }
    let version = get_version_number(&pi.version);
    if config.keyboard_mode.is_empty() {
        let mode = if crate::is_keyboard_mode_supported(&KeyboardMode::Map, version, &pi.platform) {
            KeyboardMode::Map
        } else {
            KeyboardMode::Legacy
        };
        config.keyboard_mode = mode.to_string();
    } else {
        let supported = crate::get_supported_keyboard_modes(version, &pi.platform);
        let current = KeyboardMode::from_str(&config.keyboard_mode).unwrap_or_default();
        if !supported.contains(&current) {
            config.keyboard_mode = KeyboardMode::Legacy.to_string();
        }
    }
}

fn address_book_event(
    lc: &LoginConfigHandler,
    config: &PeerConfig,
    allow_ab_sync: bool,
) -> Option<String> {
    if !allow_ab_sync
        || lc.skips_saved_password()
        || config.password.is_empty()
        || lc.password_source.is_shared_ab(&lc.password, &lc.hash)
        || lc.password_source.is_personal_ab(&lc.password)
    {
        return None;
    }
    let hash = super::base64::encode(&config.password, super::base64::Variant::Original);
    Some(
        serde_json::json!({
            "name": "sync_peer_hash_password_to_personal_ab",
            "id": lc.id,
            "hash": hash,
        })
        .to_string(),
    )
}
