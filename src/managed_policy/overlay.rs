use super::{active_snapshot, store};
use base::managed_policy::{Disposition, EffectiveSource, Snapshot};
use hbb_common::config::{self, Config, LocalConfig};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Settings,
    Local,
    Builtin,
    Hard,
}

const ENTRIES: &[(&str, Kind)] = &[
    // Host Config2 settings (31)
    ("access-mode", Kind::Settings),
    ("allow-remote-config-modification", Kind::Settings),
    ("enable-lan-discovery", Kind::Settings),
    ("direct-server", Kind::Settings),
    ("direct-access-port", Kind::Settings),
    ("whitelist", Kind::Settings),
    ("id-whitelist", Kind::Settings),
    ("allow-only-conn-window-open", Kind::Settings),
    ("approve-mode", Kind::Settings),
    ("verification-method", Kind::Settings),
    ("temporary-password-length", Kind::Settings),
    ("allow-hide-cm", Kind::Settings),
    ("proxy-url", Kind::Settings),
    ("proxy-username", Kind::Settings),
    ("proxy-password", Kind::Settings),
    ("enable-trusted-devices", Kind::Settings),
    ("allow-numeric-one-time-password", Kind::Settings),
    ("windows-service-video-save-directory", Kind::Settings),
    ("allow-auto-update", Kind::Settings),
    ("relay-server", Kind::Settings),
    ("disable-udp", Kind::Settings),
    ("allow-websocket", Kind::Settings),
    ("allow-insecure-tls-fallback", Kind::Settings),
    ("preset-address-book-name", Kind::Settings),
    ("preset-address-book-tag", Kind::Settings),
    ("preset-address-book-alias", Kind::Settings),
    ("preset-address-book-password", Kind::Settings),
    ("preset-address-book-note", Kind::Settings),
    ("preset-device-username", Kind::Settings),
    ("preset-device-name", Kind::Settings),
    ("preset-note", Kind::Settings),
    // LocalConfig settings (4)
    ("hide-recording-button", Kind::Local),
    ("video-save-directory", Kind::Local),
    ("allow-remote-cm-modification", Kind::Local),
    ("pre-elevate-service", Kind::Local),
    // Built-in settings (25)
    ("allow-logon-screen-password", Kind::Builtin),
    ("enable-perm-change-in-accept-window", Kind::Builtin),
    ("disable-change-permanent-password", Kind::Builtin),
    ("disable-change-id", Kind::Builtin),
    ("disable-unlock-pin", Kind::Builtin),
    ("hide-stop-service", Kind::Builtin),
    ("hide-tray", Kind::Builtin),
    ("hide-security-settings", Kind::Builtin),
    ("hide-network-settings", Kind::Builtin),
    ("hide-server-settings", Kind::Builtin),
    ("hide-proxy-settings", Kind::Builtin),
    ("hide-websocket-settings", Kind::Builtin),
    ("hide-remote-printer-settings", Kind::Builtin),
    ("hide-general-settings", Kind::Builtin),
    ("hide-username-on-card", Kind::Builtin),
    ("hide-help-cards", Kind::Builtin),
    ("remove-preset-password-warning", Kind::Builtin),
    (
        "allow-command-line-settings-when-settings-disabled",
        Kind::Builtin,
    ),
    ("allow-https-21114", Kind::Builtin),
    ("allow-hostname-as-id", Kind::Builtin),
    ("default-connect-password", Kind::Builtin),
    ("preset-user-name", Kind::Builtin),
    ("preset-strategy-name", Kind::Builtin),
    ("preset-device-group-name", Kind::Builtin),
    ("register-device", Kind::Builtin),
    // Hard settings (4)
    ("password", Kind::Hard),
    ("conn-type", Kind::Hard),
    ("disable-settings", Kind::Hard),
    ("disable-installation", Kind::Hard),
];

struct BuildBaseline {
    overwrite_settings: HashMap<String, String>,
    default_settings: HashMap<String, String>,
    overwrite_local_settings: HashMap<String, String>,
    default_local_settings: HashMap<String, String>,
    builtin_settings: HashMap<String, String>,
    hard_settings: HashMap<String, String>,
}

impl BuildBaseline {
    fn capture() -> Self {
        Self {
            overwrite_settings: config::OVERWRITE_SETTINGS.read().unwrap().clone(),
            default_settings: config::DEFAULT_SETTINGS.read().unwrap().clone(),
            overwrite_local_settings: config::OVERWRITE_LOCAL_SETTINGS.read().unwrap().clone(),
            default_local_settings: config::DEFAULT_LOCAL_SETTINGS.read().unwrap().clone(),
            builtin_settings: config::BUILTIN_SETTINGS.read().unwrap().clone(),
            hard_settings: config::HARD_SETTINGS.read().unwrap().clone(),
        }
    }

