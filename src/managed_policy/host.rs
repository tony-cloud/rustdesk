use super::{active_snapshot, backend, read_record, store, Denials, State};
use base::{
    config::keys::{self, OPTION_ALLOW_AUTO_DISCONNECT, OPTION_AUTO_DISCONNECT_TIMEOUT},
    managed_policy::{Disposition, EffectiveSource, Snapshot},
};
use hbb_common::{
    bail,
    config::{self, Config},
    ResultType,
};
use serde_json::{json, Value};
use std::collections::HashMap;

const KEYS: &[&str] = &[
    keys::OPTION_ENABLE_ABR,
    #[cfg(any(windows, target_os = "linux"))]
    keys::OPTION_ALLOW_REMOVE_WALLPAPER,
    keys::OPTION_KEEP_AWAKE_DURING_INCOMING_SESSIONS,
    OPTION_ALLOW_AUTO_DISCONNECT,
    OPTION_AUTO_DISCONNECT_TIMEOUT,
    keys::OPTION_ALLOW_AUTO_RECORD_INCOMING,
    #[cfg(windows)]
    keys::OPTION_ENABLE_DIRECTX_CAPTURE,
    #[cfg(all(target_os = "linux", feature = "flutter"))]
    keys::OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER,
    #[cfg(feature = "hwcodec")]
    keys::OPTION_ENABLE_HWCODEC,
];

pub(super) fn is_key(key: &str) -> bool {
    KEYS.contains(&key) || key == keys::OPTION_ALLOW_REMOVE_WALLPAPER
}

pub(super) fn unsupported(key: &str) -> bool {
    key == keys::OPTION_ALLOW_REMOVE_WALLPAPER && !cfg!(any(windows, target_os = "linux"))
}

fn current() -> Option<Snapshot> {
    store::installed()
        .then(active_snapshot)
        .flatten()
        .filter(|s| s.disposition == Disposition::Active)
}

#[derive(Clone, Copy)]
pub(crate) struct SessionRestrictions {
    pub(crate) one_way_clipboard: bool,
    pub(crate) one_way_file_transfer: bool,
    pub(crate) incoming_recording_veto: bool,
}

impl SessionRestrictions {
    pub(crate) fn admit() -> (Denials, Self) {
        let (denials, snapshot, unreadable) = if store::installed() {
            match super::overlay::read_current() {
                Ok(State::Applied(_, _, s)) => (Denials::from_snapshot(Some(&s)), Some(s), false),
                Ok(State::None | State::Pending(_)) => (Denials::default(), None, false),
                Err(_) => (Denials::from_snapshot(None), None, true),
            }
        } else {
            (Denials::default(), None, false)
        };
        let restrictions = Self::resolve(snapshot.as_ref(), unreadable, builtin_direction, fixed);
        (denials, restrictions)
    }

    pub(crate) fn resolve(
        snapshot: Option<&Snapshot>,
        unreadable: bool,
        builtin: impl Fn(&str) -> Option<bool>,
        fixed_option: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let snapshot = snapshot.filter(|s| s.disposition == Disposition::Active);
        let enforced = |key| snapshot.and_then(|s| s.enforced.get(key)?.value.as_bool());
        let one_way = |key| builtin(key).unwrap_or_else(|| enforced(key) == Some(true));
        let record = keys::OPTION_ALLOW_AUTO_RECORD_INCOMING;
        Self {
            one_way_clipboard: one_way(keys::OPTION_ONE_WAY_CLIPBOARD_REDIRECTION),
            one_way_file_transfer: one_way(keys::OPTION_ONE_WAY_FILE_TRANSFER),
            incoming_recording_veto: unreadable
                || (fixed_option(record).is_none() && enforced(record) == Some(false)),
        }
    }
}

fn builtin_direction(key: &str) -> Option<bool> {
    config::BUILTIN_SETTINGS
        .read()
        .unwrap()
        .get(key)
        .map(|value| value == "Y")
}

pub(super) fn direction_report(s: &Snapshot, key: &str) -> Option<(bool, EffectiveSource)> {
    if !matches!(
        key,
        keys::OPTION_ONE_WAY_CLIPBOARD_REDIRECTION | keys::OPTION_ONE_WAY_FILE_TRANSFER
    ) {
        return None;
    }
    if let Some(value) = builtin_direction(key) {
        return Some((value, EffectiveSource::Fixed));
    }
    s.enforced
        .get(key)?
        .value
        .as_bool()
        .map(|value| (value, EffectiveSource::PermissionCeiling))
}

