use base::{
    config::keys,
    managed_policy::{EffectiveSource, Snapshot},
};
use hbb_common::{
    config::{PeerConfig, PeerDisplayOption, UserDefaultConfig, OVERWRITE_DISPLAY_SETTINGS},
    ResultType,
};

use PeerDisplayOption::*;

pub(super) const MONITOR_TOOLBAR: &str = "show-monitors-toolbar";

fn monitor_toolbar_managed(snapshot: &Snapshot) -> bool {
    snapshot.enforced.contains_key(MONITOR_TOOLBAR)
        || snapshot.defaults.contains_key(MONITOR_TOOLBAR)
}

fn monitor_toolbar_fixed() -> Option<String> {
    OVERWRITE_DISPLAY_SETTINGS
        .read()
        .unwrap()
        .get(keys::OPTION_SHOW_MONITORS_TOOLBAR)
        .cloned()
}

fn monitor_toolbar_winner(
    snapshot: &Snapshot,
    fixed: impl FnOnce() -> Option<String>,
) -> Option<(EffectiveSource, bool)> {
    if !monitor_toolbar_managed(snapshot) {
        return None;
    }
    fixed()
        .map(|value| (EffectiveSource::Fixed, value == "Y"))
        .or_else(|| {
            let value = snapshot.enforced.get(MONITOR_TOOLBAR)?.value.as_bool()?;
            Some((EffectiveSource::Enforced, value))
        })
}

fn resolve_monitor_toolbar(
    snapshot: &Snapshot,
    fixed: impl FnOnce() -> Option<String>,
    explicit: impl FnOnce() -> Option<String>,
) -> Option<(EffectiveSource, bool)> {
    monitor_toolbar_winner(snapshot, fixed).or_else(|| {
        let default = snapshot.defaults.get(MONITOR_TOOLBAR)?.value.as_bool()?;
        Some(match explicit() {
            Some(value) => (EffectiveSource::Local, value == "Y"),
            None => (EffectiveSource::Default, default),
        })
    })
}

pub(super) fn monitor_toolbar(snapshot: &Snapshot) -> Option<(EffectiveSource, bool)> {
    resolve_monitor_toolbar(snapshot, monitor_toolbar_fixed, || {
        log_read(UserDefaultConfig::explicit_user_default_option(
            keys::OPTION_SHOW_MONITORS_TOOLBAR,
        ))
    })
}

pub(crate) fn policy_key(option: PeerDisplayOption) -> &'static str {
    match option {
        ViewStyle => "view-style",
        ImageQuality => "image-quality",
        ShowRemoteCursor => "show-remote-cursor",
        CollapseToolbar => "collapse-toolbar",
        FollowRemoteCursor => "follow-remote-cursor",
        FollowRemoteWindow => "follow-remote-window",
        ZoomCursor => "zoom-cursor",
        ShowQualityMonitor => "show-quality-monitor",
        ReverseMouseWheel => "reverse-mouse-wheel",
        SwapLeftRightMouse => "swap-left-right-mouse",
        DisplaysAsIndividualWindows => "displays-as-individual-windows",
        UseAllMyDisplaysForTheRemoteSession => "use-all-my-displays-for-the-remote-session",
        ScrollStyle => "scroll-style",
        EdgeScrollEdgeThickness => "edge-scroll-edge-thickness",
        TrackpadSpeed => "trackpad-speed",
        CustomImageQuality => "custom-image-quality",
        CustomFps => "custom-fps",
        CodecPreference => "codec-preference",
        I444 => "i444",
        ViewOnly => "view-only",
        DisableAudio => "disable-audio",
        DisableClipboard => "disable-clipboard",
        EnableFileCopyPaste => keys::OPTION_ENABLE_FILE_COPY_PASTE,
        SyncInitClipboard => keys::OPTION_SYNC_INIT_CLIPBOARD,
        LockAfterSessionEnd => "lock-after-session-end",
        PrivacyMode => "privacy-mode",
        TerminalPersistent => keys::OPTION_TERMINAL_PERSISTENT,
    }
}