    fn fixed(&self, key: &str, kind: Kind) -> Option<&str> {
        let map = match kind {
            Kind::Settings => &self.overwrite_settings,
            Kind::Local => &self.overwrite_local_settings,
            Kind::Builtin => &self.builtin_settings,
            Kind::Hard => &self.hard_settings,
        };
        map.get(key).map(String::as_str)
    }
}

static BASELINE: OnceLock<BuildBaseline> = OnceLock::new();
static APPLY_LOCK: Mutex<()> = Mutex::new(());

fn baseline() -> &'static BuildBaseline {
    BASELINE.get_or_init(BuildBaseline::capture)
}

pub(super) fn kind(key: &str) -> Option<Kind> {
    ENTRIES
        .iter()
        .find_map(|&(k, kind)| (k == key).then_some(kind))
}

pub(super) fn is_key(key: &str) -> bool {
    kind(key).is_some()
}

pub(super) fn unsupported(key: &str) -> bool {
    key == "windows-service-video-save-directory" && !cfg!(windows)
}

pub(crate) fn initialize() {
    let _ = baseline();
    apply_current();
}

pub(crate) fn apply_current() {
    let snapshot = store::installed()
        .then(active_snapshot)
        .flatten()
        .filter(|s| s.disposition == Disposition::Active);
    apply_snapshot(snapshot.as_ref());
}