pub(crate) fn manages_edits(key: &str) -> bool {
    if !is_key(key) || unsupported(key) {
        return false;
    }
    if backend::is_key(key) || key == keys::OPTION_ALLOW_AUTO_RECORD_INCOMING {
        return store::installed();
    }
    current().is_some()
}

fn installed_stored_keys() -> &'static [&'static str] {
    let index = KEYS
        .iter()
        .position(|key| *key == keys::OPTION_ALLOW_AUTO_RECORD_INCOMING)
        .unwrap_or(KEYS.len());
    &KEYS[index..]
}

pub(crate) fn stored_keys() -> &'static [&'static str] {
    let installed = store::installed();
    let disposition = match installed.then(super::overlay::read_current) {
        Some(Ok(State::Applied(_, _, snapshot))) => Some(snapshot.disposition),
        _ => None,
    };
    stored_keys_for_scope(installed, disposition)
}

fn stored_keys_for_scope(
    installed: bool,
    disposition: Option<Disposition>,
) -> &'static [&'static str] {
    if !installed {
        &[]
    } else if disposition == Some(Disposition::Active) {
        // An enrolled host still needs raw choices after a rule is removed.
        KEYS
    } else {
        installed_stored_keys()
    }
}

pub(crate) fn writable_options() -> HashMap<String, String> {
    let keys = stored_keys();
    if keys.is_empty() {
        Config::get_options()
    } else {
        Config::get_options_with_explicit_keys(keys)
    }
}

fn fixed(key: &str) -> Option<String> {
    config::OVERWRITE_SETTINGS.read().unwrap().get(key).cloned()
}

fn shipped(key: &str) -> String {
    config::DEFAULT_SETTINGS
        .read()
        .unwrap()
        .get(key)
        .cloned()
        .unwrap_or_default()
}

fn bool_string(value: bool) -> String {
    if value { "Y" } else { "N" }.to_owned()
}

fn minutes(value: &str) -> u64 {
    value
        .parse::<u64>()
        .ok()
        .filter(|v| *v > 0)
        .unwrap_or(10)
        .min(65535)
}

fn ordinary(
    s: &Snapshot,
    key: &str,
    fixed: Option<String>,
    explicit: Option<String>,
) -> (String, Option<EffectiveSource>) {
    let (value, source) = if let Some(v) = fixed {
        (v, EffectiveSource::Fixed)
    } else if let Some(v) = s.enforced.get(key) {
        (
            bool_string(v.value.as_bool().unwrap_or_default()),
            EffectiveSource::Enforced,
        )
    } else if let Some(v) = explicit {
        (v, EffectiveSource::Local)
    } else if let Some(v) = s.defaults.get(key) {
        (
            bool_string(v.value.as_bool().unwrap_or_default()),
            EffectiveSource::Default,
        )
    } else {
        return (shipped(key), None);
    };
    (value, Some(source))
}

fn timeout(
    s: &Snapshot,
    read: &impl Fn(&str) -> Option<String>,
    fixed: &impl Fn(&str) -> Option<String>,
) -> (u64, Option<EffectiveSource>) {
    let key = OPTION_AUTO_DISCONNECT_TIMEOUT;
    let fixed_timeout = fixed(key);
    let explicit = read(key);
    let local = fixed_timeout
        .as_ref()
        .map(|v| (minutes(v), Some(EffectiveSource::Fixed)))
        .or_else(|| {
            explicit
                .as_ref()
                .map(|v| (minutes(v), Some(EffectiveSource::Local)))
        });
    if let Some(maximum) = s.enforced.get(key).and_then(|v| v.value.as_u64()) {
        let enable = OPTION_ALLOW_AUTO_DISCONNECT;
        let enabled_without_policy = fixed(enable)
            .or_else(|| read(enable))
            .unwrap_or_else(|| shipped(enable))
            == "Y";
        let baseline = local.unwrap_or_else(|| (minutes(&shipped(key)), None));
        if (fixed_timeout.is_some() || enabled_without_policy) && baseline.0 <= maximum {
            return (baseline.0, baseline.1.or(Some(EffectiveSource::Local)));
        }
        return (maximum, Some(EffectiveSource::Enforced));
    }
    local
        .or_else(|| {
            s.defaults
                .get(key)
                .and_then(|v| v.value.as_u64())
                .map(|v| (v, Some(EffectiveSource::Default)))
        })
        .unwrap_or_else(|| (minutes(&shipped(key)), None))
}