fn integer_range(option: PeerDisplayOption) -> Option<std::ops::RangeInclusive<i32>> {
    match option {
        EdgeScrollEdgeThickness => Some(20..=150),
        TrackpadSpeed => Some(10..=1000),
        CustomImageQuality => Some(10..=2000),
        CustomFps => Some(5..=120),
        _ => None,
    }
}

fn is_boolean(option: PeerDisplayOption) -> bool {
    option.is_session_restriction()
        || matches!(
            option,
            ShowRemoteCursor
                | CollapseToolbar
                | FollowRemoteCursor
                | FollowRemoteWindow
                | ZoomCursor
                | ShowQualityMonitor
                | ReverseMouseWheel
                | SwapLeftRightMouse
                | DisplaysAsIndividualWindows
                | UseAllMyDisplaysForTheRemoteSession
                | I444
        )
}

pub(crate) fn option_for_key(key: &str) -> Option<PeerDisplayOption> {
    PeerDisplayOption::ALL
        .into_iter()
        .find(|&option| option.key() == key || policy_key(option) == key)
}

fn fixed_value(option: PeerDisplayOption) -> Option<String> {
    let stored = OVERWRITE_DISPLAY_SETTINGS
        .read()
        .unwrap()
        .get(option.key())
        .cloned()?;
    Some(match option {
        ScrollStyle => {
            local_value(option, Some(stored), false).unwrap_or_else(|| "scrollauto".to_owned())
        }
        EdgeScrollEdgeThickness | TrackpadSpeed => {
            local_value(option, Some(stored), false).unwrap_or_else(|| "100".to_owned())
        }
        CustomImageQuality | CustomFps => {
            local_value(option, Some(stored), false)
                .unwrap_or_else(|| if option == CustomImageQuality { "50" } else { "30" }.to_owned())
        }
        CodecPreference => {
            local_value(option, Some(stored), false).unwrap_or_else(|| "auto".to_owned())
        }
        _ if is_boolean(option) && option != ShowRemoteCursor => {
            if stored == "Y" { "Y" } else { "N" }.to_owned()
        }
        _ => stored,
    })
}

fn value(option: PeerDisplayOption, value: &serde_json::Value) -> Option<String> {
    if is_boolean(option) {
        value
            .as_bool()
            .map(|value| if value { "Y" } else { "N" }.to_owned())
    } else if integer_range(option).is_some() {
        value.as_i64().map(|value| value.to_string())
    } else {
        value.as_str().map(str::to_owned)
    }
}

fn log_read(result: ResultType<Option<String>>) -> Option<String> {
    match result {
        Ok(value) => value,
        Err(err) => {
            hbb_common::throttled_log!(
                std::time::Duration::from_secs(30),
                warn,
                "Failed to read stored display preferences: {err}"
            );
            None
        }
    }
}

fn local_value(option: PeerDisplayOption, value: Option<String>, peer: bool) -> Option<String> {
    if matches!(option, CustomImageQuality | CustomFps) {
        return option
            .video_number(&value?)
            .map(|number| number.to_string());
    }
    if option == I444 {
        return match value.as_deref() {
            Some("Y") => Some("Y".to_owned()),
            Some("N" | "") => Some("N".to_owned()),
            _ => None,
        };
    }
    value.filter(|value| match option {
        ViewStyle => {
            matches!(value.as_str(), "original" | "adaptive") || (peer && value == "custom")
        }
        ImageQuality => matches!(value.as_str(), "best" | "balanced" | "low" | "custom"),
        ScrollStyle => matches!(value.as_str(), "scrollauto" | "scrollbar" | "scrolledge"),
        CodecPreference => matches!(value.as_str(), "auto" | "vp8" | "vp9" | "av1" | "h264" | "h265"),
        EdgeScrollEdgeThickness | TrackpadSpeed => integer_range(option).is_some_and(|range| {
            value
                .parse::<i32>()
                .is_ok_and(|value| range.contains(&value))
        }),
        _ => matches!(value.as_str(), "Y" | "N"),
    })
}

