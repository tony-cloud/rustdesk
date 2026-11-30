use base::{
    config::keys,
    managed_policy::{EffectiveSource, Snapshot},
};
use hbb_common::{
    config::{PeerConfig, PeerDisplayOption, UserDefaultConfig, OVERWRITE_DISPLAY_SETTINGS},
    ResultType,
};

use PeerDisplayOption::{ImageQuality, ShowRemoteCursor, ViewStyle};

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

fn policy_key(option: PeerDisplayOption) -> &'static str {
    match option {
        ViewStyle => "view-style",
        ImageQuality => "image-quality",
        ShowRemoteCursor => "show-remote-cursor",
    }
}

fn fixed_value(option: PeerDisplayOption) -> Option<String> {
    OVERWRITE_DISPLAY_SETTINGS
        .read()
        .unwrap()
        .get(option.key())
        .cloned()
}

fn value(option: PeerDisplayOption, value: &serde_json::Value) -> Option<String> {
    if option == ShowRemoteCursor {
        value
            .as_bool()
            .map(|value| if value { "Y" } else { "N" }.to_owned())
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
    value.filter(|value| match option {
        ViewStyle => {
            matches!(value.as_str(), "original" | "adaptive") || (peer && value == "custom")
        }
        ImageQuality => matches!(value.as_str(), "best" | "balanced" | "low" | "custom"),
        ShowRemoteCursor => matches!(value.as_str(), "Y" | "N"),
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

    fn applies_to(&self, option: PeerDisplayOption) -> bool {
        self.0.as_ref().is_some_and(|snapshot| {
            let key = policy_key(option);
            snapshot.enforced.contains_key(key) || snapshot.defaults.contains_key(key)
        })
    }

    pub(crate) fn locked(&self, option: PeerDisplayOption) -> bool {
        self.applies_to(option) && (fixed_value(option).is_some() || self.enforced(option))
    }

    fn enforced(&self, option: PeerDisplayOption) -> bool {
        self.0
            .as_ref()
            .is_some_and(|snapshot| snapshot.enforced.contains_key(policy_key(option)))
    }

    pub(crate) fn resolve(&self, option: PeerDisplayOption, peer: Option<&str>) -> Option<String> {
        self.resolve_with(
            option,
            || fixed_value(option),
            || peer.and_then(|id| log_read(PeerConfig::explicit_display_option(id, option))),
            || log_read(UserDefaultConfig::explicit_display_option(option)),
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
        let active = PeerDisplayOption::ALL
            .into_iter()
            .filter(|&option| self.applies_to(option));
        let mut active = active.peekable();
        if active.peek().is_none() {
            config.store(id);
            return true;
        }
        let preserve: Vec<_> = active.filter(|&option| Some(option) != changed).collect();
        match config.store_preserving_display(id, &preserve) {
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
}

pub(crate) fn locked(key: &str) -> bool {
    if key == MONITOR_TOOLBAR || key == keys::OPTION_SHOW_MONITORS_TOOLBAR {
        return cfg!(feature = "flutter")
            && super::active_snapshot().is_some_and(|snapshot| {
                monitor_toolbar_winner(&snapshot, monitor_toolbar_fixed).is_some()
            });
    }
    PeerDisplayOption::ALL
        .into_iter()
        .find(|&option| option.key() == key || policy_key(option) == key)
        .is_some_and(|option| Rules::current().locked(option))
}

pub(super) fn unsupported(key: &str) -> bool {
    !cfg!(feature = "flutter")
        && (key == MONITOR_TOOLBAR
            || PeerDisplayOption::ALL
                .into_iter()
                .any(|option| policy_key(option) == key))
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
        let value = if option == ShowRemoteCursor {
            (value == "Y").into()
        } else {
            value.into()
        };
        Some((EffectiveSource::Fixed, value))
    } else {
        enforced.map(|setting| (EffectiveSource::Enforced, setting.value.clone()))
    };
    if let Some((source, value)) = winner {
        if option != ShowRemoteCursor || value.as_bool() == Some(true) {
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
    if matches!(
        key,
        keys::OPTION_CUSTOM_IMAGE_QUALITY | keys::OPTION_CUSTOM_FPS
    ) {
        return Rules::current().enforced(ImageQuality);
    }
    let Some(option) = PeerDisplayOption::ALL
        .into_iter()
        .find(|option| option.key() == key)
    else {
        return false;
    };
    let rules = Rules::current();
    if !rules.applies_to(option) {
        return false;
    }
    if !rules.locked(option) {
        let value = match (option, value) {
            (ShowRemoteCursor, "") => Some("N".to_owned()),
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
}