fn idle_minutes(
    s: &Snapshot,
    read: &impl Fn(&str) -> Option<String>,
    fixed: &impl Fn(&str) -> Option<String>,
) -> Option<u64> {
    let enable = OPTION_ALLOW_AUTO_DISCONNECT;
    let (enabled, _) = ordinary(s, enable, fixed(enable), read(enable));
    (enabled == "Y").then(|| timeout(s, read, fixed).0)
}

pub(crate) fn policy_idle_minutes() -> Option<Option<u64>> {
    let s = current()?;
    if !s.enforced.contains_key(OPTION_ALLOW_AUTO_DISCONNECT)
        && !s.enforced.contains_key(OPTION_AUTO_DISCONNECT_TIMEOUT)
        && !s.defaults.contains_key(OPTION_AUTO_DISCONNECT_TIMEOUT)
    {
        return None;
    }
    Some(idle_minutes(&s, &Config::get_explicit_option, &fixed))
}

#[cfg(all(feature = "transport-v1", target_os = "macos"))]
pub(crate) fn desktop_idle_minutes(
    snapshot: Option<&Snapshot>,
    read: impl Fn(&str) -> Option<String>,
    fixed: impl Fn(&str) -> Option<String>,
    shipped: impl Fn(&str) -> String,
) -> Option<u64> {
    let allow = OPTION_ALLOW_AUTO_DISCONNECT;
    let period = OPTION_AUTO_DISCONNECT_TIMEOUT;
    let fixed_allow = fixed(allow);
    let local_allow = read(allow);
    let shipped_allow = shipped(allow);
    let local_enabled = fixed_allow.as_deref().or(local_allow.as_deref())
        .unwrap_or(&shipped_allow) == "Y";
    let Some(policy) = snapshot.filter(|policy| {
        policy.enforced.contains_key(allow)
            || policy.enforced.contains_key(period)
            || policy.defaults.contains_key(period)
    }) else {
        return local_enabled.then(|| {
            fixed(period).or_else(|| read(period)).unwrap_or_else(|| shipped(period))
                .parse::<u64>().ok().filter(|minutes| *minutes != 0).unwrap_or(10)
        });
    };
    let enabled = fixed_allow.map(|value| value == "Y")
        .or_else(|| policy.enforced.get(allow).map(|rule| rule.value.as_bool().unwrap_or_default()))
        .or_else(|| local_allow.map(|value| value == "Y"))
        .or_else(|| policy.defaults.get(allow).map(|rule| rule.value.as_bool().unwrap_or_default()))
        .unwrap_or(shipped_allow == "Y");
    if !enabled {
        return None;
    }

    let fixed_period = fixed(period);
    let local = fixed_period.clone().or_else(|| read(period)).as_deref().map(minutes);
    let shipped = minutes(&shipped(period));
    if let Some(maximum) = policy.enforced.get(period).and_then(|rule| rule.value.as_u64()) {
        let baseline = local.unwrap_or(shipped);
        return Some(if (fixed_period.is_some() || local_enabled) && baseline <= maximum {
            baseline
        } else {
            maximum
        });
    }
    Some(local.or_else(|| policy.defaults.get(period).and_then(|rule| rule.value.as_u64()))
        .unwrap_or(shipped))
}

pub(crate) fn bool_option(key: &str) -> bool {
    if let Some(s) = current() {
        if s.defaults.contains_key(key) || s.enforced.contains_key(key) {
            let (v, _) = ordinary(&s, key, fixed(key), Config::get_explicit_option(key));
            return config::option2bool(key, &v);
        }
    }
    Config::get_bool_option(key)
}