#[derive(Default)]
pub(crate) struct Rules(Option<Snapshot>);

impl Rules {
    pub(crate) fn current() -> Self {
        if cfg!(feature = "flutter") {
            Self::from_snapshot(super::active_snapshot())
        } else {
            Self::default()
        }
    }

    pub(crate) fn from_snapshot(snapshot: Option<Snapshot>) -> Self {
        Self(snapshot)
    }

    pub(crate) fn applies_to(&self, option: PeerDisplayOption) -> bool {
        (option != EnableFileCopyPaste || cfg!(any(windows, feature = "unix-file-copy-paste")))
            && self.0.as_ref().is_some_and(|snapshot| {
            let key = policy_key(option);
            snapshot.enforced.contains_key(key) || snapshot.defaults.contains_key(key)
        })
    }

    pub(crate) fn locked(&self, option: PeerDisplayOption) -> bool {
        self.applies_to(option) && (fixed_value(option).is_some() || self.enforced(option))
    }

    pub(crate) fn has_session_restrictions(&self) -> bool {
        PeerDisplayOption::ALL
            .into_iter()
            .any(|option| option.is_session_restriction() && self.applies_to(option))
    }

    fn enforced(&self, option: PeerDisplayOption) -> bool {
        self.0
            .as_ref()
            .is_some_and(|snapshot| snapshot.enforced.contains_key(policy_key(option)))
    }

    pub(crate) fn cursor_can_follow(&self, peer: &str) -> bool {
        fixed_value(ShowRemoteCursor)
            .or_else(|| self.resolve(ShowRemoteCursor, Some(peer)))
            .map_or(true, |value| value == "Y")
    }

    pub(crate) fn resolve(&self, option: PeerDisplayOption, peer: Option<&str>) -> Option<String> {
        self.resolve_with(
            option,
            || fixed_value(option),
            || peer.and_then(|id| log_read(PeerConfig::explicit_display_option(id, option))),
            || {
                if option.is_nested_toggle() {
                    return log_read(UserDefaultConfig::explicit_user_default_option(option.key()))
                        .map(|value| if value.is_empty() { "N".to_owned() } else { value });
                }
                log_read(UserDefaultConfig::explicit_display_option(option))
            },
        )
    }

    fn resolve_with(
        &self,
        option: PeerDisplayOption,
        fixed: impl FnOnce() -> Option<String>,
        peer: impl FnOnce() -> Option<String>,
        user: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        let snapshot = self.0.as_ref()?;
        if !self.applies_to(option) {
            return None;
        }
        let key = policy_key(option);
        fixed()
            .or_else(|| {
                snapshot
                    .enforced
                    .get(key)
                    .and_then(|s| value(option, &s.value))
            })
            .or_else(|| local_value(option, peer(), true))
            .or_else(|| local_value(option, user(), false))
            .or_else(|| {
                snapshot
                    .defaults
                    .get(key)
                    .and_then(|s| value(option, &s.value))
            })
    }

    pub(crate) fn store(
        &self,
        config: &PeerConfig,
        id: &str,
        changed: Option<PeerDisplayOption>,
    ) -> bool {
        self.store_changed(config, id, changed.as_slice())
    }

