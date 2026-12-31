use super::{active_snapshot, read_record, store, State};
use base::{
    config::keys,
    managed_policy::{Disposition, EffectiveSource, Snapshot},
};
use hbb_common::{
    config::{self, Config, LocalConfig},
    ResultType,
};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{Mutex, Once, OnceLock},
    time::Duration,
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
    // Built-in settings (28)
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
    (keys::OPTION_SHOW_CONNECTION_IP, Kind::Builtin),
    (keys::OPTION_MASK_CONNECTION_IP, Kind::Builtin),
    (keys::OPTION_SHOW_CONNECTION_LOCATION, Kind::Builtin),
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
static APPLIED_SIGNATURE: Mutex<Option<String>> = Mutex::new(None);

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

const CONNECTION_CARD_KEYS: [&str; 3] = [
    keys::OPTION_SHOW_CONNECTION_IP,
    keys::OPTION_MASK_CONNECTION_IP,
    keys::OPTION_SHOW_CONNECTION_LOCATION,
];

pub(super) fn unsupported(key: &str) -> bool {
    (key == "windows-service-video-save-directory" && !cfg!(windows))
        || (!cfg!(feature = "flutter") && CONNECTION_CARD_KEYS.contains(&key))
}

#[cfg(feature = "flutter")]
pub(crate) fn connection_card_settings() -> String {
    if store::installed() {
        if let Err(error) = read_current() {
            hbb_common::log::trace!("Could not refresh connection card settings: {error}");
            return connection_card_values(None).to_string();
        }
    }
    connection_card_values(Some(&config::BUILTIN_SETTINGS.read().unwrap())).to_string()
}

#[cfg(any(feature = "flutter", test))]
fn connection_card_values(settings: Option<&HashMap<String, String>>) -> Value {
    let Some(settings) = settings else {
        // A failed policy read must not reveal a previously hidden address or location.
        return json!({"show-connection-ip": false, "show-connection-location": false});
    };
    let mut values = json!({});
    for key in CONNECTION_CARD_KEYS {
        match settings.get(key).map(String::as_str) {
            Some("Y") => values[key] = Value::Bool(true),
            Some("N") => values[key] = Value::Bool(false),
            _ => {}
        }
    }
    values
}

pub(crate) fn initialize() {
    static START: Once = Once::new();
    let _ = baseline();
    if store::installed() {
        START.call_once(|| {
            if let Err(error) = refresh(true) {
                hbb_common::log::trace!("Could not load managed settings: {error}");
            }
            // The service writes the machine record in a different process.
            #[cfg(feature = "flutter")]
            let mut watch_branding = super::delivery::branding::watcher();
            if let Err(error) = std::thread::Builder::new()
                .name("managed-policy".into())
                .spawn(move || loop {
                    std::thread::sleep(Duration::from_secs(5));
                    apply_current();
                    #[cfg(feature = "flutter")]
                    watch_branding();
                })
            {
                hbb_common::log::warn!("Could not watch managed settings: {error}");
            }
        });
    }
}

pub(crate) fn apply_current() {
    if let Err(error) = read_current() {
        hbb_common::log::trace!("Could not refresh managed settings: {error}");
    }
}

pub(super) fn read_current() -> ResultType<State> {
    refresh(false)
}

fn refresh(startup: bool) -> ResultType<State> {
    // Serialize the read as well as the update so a concurrent status request
    // cannot restore a snapshot superseded by the watcher.
    let mut applied = APPLIED_SIGNATURE.lock().unwrap();
    // A read or verification failure is not a signed release.
    let state = read_record()?;
    let (signature, snapshot) = match &state {
        State::Applied(_, record, snapshot) => {
            (Some(record.snapshot.signature.as_str()), Some(snapshot))
        }
        State::None | State::Pending(_) => (None, None),
    };
    if applied.as_deref().filter(|s| !s.is_empty()) == signature {
        return Ok(state);
    }
    let _network = (!startup).then(crate::ipc::CheckIfRestart::new);
    apply_snapshot_with_baseline(snapshot, baseline(), startup);
    // An empty signature marks local unenrollment. A process that previously
    // applied rules can still have their effective values in its UI cache.
    *applied = Some(signature.unwrap_or_default().to_owned());
    drop(applied);
    #[cfg(feature = "flutter")]
    if !startup {
        notify_settings();
    }
    Ok(state)
}