pub(crate) fn ui_value(key: &str, read: impl Fn(&str) -> Option<String>) -> Option<String> {
    if !is_key(key) || unsupported(key) {
        return None;
    }
    if key == keys::OPTION_ALLOW_AUTO_RECORD_INCOMING && store::installed() {
        return Some(match read_record() {
            Ok(State::Applied(_, _, s)) => ordinary(&s, key, fixed(key), read(key)).0,
            Ok(State::None | State::Pending(_)) => fixed(key)
                .or_else(|| read(key))
                .unwrap_or_else(|| shipped(key)),
            Err(_) => "N".into(),
        });
    }
    if backend::is_key(key) {
        if !store::installed() {
            return None;
        }
        if backend::controller_config2_key(key) && backend::config2_rule_applies(key) {
            if let Some(value) = backend::host_ui_value(key, || Config::get_explicit_option(key)) {
                return Some(value);
            }
            return Some(Config::get_option(key));
        }
        if let Some(value) = backend::host_ui_value(key, || read(key)) {
            return Some(value);
        }
        return Some(
            fixed(key)
                .or_else(|| read(key))
                .unwrap_or_else(|| shipped(key)),
        );
    }
    let s = current()?;
    if key == OPTION_AUTO_DISCONNECT_TIMEOUT {
        if s.enforced.contains_key(key) || s.defaults.contains_key(key) {
            return Some(timeout(&s, &read, &fixed).0.to_string());
        }
        return Some(
            fixed(key)
                .or_else(|| read(key))
                .unwrap_or_else(|| shipped(key)),
        );
    }
    Some(ordinary(&s, key, fixed(key), read(key)).0)
}

pub(super) fn locked(key: &str) -> bool {
    if key == keys::OPTION_ALLOW_AUTO_RECORD_INCOMING && store::installed() {
        return fixed(key).is_some()
            || match read_record() {
                Ok(State::Applied(_, _, s)) => s.enforced.contains_key(key),
                Ok(State::None | State::Pending(_)) => false,
                Err(_) => true,
            };
    }
    is_key(key)
        && !unsupported(key)
        && (backend::startup_locked(key) || current().is_some_and(|s| s.enforced.contains_key(key)))
}

pub(crate) fn ui_write_value(key: &str, value: String) -> String {
    if key == OPTION_AUTO_DISCONNECT_TIMEOUT {
        return value;
    }
    // The settings controls can send an empty string for their shipped boolean.
    bool_string(config::option2bool(key, &value))
}

pub(crate) fn write_local(key: &str, value: String) -> ResultType<Option<String>> {
    if !is_key(key) || unsupported(key) {
        bail!("Managed host setting is unavailable");
    }
    if key == keys::OPTION_ALLOW_AUTO_RECORD_INCOMING && store::installed() {
        if fixed(key).is_some()
            || matches!(read_record()?, State::Applied(_, _, s) if s.enforced.contains_key(key))
        {
            bail!("Managed host setting is locked");
        }
        Config::write_explicit_option_leaf(key, (!value.is_empty()).then_some(value.as_str()))?;
        return Ok(Config::get_explicit_option(key));
    }
    let snapshot = current();
    if snapshot.is_none() && !(backend::is_key(key) && store::installed()) {
        bail!("Managed host setting is unavailable");
    }
    if backend::startup_locked(key)
        || snapshot.as_ref().is_some_and(|s| s.enforced.contains_key(key))
        || fixed(key).is_some()
    {
        bail!("Managed host setting is locked");
    }
    if backend::is_key(key) {
        Config::write_explicit_option_leaf(key, (!value.is_empty()).then_some(value.as_str()))?;
    } else {
        Config::set_explicit_option(key, (!value.is_empty()).then_some(value), KEYS)?;
    }
    Ok(Config::get_explicit_option(key))
}

pub(super) fn delivery_source(s: &Snapshot, key: &str) -> Option<EffectiveSource> {
    if key == OPTION_AUTO_DISCONNECT_TIMEOUT {
        if fixed(OPTION_ALLOW_AUTO_DISCONNECT).is_some_and(|v| v != "Y") {
            return Some(EffectiveSource::Fixed);
        }
    } else if let Some(value) = fixed(key) {
        return Some(if key == keys::OPTION_ALLOW_AUTO_RECORD_INCOMING && value == "Y" {
            EffectiveSource::SessionDependent
        } else {
            EffectiveSource::Fixed
        });
    } else if s.enforced.contains_key(key) {
        return Some(EffectiveSource::Enforced);
    }
    cfg!(windows).then_some(EffectiveSource::SessionDependent)
}