fn format_value(value: &Value) -> String {
    match value {
        Value::Bool(true) => "Y".to_owned(),
        Value::Bool(false) => "N".to_owned(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn set_or_restore(
    target: &mut HashMap<String, String>,
    baseline: &HashMap<String, String>,
    key: &str,
    next: Option<String>,
) -> bool {
    let desired = next.or_else(|| baseline.get(key).cloned());
    if target.get(key) == desired.as_ref() {
        return false;
    }
    match desired {
        Some(value) => {
            target.insert(key.to_owned(), value);
        }
        None => {
            target.remove(key);
        }
    }
    true
}

fn non_empty_if_required(key: &str, value: String) -> Option<String> {
    if matches!(key, "proxy-url" | "password") && value.is_empty() {
        None
    } else {
        Some(value)
    }
}

pub(super) fn apply_snapshot(snapshot: Option<&Snapshot>) {
    let base = baseline();
    apply_snapshot_with_baseline(snapshot, base);
}

fn apply_snapshot_with_baseline(snapshot: Option<&Snapshot>, base: &BuildBaseline) {
    let _guard = APPLY_LOCK.lock().unwrap();
    let active = snapshot.filter(|s| s.disposition == Disposition::Active);

    #[cfg(feature = "transport-v1")]
    let authority = config::authority::Mutation::custom();

    let mut overwrite_settings = config::OVERWRITE_SETTINGS.write().unwrap();
    let mut default_settings = config::DEFAULT_SETTINGS.write().unwrap();
    let mut overwrite_local = config::OVERWRITE_LOCAL_SETTINGS.write().unwrap();
    let mut default_local = config::DEFAULT_LOCAL_SETTINGS.write().unwrap();
    let mut builtin_settings = config::BUILTIN_SETTINGS.write().unwrap();
    let mut hard_settings = config::HARD_SETTINGS.write().unwrap();

    for &(key, entry_kind) in ENTRIES {
        if unsupported(key) {
            continue;
        }
        let enforced = active
            .and_then(|s| s.enforced.get(key))
            .and_then(|setting| non_empty_if_required(key, format_value(&setting.value)));
        let default = active
            .and_then(|s| s.defaults.get(key))
            .and_then(|setting| non_empty_if_required(key, format_value(&setting.value)));

        match entry_kind {
            Kind::Settings => {
                if base.overwrite_settings.contains_key(key) {
                    continue;
                }
                set_or_restore(
                    &mut overwrite_settings,
                    &base.overwrite_settings,
                    key,
                    enforced,
                );
                let next_default = if base.default_settings.contains_key(key) {
                    None
                } else {
                    default
                };
                set_or_restore(
                    &mut default_settings,
                    &base.default_settings,
                    key,
                    next_default,
                );
            }
            Kind::Local => {
                if base.overwrite_local_settings.contains_key(key) {
                    continue;
                }
                set_or_restore(
                    &mut overwrite_local,
                    &base.overwrite_local_settings,
                    key,
                    enforced,
                );
                let next_default = if base.default_local_settings.contains_key(key) {
                    None
                } else {
                    default
                };
                set_or_restore(
                    &mut default_local,
                    &base.default_local_settings,
                    key,
                    next_default,
                );
            }
            Kind::Builtin => {
                if base.builtin_settings.contains_key(key) {
                    continue;
                }
                set_or_restore(
                    &mut builtin_settings,
                    &base.builtin_settings,
                    key,
                    enforced.or(default),
                );
            }
            Kind::Hard => {
                if base.hard_settings.contains_key(key) {
                    continue;
                }
                set_or_restore(
                    &mut hard_settings,
                    &base.hard_settings,
                    key,
                    enforced.or(default),
                );
            }
        }
    }

    drop(hard_settings);
    drop(builtin_settings);
    drop(default_local);
    drop(overwrite_local);
    drop(default_settings);
    drop(overwrite_settings);

    #[cfg(feature = "transport-v1")]
    let _authority_wake = authority.finish_custom();
}

pub(super) fn locked(key: &str) -> bool {
    let Some(entry_kind) = kind(key) else {
        return false;
    };
    if unsupported(key) {
        return false;
    }
    if baseline().fixed(key, entry_kind).is_some() {
        return true;
    }
    store::installed()
        .then(active_snapshot)
        .flatten()
        .is_some_and(|s| s.disposition == Disposition::Active && s.enforced.contains_key(key))
}

pub(super) fn delivery_source(s: &Snapshot, key: &str) -> Option<EffectiveSource> {
    let entry_kind = kind(key)?;
    if unsupported(key) {
        return Some(EffectiveSource::Unsupported);
    }
    if baseline().fixed(key, entry_kind).is_some() {
        return Some(EffectiveSource::Fixed);
    }
    if s.enforced.contains_key(key) {
        return Some(EffectiveSource::Enforced);
    }
    if !s.defaults.contains_key(key) {
        return None;
    }
    match entry_kind {
        Kind::Builtin | Kind::Hard => Some(EffectiveSource::Default),
        Kind::Settings | Kind::Local => {
            if cfg!(windows) {
                Some(EffectiveSource::SessionDependent)
            } else {
                None
            }
        }
    }
}

pub(super) fn needs_profile_source(s: &Snapshot, key: &str) -> bool {
    matches!(kind(key), Some(Kind::Settings | Kind::Local))
        && !unsupported(key)
        && s.defaults.contains_key(key)
        && delivery_source(s, key).is_none()
}

pub(super) fn report(
    s: &Snapshot,
    key: &str,
    host_options: Option<&HashMap<String, String>>,
) -> Option<(Value, EffectiveSource)> {
    let entry_kind = kind(key)?;
    if unsupported(key) {
        return Some((Value::Null, EffectiveSource::Unsupported));
    }
    if let Some(fixed) = baseline().fixed(key, entry_kind) {
        return Some((json!(fixed), EffectiveSource::Fixed));
    }
    if let Some(setting) = s.enforced.get(key) {
        return Some((setting.value.clone(), EffectiveSource::Enforced));
    }
    let default_setting = s.defaults.get(key)?;
    match entry_kind {
        Kind::Builtin | Kind::Hard => {
            Some((default_setting.value.clone(), EffectiveSource::Default))
        }
        Kind::Local => {
            if let Some(raw) = LocalConfig::get_explicit_option(key) {
                Some((json!(raw), EffectiveSource::Local))
            } else {
                Some((default_setting.value.clone(), EffectiveSource::Default))
            }
        }
        Kind::Settings => {
            let explicit = host_options
                .and_then(|map| map.get(key).cloned())
                .or_else(|| {
                    host_options
                        .is_none()
                        .then(|| Config::get_explicit_option(key))
                        .flatten()
                });
            if let Some(raw) = explicit {
                Some((json!(raw), EffectiveSource::Local))
            } else if host_options.is_none() && cfg!(windows) && crate::platform::is_root() {
                Some((Value::Null, EffectiveSource::SessionDependent))
            } else {
                Some((default_setting.value.clone(), EffectiveSource::Default))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::managed_policy::{Scope, Setting};
    use std::collections::BTreeMap;

    fn make_snapshot(defaults: Vec<(&str, Value)>, enforced: Vec<(&str, Value)>) -> Snapshot {
        let scope = Scope {
            kind: "template".into(),
            id: "00000000-0000-4000-8000-000000000001".into(),
        };
        let to_map = |items: Vec<(&str, Value)>| -> BTreeMap<String, Setting> {
            items
                .into_iter()
                .map(|(k, v)| {
                    (
                        k.to_owned(),
                        Setting {
                            value: v,
                            scope: scope.clone(),
                        },
                    )
                })
                .collect()
        };
        Snapshot {
            schema_version: 1,
            authority: "https://policy.example".into(),
            device_guid: "ZGV2aWNl".into(),
            enrollment_id: "00000000-0000-4000-8000-000000000099".into(),
            revision: "1".into(),
            restart_nonce: None,
            disposition: Disposition::Active,
            catalog_sha256: base::managed_policy::catalog_sha256().into(),
            unsupported: Vec::new(),
            defaults: to_map(defaults),
            enforced: to_map(enforced),
        }
    }

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn overlay_applies_and_reverts_settings_local_builtin_and_hard_keys() {
        let _test_guard = TEST_LOCK.lock().unwrap();
        let base = BuildBaseline::capture();
        let snapshot = make_snapshot(
            vec![
                ("hide-recording-button", json!(true)),
                ("allow-hide-cm", json!(true)),
            ],
            vec![
                ("hide-stop-service", json!(true)),
                ("hide-tray", json!(true)),
                ("access-mode", json!("view")),
                ("disable-settings", json!(true)),
                ("conn-type", json!("incoming")),
            ],
        );

        apply_snapshot_with_baseline(Some(&snapshot), &base);

        assert_eq!(crate::get_builtin_option("hide-stop-service"), "Y");
        assert_eq!(crate::get_builtin_option("hide-tray"), "Y");
        assert_eq!(LocalConfig::get_option("hide-recording-button"), "Y");
        assert_eq!(Config::get_option("allow-hide-cm"), "Y");
        assert_eq!(Config::get_option("access-mode"), "view");
        assert!(config::is_disable_settings());
        assert!(config::is_incoming_only());

        // Revoking / clearing restores the baseline cleanly.
        apply_snapshot_with_baseline(None, &base);

        assert_eq!(
            crate::get_builtin_option("hide-stop-service"),
            base.builtin_settings
                .get("hide-stop-service")
                .cloned()
                .unwrap_or_default()
        );
        assert_eq!(
            crate::get_builtin_option("hide-tray"),
            base.builtin_settings
                .get("hide-tray")
                .cloned()
                .unwrap_or_default()
        );
        assert_eq!(
            config::OVERWRITE_SETTINGS
                .read()
                .unwrap()
                .get("access-mode"),
            base.overwrite_settings.get("access-mode")
        );
        assert_eq!(
            config::DEFAULT_SETTINGS
                .read()
                .unwrap()
                .get("allow-hide-cm"),
            base.default_settings.get("allow-hide-cm")
        );
        assert_eq!(
            config::DEFAULT_LOCAL_SETTINGS
                .read()
                .unwrap()
                .get("hide-recording-button"),
            base.default_local_settings.get("hide-recording-button")
        );
        assert_eq!(
            config::HARD_SETTINGS
                .read()
                .unwrap()
                .get("disable-settings"),
            base.hard_settings.get("disable-settings")
        );
        assert_eq!(
            config::HARD_SETTINGS.read().unwrap().get("conn-type"),
            base.hard_settings.get("conn-type")
        );
    }

    #[test]
    fn overlay_respects_build_fixed_precedence() {
        let _test_guard = TEST_LOCK.lock().unwrap();
        let mut base = BuildBaseline::capture();
        base.builtin_settings
            .insert("hide-stop-service".into(), "N".into());
        config::BUILTIN_SETTINGS
            .write()
            .unwrap()
            .insert("hide-stop-service".into(), "N".into());

        let snapshot = make_snapshot(vec![], vec![("hide-stop-service", json!(true))]);
        apply_snapshot_with_baseline(Some(&snapshot), &base);
        assert_eq!(crate::get_builtin_option("hide-stop-service"), "N");

        // Clean up test entry.
        config::BUILTIN_SETTINGS
            .write()
            .unwrap()
            .remove("hide-stop-service");
    }

    #[test]
    fn overlay_covers_all_newly_unlocked_catalog_keys_without_duplication() {
        let mut seen = std::collections::HashSet::new();
        for &(key, _) in ENTRIES {
            assert!(seen.insert(key), "duplicate overlay key: {key}");
            assert!(
                base::managed_policy::effect(key).is_some(),
                "overlay key missing from catalog: {key}"
            );
        }
        assert_eq!(ENTRIES.len(), 64);
    }
}