    pub(crate) fn store_changed(
        &self,
        config: &PeerConfig,
        id: &str,
        changed: &[PeerDisplayOption],
    ) -> bool {
        let preserve_peer = self.preserves_peer_preferences();
        if !preserve_peer
            && ![ViewStyle, ImageQuality, ShowRemoteCursor]
                .into_iter()
                .any(|option| self.applies_to(option))
        {
            config.store(id);
            return true;
        }
        let preserve: Vec<_> = PeerDisplayOption::ALL
            .into_iter()
            .filter(|&option| {
                !changed.contains(&option)
                    && ((preserve_peer && is_session_preference(option))
                        || self.applies_to(option)
                        || (option == ImageQuality
                            && [CustomImageQuality, CustomFps].into_iter().any(|numeric| {
                                changed.contains(&numeric) || self.applies_to(numeric)
                            })))
            })
            .collect();
        let explicit_seeds = self.explicit_seed_options();
        match config.store_preserving_display_with_explicit_seeds(id, &preserve, &explicit_seeds) {
            Ok(()) => true,
            Err(err) => {
                hbb_common::throttled_log!(
                    std::time::Duration::from_secs(30),
                    error,
                    "Failed to save peer config '{id}' while preserving display preferences: {err}"
                );
                false
            }
        }
    }

    pub(crate) fn preserves_peer_preferences(&self) -> bool {
        // Peer-info saves also run after a rule is cleared. An absent leaf must stay absent.
        (cfg!(feature = "flutter") && super::store::installed())
            || PeerDisplayOption::ALL
                .into_iter()
                .any(|option| is_session_preference(option) && self.applies_to(option))
    }

    pub(crate) fn explicit_seed_options(&self) -> Vec<PeerDisplayOption> {
        let Some(snapshot) = &self.0 else {
            return Vec::new();
        };
        PeerDisplayOption::ALL
            .into_iter()
            .filter(|&option| {
                is_session_preference(option)
                    && (snapshot.defaults.contains_key(policy_key(option))
                        || (option.is_session_restriction() && self.applies_to(option)))
            })
            .collect()
    }
}

fn is_session_preference(option: PeerDisplayOption) -> bool {
    !matches!(option, ViewStyle | ImageQuality | ShowRemoteCursor)
}

#[derive(Default)]
pub(crate) struct SessionPreferences {
    values: Vec<SessionPreference>,
    refresh_ui: bool,
    pub(crate) follow_eligible: bool,
    pub(crate) follow_cursor_applied: bool,
    pub(crate) follow_window_applied: bool,
    pub(crate) privacy_implementation: Option<String>,
}

struct SessionPreference {
    option: PeerDisplayOption,
    value: String,
    locked: bool,
}

impl SessionPreferences {
    pub(crate) fn capture(
        &mut self,
        rules: &Rules,
        peer: &str,
        eligible: impl Fn(PeerDisplayOption) -> bool,
    ) {
        self.follow_eligible = false;
        self.follow_cursor_applied = false;
        self.follow_window_applied = false;
        self.privacy_implementation = None;
        self.values = PeerDisplayOption::ALL
            .into_iter()
            .filter(|&option| is_session_preference(option) && eligible(option))
            .filter_map(|option| {
                let value = rules.resolve(option, Some(peer))?;
                Some(SessionPreference {
                    option,
                    value,
                    locked: rules.locked(option),
                })
            })
            .collect();
        self.refresh_ui |= [
            CollapseToolbar,
            FollowRemoteCursor,
            ZoomCursor,
            ShowQualityMonitor,
            TrackpadSpeed,
            CustomImageQuality,
            CustomFps,
            CodecPreference,
            I444,
        ]
        .into_iter()
        .any(|option| self.get(option).is_some())
            || self
                .values
                .iter()
                .any(|entry| entry.option.is_session_restriction());
    }

    pub(crate) fn get(&self, option: PeerDisplayOption) -> Option<&str> {
        self.values
            .iter()
            .find(|entry| entry.option == option)
            .map(|entry| entry.value.as_str())
    }

    pub(crate) fn has_session_restrictions(&self) -> bool {
        self.values
            .iter()
            .any(|entry| entry.option.is_session_restriction())
    }

    pub(crate) fn get_toggle(&self, key: &str) -> Option<bool> {
        self.values
            .iter()
            .find(|entry| {
                is_boolean(entry.option)
                    && (entry.option.key() == key || policy_key(entry.option) == key)
            })
            .map(|entry| entry.value == "Y")
    }