#[cfg(feature = "flutter")]
pub(crate) fn host_settings_changed(
    previous: &HashMap<String, String>,
    current: &HashMap<String, String>,
) -> bool {
    previous != current
        && ENTRIES.iter().any(|&(key, kind)| {
            kind == Kind::Settings && previous.get(key) != current.get(key)
        })
        && APPLIED_SIGNATURE.lock().unwrap().is_some()
}

#[cfg(feature = "flutter")]
pub(crate) fn notify_settings() {
    let _ = crate::flutter::push_global_event(
        crate::flutter::APP_TYPE_MAIN,
        r#"{"name":"managed-policy-changed"}"#.to_owned(),
    );
}

// Flutter uses absence for the stock client's built-in choice. With a
// managed default, absence inherits the rule instead.
pub(crate) fn ui_write_value(key: &str, value: String) -> String {
    if !value.is_empty() {
        return value;
    }
    let (defaults, shipped) = match kind(key) {
        Some(Kind::Settings) => (&*config::DEFAULT_SETTINGS, &baseline().default_settings),
        Some(Kind::Local) => (&*config::DEFAULT_LOCAL_SETTINGS, &baseline().default_local_settings),
        _ => return value,
    };
    if defaults.read().unwrap().get(key) == shipped.get(key) {
        return value;
    }
    match key {
        "access-mode" => "custom",
        "approve-mode" => "password-click",
        "whitelist" | "id-whitelist" => ",",
        "direct-server" => "N",
        _ if key.starts_with("enable-") => "Y",
        _ if key.starts_with("allow-") => "N",
        _ => return value,
    }.to_owned()
}

pub(crate) fn needs_host_refresh() -> bool {
    APPLIED_SIGNATURE.lock().unwrap().is_some()
}

pub(crate) fn refresh_writable_settings(options: &mut HashMap<String, String>) -> ResultType<()> {
    if !needs_host_refresh() {
        return Ok(());
    }
    // A just-released rule may still be in the UI's one-second IPC cache.
    let host = crate::ipc::try_get_options()?;
    for &(key, kind) in ENTRIES {
        if kind == Kind::Settings {
            set_or_restore(options, &host, key, None);
        }
    }
    Ok(())
}