pub(super) fn report(
    s: &Snapshot,
    key: &str,
    raw: &HashMap<String, String>,
) -> (Value, EffectiveSource) {
    if key == OPTION_AUTO_DISCONNECT_TIMEOUT {
        let read = |key: &str| raw.get(key).cloned();
        let enable = OPTION_ALLOW_AUTO_DISCONNECT;
        let (enabled, source) = ordinary(s, enable, fixed(enable), read(enable));
        if enabled != "Y" {
            return (
                Value::Null,
                source.unwrap_or(EffectiveSource::SessionDependent),
            );
        }
        let (v, source) = timeout(s, &read, &fixed);
        return (
            json!(v),
            source.unwrap_or(EffectiveSource::SessionDependent),
        );
    }
    let (v, source) = ordinary(s, key, fixed(key), raw.get(key).cloned());
    if key == keys::OPTION_ALLOW_AUTO_RECORD_INCOMING && v == "Y" {
        return (Value::Null, EffectiveSource::SessionDependent);
    }
    (
        json!(config::option2bool(key, &v)),
        source.unwrap_or(EffectiveSource::SessionDependent),
    )
}

pub(super) fn status_report(
    s: &Snapshot,
    key: &str,
    options: Option<&HashMap<String, String>>,
) -> (Value, EffectiveSource) {
    if let Some(raw) = options {
        return report(s, key, raw);
    }
    if matches!(
        delivery_source(s, key),
        Some(EffectiveSource::Fixed | EffectiveSource::Enforced)
    ) {
        return report(s, key, &HashMap::new());
    }
    (Value::Null, EffectiveSource::SessionDependent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::managed_policy::Signed;

    #[test]
    fn installed_recording_and_backend_choices_survive_revocation_and_offline_unenrollment() {
        for disposition in [Some(Disposition::Revoked), None] {
            assert_eq!(
                stored_keys_for_scope(true, disposition),
                installed_stored_keys()
            );
            assert!(stored_keys_for_scope(true, disposition)
                .contains(&keys::OPTION_ALLOW_AUTO_RECORD_INCOMING));
            assert!(!stored_keys_for_scope(true, disposition).contains(&keys::OPTION_ENABLE_ABR));
        }
        assert_eq!(stored_keys_for_scope(true, Some(Disposition::Active)), KEYS);
        assert!(stored_keys_for_scope(false, None).is_empty());
    }

    fn signed_snapshot() -> Snapshot {
        let fixture: Value =
            serde_json::from_str(include_str!("../../libs/base/policy/wire-v1.json")).unwrap();
        let signed: Signed = serde_json::from_value(fixture["snapshot"].clone()).unwrap();
        let field = |name: &str| fixture[name].as_str().unwrap();
        signed
            .verify_snapshot(
                field("policy_public_key"),
                field("authority"),
                field("device_guid"),
                field("enrollment_id"),
                "linux",
            )
            .unwrap()
    }

    #[test]
    fn directional_restrictions_and_recording_veto_follow_the_admitted_snapshot() {
        let mut s = signed_snapshot();
        let mut restriction = s.enforced[keys::OPTION_KEEP_AWAKE_DURING_INCOMING_SESSIONS].clone();
        let clipboard = keys::OPTION_ONE_WAY_CLIPBOARD_REDIRECTION;
        let files = keys::OPTION_ONE_WAY_FILE_TRANSFER;
        let recording = keys::OPTION_ALLOW_AUTO_RECORD_INCOMING;
        s.enforced.clear();
        restriction.value = json!(true);
        s.enforced.insert(clipboard.into(), restriction.clone());
        s.enforced.insert(files.into(), restriction.clone());
        restriction.value = json!(false);
        s.enforced.insert(recording.into(), restriction);

        let admitted = SessionRestrictions::resolve(Some(&s), false, |_| None, |_| None);
        assert!(admitted.one_way_clipboard);
        assert!(admitted.one_way_file_transfer);
        assert!(admitted.incoming_recording_veto);
        let denials = Denials::from_snapshot(Some(&s));
        assert!(!denials.blocks_switch("clipboard"));
        assert!(!denials.blocks_switch("file"));

        let fixed = |_: &str| Some("Y".to_owned());
        let fixed_off = |_: &str| Some(false);
        let with_fixed = SessionRestrictions::resolve(Some(&s), false, fixed_off, fixed);
        assert!(!with_fixed.one_way_clipboard);
        assert!(!with_fixed.one_way_file_transfer);
        assert!(!with_fixed.incoming_recording_veto);
        assert!(SessionRestrictions::resolve(None, true, fixed_off, fixed).incoming_recording_veto);

        s.enforced.clear();
        let next = SessionRestrictions::resolve(Some(&s), false, |_| None, |_| None);
        assert!(!next.one_way_clipboard);
        assert!(!next.one_way_file_transfer);
        assert!(!next.incoming_recording_veto);
    }

    #[test]
    fn managed_host_options_distinguish_absent_explicit_and_fixed_values() {
        use EffectiveSource::*;
        let mut s = signed_snapshot();
        let key = keys::OPTION_ENABLE_ABR;
        assert_eq!(ordinary(&s, key, None, None), ("N".into(), Some(Default)));
        assert_eq!(
            ordinary(&s, key, None, Some("Y".into())),
            ("Y".into(), Some(Local))
        );
        s.enforced
            .insert(key.into(), s.defaults.remove(key).unwrap());
        assert_eq!(
            ordinary(&s, key, None, Some("Y".into())),
            ("N".into(), Some(Enforced))
        );
        assert_eq!(
            ordinary(&s, key, Some("Y".into()), Some("N".into())),
            ("Y".into(), Some(Fixed))
        );
        s.enforced.remove(key);
        assert_eq!(
            ordinary(&s, key, None, Some("Y".into())),
            ("Y".into(), Some(Local))
        );
    }

    #[test]
    fn managed_host_checkbox_default_encoding_saves_an_explicit_choice() {
        let s = signed_snapshot();
        for (key, explicit) in [
            (keys::OPTION_ENABLE_ABR, "Y"),
            (keys::OPTION_ALLOW_REMOVE_WALLPAPER, "N"),
        ] {
            // Both settings UIs send empty when the user picks this option's shipped value.
            let value = ui_write_value(key, String::new());
            assert_eq!(value, explicit);
            assert_eq!(
                ordinary(&s, key, None, Some(value)),
                (explicit.into(), Some(EffectiveSource::Local))
            );
        }
        assert!(ui_write_value(OPTION_AUTO_DISCONNECT_TIMEOUT, String::new()).is_empty());
    }

    #[test]
    fn managed_host_status_prefers_the_active_profile_and_reports_missing_observations() {
        use EffectiveSource::*;
        let s = signed_snapshot();
        let abr = keys::OPTION_ENABLE_ABR;
        let active = HashMap::from([(abr.into(), "Y".into())]);
        assert_eq!(status_report(&s, abr, Some(&active)), (json!(true), Local));
        assert_eq!(
            status_report(&s, abr, None),
            (Value::Null, SessionDependent)
        );
        let awake = keys::OPTION_KEEP_AWAKE_DURING_INCOMING_SESSIONS;
        assert_eq!(status_report(&s, awake, None), (json!(false), Enforced));
    }

    #[test]
    fn managed_idle_disconnect_uses_the_ceiling_at_admission() {
        let mut s = signed_snapshot();
        let allow = OPTION_ALLOW_AUTO_DISCONNECT;
        let period = OPTION_AUTO_DISCONNECT_TIMEOUT;
        let absent = |_: &str| None;
        let local = |key: &str| (key == allow).then(|| "Y".into());
        let shorter = |key: &str| Some(if key == allow { "Y" } else { "3" }.into());
        let disabled = |key: &str| Some(if key == allow { "N" } else { "3" }.into());
        let fixed_disabled = |key: &str| (key == allow).then(|| "N".into());
        assert_eq!(idle_minutes(&s, &absent, &absent), Some(7));
        assert_eq!(idle_minutes(&s, &disabled, &absent), Some(7));
        assert_eq!(idle_minutes(&s, &shorter, &absent), Some(3));
        assert_eq!(idle_minutes(&s, &absent, &shorter), Some(3));
        assert_eq!(idle_minutes(&s, &shorter, &fixed_disabled), None);
        s.enforced.get_mut(period).unwrap().value = json!(15);
        assert_eq!(idle_minutes(&s, &local, &absent), Some(10));
        s.defaults
            .insert(period.into(), s.enforced.remove(period).unwrap());
        s.enforced.remove(allow);
        assert_eq!(idle_minutes(&s, &absent, &absent), None);
        assert_eq!(idle_minutes(&s, &local, &absent), Some(15));
        s.defaults.remove(period);
        assert_eq!(idle_minutes(&s, &local, &absent), Some(10));
        assert_eq!(idle_minutes(&s, &shorter, &absent), Some(3));
    }
}