    pub(crate) fn get_nested(&self, key: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|entry| {
                entry.option.is_nested()
                    && (entry.option.key() == key || policy_key(entry.option) == key)
            })
            .map(|entry| {
                if entry.option.is_nested_toggle() && entry.value == "N" {
                    ""
                } else {
                    entry.value.as_str()
                }
            })
    }

    pub(crate) fn locked(&self, option: PeerDisplayOption) -> bool {
        self.values
            .iter()
            .any(|entry| entry.option == option && entry.locked)
    }

    pub(crate) fn edit(&mut self, option: PeerDisplayOption, value: String) {
        if let Some(entry) = self.values.iter_mut().find(|entry| entry.option == option) {
            entry.value = value;
        }
    }

    #[cfg(feature = "flutter")]
    pub(crate) fn refresh_ui(&self) -> bool {
        self.refresh_ui
    }
}

pub(crate) fn valid_peer_value(option: PeerDisplayOption, stored: &str) -> bool {
    local_value(option, Some(stored.to_owned()), true).is_some()
}

pub(crate) fn locked(key: &str) -> bool {
    if key == MONITOR_TOOLBAR || key == keys::OPTION_SHOW_MONITORS_TOOLBAR {
        return cfg!(feature = "flutter")
            && super::active_snapshot().is_some_and(|snapshot| {
                monitor_toolbar_winner(&snapshot, monitor_toolbar_fixed).is_some()
            });
    }
    option_for_key(key).is_some_and(|option| Rules::current().locked(option))
}

pub(super) fn unsupported(key: &str) -> bool {
    (key == keys::OPTION_ENABLE_FILE_COPY_PASTE
        && !cfg!(any(windows, feature = "unix-file-copy-paste")))
        || (!cfg!(feature = "flutter")
            && (key == MONITOR_TOOLBAR
                || PeerDisplayOption::ALL
                    .into_iter()
                    .any(|option| policy_key(option) == key)))
}

pub(super) fn report(
    snapshot: &Snapshot,
    key: &str,
) -> Option<(EffectiveSource, Option<serde_json::Value>)> {
    if key == MONITOR_TOOLBAR {
        return monitor_toolbar_winner(snapshot, monitor_toolbar_fixed)
            .map(|(source, value)| (source, Some(value.into())));
    }
    let option = PeerDisplayOption::ALL
        .into_iter()
        .find(|&option| policy_key(option) == key)?;
    let enforced = snapshot.enforced.get(key);
    if enforced.is_none() && !snapshot.defaults.contains_key(key) {
        return None;
    }
    let winner = if let Some(value) = fixed_value(option) {
        let value = if is_boolean(option) {
            (value == "Y").into()
        } else if integer_range(option).is_some() {
            value.parse::<i32>().ok()?.into()
        } else {
            value.into()
        };
        Some((EffectiveSource::Fixed, value))
    } else {
        enforced.map(|setting| (EffectiveSource::Enforced, setting.value.clone()))
    };
    if let Some((source, value)) = winner {
        let session_dependent = match option {
            ShowRemoteCursor => value.as_bool() == Some(false),
            FollowRemoteCursor
            | FollowRemoteWindow
            | ZoomCursor
            | DisplaysAsIndividualWindows
            | UseAllMyDisplaysForTheRemoteSession => value.as_bool() == Some(true),
            ScrollStyle | EdgeScrollEdgeThickness | CustomImageQuality | CustomFps
            | CodecPreference => true,
            I444 => value.as_bool() == Some(true),
            ViewOnly | DisableAudio | DisableClipboard => value.as_bool() == Some(false),
            EnableFileCopyPaste | SyncInitClipboard | LockAfterSessionEnd | PrivacyMode
            | TerminalPersistent => value.as_bool() == Some(true),
            _ => false,
        };
        if !session_dependent {
            return Some((source, Some(value)));
        }
    }
    Some((EffectiveSource::SessionDependent, None))
}