// Bulk saves contain effective values. Purifying an enforced value, or a
// saved choice equal to a policy default, would delete the original choice.
pub(crate) fn preserved_settings<'a>(
    options: &HashMap<String, String>,
    preserved: &'a [&'a str],
) -> Cow<'a, [&'a str]> {
    let mut keys = Cow::Borrowed(preserved);
    let Some(base) = BASELINE.get() else {
        return keys;
    };
    if !store::installed() {
        return keys;
    }
    for &(key, kind) in ENTRIES {
        if kind != Kind::Settings || base.overwrite_settings.contains_key(key) {
            continue;
        }
        let enforced = config::OVERWRITE_SETTINGS.read().unwrap().contains_key(key);
        let default = config::DEFAULT_SETTINGS.read().unwrap().get(key).cloned();
        if enforced
            || (base.default_settings.get(key) != default.as_ref()
                && default.is_some()
                && options.get(key) == default.as_ref()
                && Config::get_explicit_option(key) == default)
        {
            keys.to_mut().push(key);
        }
    }
    keys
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

fn apply_snapshot_with_baseline(snapshot: Option<&Snapshot>, base: &BuildBaseline, startup: bool) {
    let active = snapshot.filter(|s| s.disposition == Disposition::Active);

    #[cfg(feature = "transport-v1")]
    let authority = config::authority::Mutation::custom();

    let mut overwrite_local = config::OVERWRITE_LOCAL_SETTINGS.write().unwrap();
    let mut default_local = config::DEFAULT_LOCAL_SETTINGS.write().unwrap();
    let mut overwrite_settings = config::OVERWRITE_SETTINGS.write().unwrap();
    let mut default_settings = config::DEFAULT_SETTINGS.write().unwrap();
    let mut builtin_settings = config::BUILTIN_SETTINGS.write().unwrap();
    let mut hard_settings = config::HARD_SETTINGS.write().unwrap();

    for &(key, entry_kind) in ENTRIES {
        if unsupported(key)
            || (!startup && base::managed_policy::effect(key) == Some("next-app-start"))
        {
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
                set_or_restore(
                    &mut default_settings,
                    &base.default_settings,
                    key,
                    default,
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
                set_or_restore(
                    &mut default_local,
                    &base.default_local_settings,
                    key,
                    default,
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

pub(crate) fn locked(key: &str) -> bool {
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

        apply_snapshot_with_baseline(Some(&snapshot), &base, true);

        assert_eq!(crate::get_builtin_option("hide-stop-service"), "Y");
        assert_eq!(crate::get_builtin_option("hide-tray"), "Y");
        assert_eq!(LocalConfig::get_option("hide-recording-button"), "Y");
        assert_eq!(Config::get_option("allow-hide-cm"), "Y");
        assert_eq!(Config::get_option("access-mode"), "view");
        assert!(config::is_disable_settings());
        assert!(config::is_incoming_only());

        // Revoking / clearing restores the baseline cleanly.
        apply_snapshot_with_baseline(None, &base, true);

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
    fn live_refresh_replaces_and_releases_rules_without_starting_a_new_listener() {
        let _test_guard = TEST_LOCK.lock().unwrap();
        let mut base = BuildBaseline::capture();
        let key = "allow-hide-cm";
        let original = base.default_settings.insert(key.into(), "N".into());
        let before = Config::get_option("direct-server");
        let snapshot = make_snapshot(
            vec![(key, json!(true))],
            vec![
                ("direct-server", json!(before != "Y")),
                ("hide-stop-service", json!(true)),
            ],
        );
        apply_snapshot_with_baseline(Some(&snapshot), &base, false);
        assert_eq!(Config::get_option(key), "Y");
        assert_eq!(Config::get_option("direct-server"), before);
        assert_eq!(crate::get_builtin_option("hide-stop-service"), "Y");

        let replacement = make_snapshot(vec![], vec![(key, json!(false))]);
        apply_snapshot_with_baseline(Some(&replacement), &base, false);
        assert_eq!(Config::get_option(key), "N");
        assert_ne!(crate::get_builtin_option("hide-stop-service"), "Y");
        apply_snapshot_with_baseline(None, &base, false);
        assert_eq!(Config::get_option(key), "N");
        set_or_restore(
            &mut config::DEFAULT_SETTINGS.write().unwrap(),
            &HashMap::new(),
            key,
            original,
        );
    }

    #[test]
    fn managed_defaults_allow_explicit_stock_choices() {
        let _test_guard = TEST_LOCK.lock().unwrap();
        let base = baseline();
        let defaults = make_snapshot(
            vec![
                ("allow-websocket", json!(true)),
                ("enable-lan-discovery", json!(false)),
                ("access-mode", json!("view")),
            ],
            vec![],
        );
        apply_snapshot_with_baseline(Some(&defaults), base, false);
        assert_eq!(ui_write_value("allow-websocket", String::new()), "N");
        assert_eq!(ui_write_value("enable-lan-discovery", String::new()), "Y");
        assert_eq!(ui_write_value("access-mode", String::new()), "custom");
        apply_snapshot_with_baseline(None, base, false);
        assert_eq!(ui_write_value("allow-websocket", String::new()), "");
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
        apply_snapshot_with_baseline(Some(&snapshot), &base, true);
        assert_eq!(crate::get_builtin_option("hide-stop-service"), "N");

        // Clean up test entry.
        config::BUILTIN_SETTINGS
            .write()
            .unwrap()
            .remove("hide-stop-service");
    }

    #[test]
    fn connection_card_reports_typed_defaults_and_enforcement_only_on_flutter() {
        let _test_guard = TEST_LOCK.lock().unwrap();
        let base = BuildBaseline::capture();
        let snapshot = make_snapshot(
            vec![(keys::OPTION_SHOW_CONNECTION_IP, json!(true))],
            vec![
                (keys::OPTION_MASK_CONNECTION_IP, json!(true)),
                (keys::OPTION_SHOW_CONNECTION_LOCATION, json!(false)),
            ],
        );
        apply_snapshot_with_baseline(Some(&snapshot), &base, false);
        let actual = connection_card_values(Some(&config::BUILTIN_SETTINGS.read().unwrap()));
        apply_snapshot_with_baseline(None, &base, false);
        if cfg!(feature = "flutter") {
            assert_eq!(
                actual,
                json!({"show-connection-ip": true, "mask-connection-ip": true,
                    "show-connection-location": false})
            );
        } else {
            assert_eq!(actual, json!({}));
        }
        assert_eq!(
            connection_card_values(None),
            json!({"show-connection-ip": false, "show-connection-location": false})
        );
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
        assert_eq!(ENTRIES.len(), 67);
    }
}