pub(crate) fn user_default(key: &str) -> Option<String> {
    if key == keys::OPTION_SHOW_MONITORS_TOOLBAR {
        if !cfg!(feature = "flutter") {
            return None;
        }
        let (_, value) = monitor_toolbar(&super::active_snapshot()?)?;
        return Some(if value { "Y" } else { "N" }.to_owned());
    }
    let option = PeerDisplayOption::ALL
        .into_iter()
        .find(|option| option.key() == key)?;
    Rules::current().resolve(option, None)
}

pub(crate) fn write_user_default(key: &str, value: &str) -> bool {
    if key == keys::OPTION_SHOW_MONITORS_TOOLBAR && cfg!(feature = "flutter") {
        let Some(snapshot) = super::active_snapshot() else {
            return false;
        };
        if !monitor_toolbar_managed(&snapshot) {
            return false;
        }
        if monitor_toolbar_winner(&snapshot, monitor_toolbar_fixed).is_none() {
            let value = if value == "Y" { "Y" } else { "N" }.to_owned();
            if let Err(err) = UserDefaultConfig::set_explicit_user_default_option(key, value) {
                hbb_common::log::error!("Failed to save user display preference {key}: {err}");
            }
        }
        return true;
    }
    let Some(option) = PeerDisplayOption::ALL
        .into_iter()
        .find(|option| option.key() == key)
    else {
        return false;
    };
    let rules = Rules::current();
    if matches!(option, CustomImageQuality | CustomFps) && rules.enforced(ImageQuality) {
        return true;
    }
    if !rules.applies_to(option) {
        return false;
    }
    if !rules.locked(option) {
        let value = match (option, value) {
            (option, "") if is_boolean(option) => Some("N".to_owned()),
            (_, "") => Some(String::new()),
            _ => local_value(option, Some(value.to_owned()), false),
        };
        if let Some(value) = value {
            if let Err(err) = UserDefaultConfig::set_explicit_display_option(option, value) {
                hbb_common::log::error!("Failed to save user display preference {key}: {err}");
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_monitor_toolbar_uses_the_user_default_without_replacing_it() {
        let mut snapshot: Snapshot = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "authority": "https://policy.example",
            "device_guid": "test-device",
            "enrollment_id": "test-enrollment",
            "revision": "1",
            "disposition": "active",
            "catalog_sha256": "test-catalog",
            "defaults": {
                (MONITOR_TOOLBAR): {"value": true, "scope": {"kind": "global", "id": "all"}}
            },
            "enforced": {}
        }))
        .unwrap();
        let local_off = || Some("N".to_owned());
        assert_eq!(
            resolve_monitor_toolbar(&snapshot, || None, || None),
            Some((EffectiveSource::Default, true))
        );
        assert_eq!(
            resolve_monitor_toolbar(&snapshot, || None, local_off),
            Some((EffectiveSource::Local, false))
        );
        snapshot.enforced.insert(
            MONITOR_TOOLBAR.to_owned(),
            snapshot.defaults[MONITOR_TOOLBAR].clone(),
        );
        assert_eq!(
            resolve_monitor_toolbar(&snapshot, || None, local_off),
            Some((EffectiveSource::Enforced, true))
        );
        assert_eq!(
            resolve_monitor_toolbar(&snapshot, local_off, || None),
            Some((EffectiveSource::Fixed, false))
        );
        snapshot.enforced.clear();
        assert_eq!(
            resolve_monitor_toolbar(&snapshot, || None, local_off),
            Some((EffectiveSource::Local, false))
        );
        snapshot.defaults.clear();
        assert_eq!(resolve_monitor_toolbar(&snapshot, || None, local_off), None);
        assert_eq!(unsupported(MONITOR_TOOLBAR), !cfg!(feature = "flutter"));
    }

    #[test]
    fn managed_display_resolves_explicit_choices_before_a_default() {
        let snapshot = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "authority": "https://policy.example",
            "device_guid": "test-device",
            "enrollment_id": "test-enrollment",
            "revision": "1",
            "disposition": "active",
            "catalog_sha256": "test-catalog",
            "defaults": {
                "view-style": {"value": "adaptive", "scope": {"kind": "global", "id": "all"}},
                "image-quality": {"value": "low", "scope": {"kind": "global", "id": "all"}}
            },
            "enforced": {
                "show-remote-cursor": {"value": false, "scope": {"kind": "global", "id": "all"}}
            }
        }))
        .unwrap();
        let rules = Rules::from_snapshot(Some(snapshot));
        let resolve = |option, fixed: Option<&str>, peer: Option<&str>, user: Option<&str>| {
            rules.resolve_with(
                option,
                || fixed.map(str::to_owned),
                || peer.map(str::to_owned),
                || user.map(str::to_owned),
            )
        };
        assert_eq!(
            resolve(ViewStyle, None, None, None).as_deref(),
            Some("adaptive")
        );
        assert_eq!(
            resolve(ViewStyle, None, None, Some("original")).as_deref(),
            Some("original")
        );
        assert_eq!(
            resolve(ViewStyle, None, Some("custom"), Some("original")).as_deref(),
            Some("custom")
        );
        assert_eq!(
            resolve(ImageQuality, None, Some("balanced"), Some("best")).as_deref(),
            Some("balanced")
        );
        assert_eq!(
            resolve(ShowRemoteCursor, None, Some("Y"), None).as_deref(),
            Some("N")
        );
        assert_eq!(
            resolve(ShowRemoteCursor, Some("Y"), None, None).as_deref(),
            Some("Y")
        );
        assert!(rules.locked(ShowRemoteCursor));
        assert!(!Rules::default().locked(ShowRemoteCursor));
        assert_eq!(Rules::default().resolve(ViewStyle, None), None);
    }

    #[test]
    fn managed_peer_navigation_resolves_fixed_enforced_peer_and_generic_values() {
        let snapshot = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "authority": "https://policy.example",
            "device_guid": "test-device",
            "enrollment_id": "test-enrollment",
            "revision": "1",
            "disposition": "active",
            "catalog_sha256": "test-catalog",
            "defaults": {
                "collapse-toolbar": {"value": true, "scope": {"kind": "global", "id": "all"}},
                "scroll-style": {"value": "scrolledge", "scope": {"kind": "global", "id": "all"}},
                "edge-scroll-edge-thickness": {"value": 20, "scope": {"kind": "global", "id": "all"}}
            },
            "enforced": {
                "trackpad-speed": {"value": 1000, "scope": {"kind": "global", "id": "all"}},
                "zoom-cursor": {"value": false, "scope": {"kind": "global", "id": "all"}}
            }
        }))
        .unwrap();
        let rules = Rules::from_snapshot(Some(snapshot));
        assert!(rules.explicit_seed_options() == [CollapseToolbar, ScrollStyle, EdgeScrollEdgeThickness]);
        let resolve = |option, fixed: Option<&str>, peer: Option<&str>, user: Option<&str>| {
            rules.resolve_with(
                option,
                || fixed.map(str::to_owned),
                || peer.map(str::to_owned),
                || user.map(str::to_owned),
            )
        };
        assert_eq!(
            resolve(CollapseToolbar, None, Some("N"), None).as_deref(),
            Some("N")
        );
        assert_eq!(
            resolve(ScrollStyle, None, None, Some("scrollbar")).as_deref(),
            Some("scrollbar")
        );
        assert_eq!(
            resolve(EdgeScrollEdgeThickness, None, Some("19"), None).as_deref(),
            Some("20")
        );
        assert_eq!(
            resolve(TrackpadSpeed, None, Some("100"), None).as_deref(),
            Some("1000")
        );
        assert_eq!(
            resolve(TrackpadSpeed, Some("100"), None, None).as_deref(),
            Some("100")
        );
    }
}
