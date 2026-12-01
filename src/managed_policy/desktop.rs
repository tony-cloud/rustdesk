use super::{active_snapshot, store};
use base::{
    config::keys,
    managed_policy::{EffectiveSource, Snapshot},
};
use hbb_common::{
    config::{self, LocalConfig},
    log,
};
use serde_json::{json, Value};
use std::sync::OnceLock;

pub(super) fn is_key(key: &str) -> bool {
    is_flutter_map_key(key)
        || matches!(
            key,
            keys::OPTION_THEME
                | keys::OPTION_LANGUAGE
                | keys::OPTION_MAIN_WINDOW_ALWAYS_ON_TOP
                | keys::OPTION_RELAY_FALLBACK_DELAY
        )
        || is_transport(key)
}

fn is_flutter_map_key(key: &str) -> bool {
    matches!(
        key,
        keys::OPTION_FLUTTER_PEER_CARD_UI_TYLE | keys::OPTION_FLUTTER_PEER_SORTING
    )
}

fn is_transport(key: &str) -> bool {
    matches!(
        key,
        keys::OPTION_ENABLE_TCP_PUNCH
            | keys::OPTION_ENABLE_UDP_PUNCH
            | keys::OPTION_ENABLE_IPV6_PUNCH
            | keys::OPTION_ENABLE_WEBRTC
    )
}

pub(super) fn unsupported(key: &str) -> bool {
    match key {
        keys::OPTION_THEME
        | keys::OPTION_LANGUAGE
        | keys::OPTION_FLUTTER_PEER_CARD_UI_TYLE
        | keys::OPTION_FLUTTER_PEER_SORTING => !cfg!(feature = "flutter"),
        keys::OPTION_MAIN_WINDOW_ALWAYS_ON_TOP => !cfg!(all(windows, feature = "flutter")),
        _ => false,
    }
}

fn fixed(key: &str) -> Option<String> {
    if key == keys::OPTION_MAIN_WINDOW_ALWAYS_ON_TOP {
        config::BUILTIN_SETTINGS.read().unwrap().get(key).cloned()
    } else {
        config::OVERWRITE_LOCAL_SETTINGS
            .read()
            .unwrap()
            .get(key)
            .cloned()
    }
}

fn explicit(key: &str) -> Option<String> {
    if is_flutter_map_key(key) {
        LocalConfig::get_explicit_flutter_option(key)
    } else {
        LocalConfig::get_explicit_option(key)
    }
}

fn option_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "Y".into(),
        Value::Bool(false) => "N".into(),
        v => v.to_string(),
    }
}

fn resolve(
    snapshot: &Snapshot,
    key: &str,
    fixed: Option<String>,
    explicit: impl FnOnce() -> Option<String>,
) -> Option<(String, EffectiveSource)> {
    if !snapshot.enforced.contains_key(key) && !snapshot.defaults.contains_key(key) {
        return None;
    }
    if let Some(v) = fixed {
        Some((v, EffectiveSource::Fixed))
    } else if let Some(setting) = snapshot.enforced.get(key) {
        Some((option_string(&setting.value), EffectiveSource::Enforced))
    } else if let Some(v) = explicit() {
        Some((v, EffectiveSource::Local))
    } else {
        let setting = snapshot.defaults.get(key)?;
        Some((option_string(&setting.value), EffectiveSource::Default))
    }
}

fn with_policy<T>(key: &str, f: impl FnOnce(&Snapshot) -> Option<T>) -> Option<T> {
    if unsupported(key) {
        return None;
    }
    if key == keys::OPTION_LANGUAGE {
        // Translation runs for each label. Use the verified startup policy and resolve local edits in memory.
        static LANGUAGE_POLICY: OnceLock<Option<Snapshot>> = OnceLock::new();
        return LANGUAGE_POLICY
            .get_or_init(|| store::installed().then(active_snapshot).flatten())
            .as_ref()
            .and_then(f);
    }
    if !store::installed() {
        return None;
    }
    active_snapshot().as_ref().and_then(f)
}

fn value(key: &str) -> Option<String> {
    with_policy(key, |snapshot| {
        resolve(snapshot, key, fixed(key), || {
            if key == keys::OPTION_LANGUAGE {
                LocalConfig::get_cached_explicit_option(key)
            } else {
                explicit(key)
            }
        })
        .map(|(v, _)| v)
    })
}

#[cfg(feature = "flutter")]
pub(crate) fn language() -> String {
    let key = keys::OPTION_LANGUAGE;
    local_value(key).unwrap_or_else(|| LocalConfig::get_option(key))
}

fn cjk_platform_override(value: &str) -> bool {
    crate::lang::cjk_ui_unavailable() && crate::lang::is_cjk_lang(value)
}

fn native_language(value: &str) -> &str {
    if cjk_platform_override(value) {
        return "en";
    }
    match value {
        "pt" | "br" => "pt-br",
        "default" => "",
        _ => value,
    }
}

pub(crate) fn refresh_language() -> bool {
    if !cfg!(feature = "flutter") || !store::installed() {
        return false;
    }
    hbb_common::allow_err!(LocalConfig::reload_explicit_option(keys::OPTION_LANGUAGE));
    true
}

pub(crate) fn local_value(key: &str) -> Option<String> {
    if !is_key(key) || is_flutter_map_key(key) {
        return None;
    }
    if key == keys::OPTION_MAIN_WINDOW_ALWAYS_ON_TOP {
        return Some(fixed(key).unwrap_or_else(|| {
            if unsupported(key) || !store::installed() {
                String::new()
            } else {
                value(key).unwrap_or_else(|| LocalConfig::get_option(key))
            }
        }));
    }
    if key == keys::OPTION_LANGUAGE {
        return value(key).map(|v| native_language(&v).to_owned());
    }
    value(key)
}

#[cfg(feature = "flutter")]
pub(crate) fn flutter_value(key: &str) -> Option<String> {
    if !is_flutter_map_key(key) {
        return None;
    }
    let managed = value(key);
    if key == keys::OPTION_FLUTTER_PEER_SORTING && store::installed() {
        // Keep a missing sort key missing so a later policy default can take effect.
        let sort = managed.unwrap_or_else(|| LocalConfig::get_flutter_option(key));
        let valid = base::managed_policy::allowed_values(key).is_some_and(|options| {
            options
                .iter()
                .any(|value| value.as_str() == Some(sort.as_str()))
        });
        return Some(if valid { sort } else { "Remote ID".into() });
    }
    managed
}

pub(super) fn locked(key: &str) -> bool {
    if !is_key(key) || unsupported(key) {
        return false;
    }
    if fixed(key).is_some() {
        return true;
    }
    with_policy(key, |s| Some(s.enforced.contains_key(key))).unwrap_or(false)
}

#[cfg(feature = "flutter")]
pub(crate) fn flutter_write_locked(key: &str) -> bool {
    is_flutter_map_key(key) && locked(key)
}

pub(super) fn write_local(key: &str, value: &str) -> bool {
    if !is_key(key) || is_flutter_map_key(key) || unsupported(key) || !store::installed() {
        return false;
    }
    if locked(key) {
        return true;
    }
    let value = match (key, value) {
        (keys::OPTION_THEME, "") => "system",
        (keys::OPTION_LANGUAGE, "default") => "",
        _ => value,
    };
    hbb_common::allow_err!(LocalConfig::set_explicit_option(
        key.to_owned(),
        value.to_owned()
    ));
    true
}

pub(crate) fn tcp_backstop_blocked() -> bool {
    let key = keys::OPTION_ENABLE_TCP_PUNCH;
    with_policy(key, |s| {
        Some(blocks_tcp_backstop(s, fixed(key), || explicit(key)))
    })
    .unwrap_or(false)
}

fn blocks_tcp_backstop(
    s: &Snapshot,
    fixed: Option<String>,
    explicit: impl FnOnce() -> Option<String>,
) -> bool {
    let key = keys::OPTION_ENABLE_TCP_PUNCH;
    s.enforced
        .get(key)
        .or_else(|| s.defaults.get(key))
        .is_some_and(|setting| setting.value.as_bool() == Some(false))
        && resolve(s, key, fixed, explicit).is_some_and(|(v, source)| {
            source != EffectiveSource::Local && !config::option2bool(key, &v)
        })
}

fn reported_source(key: &str, value: &str, source: EffectiveSource) -> EffectiveSource {
    if source == EffectiveSource::Fixed
        || (key == keys::OPTION_LANGUAGE && cjk_platform_override(value))
    {
        return EffectiveSource::Fixed;
    }
    if (is_transport(key) && config::option2bool(key, value))
        || key == keys::OPTION_RELAY_FALLBACK_DELAY
    {
        return EffectiveSource::SessionDependent;
    }
    source
}

pub(super) fn delivery_source(s: &Snapshot, key: &str, platform: &str) -> Option<EffectiveSource> {
    if fixed(key).is_some() {
        return Some(EffectiveSource::Fixed);
    }
    if let Some(setting) = s.enforced.get(key) {
        return Some(reported_source(
            key,
            &option_string(&setting.value),
            EffectiveSource::Enforced,
        ));
    }
    (platform == "windows" && s.defaults.contains_key(key))
        .then_some(EffectiveSource::SessionDependent)
}

pub(super) fn report(s: &Snapshot, key: &str) -> Option<(Value, EffectiveSource)> {
    let (value, source) = resolve(s, key, fixed(key), || explicit(key))?;
    let source = reported_source(key, &value, source);
    let effective = if is_transport(key) {
        json!(config::option2bool(key, &value))
    } else if key == keys::OPTION_MAIN_WINDOW_ALWAYS_ON_TOP {
        json!(value == "Y")
    } else if key == keys::OPTION_LANGUAGE {
        let language = native_language(&value);
        json!(if language.is_empty() { "default" } else { language })
    } else if key == keys::OPTION_RELAY_FALLBACK_DELAY {
        json!(reported_relay_delay_seconds(&value))
    } else {
        json!(value)
    };
    Some((effective, source))
}

fn reported_relay_delay_seconds(value: &str) -> f64 {
    value
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(2.5)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Snapshot {
        let fixture: Value =
            serde_json::from_str(include_str!("../../libs/base/policy/wire-v1.json")).unwrap();
        let signed: base::managed_policy::Signed =
            serde_json::from_value(fixture["snapshot"].clone()).unwrap();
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
    fn managed_desktop_defaults_preserve_explicit_system_preferences_and_status_sort() {
        let mut s = snapshot();
        for (key, configured, raw) in [
            (keys::OPTION_THEME, "dark", "system"),
            (keys::OPTION_LANGUAGE, "en", ""),
            (keys::OPTION_FLUTTER_PEER_SORTING, "Remote ID", "Status"),
        ] {
            let setting = s.defaults.get_mut(key).unwrap();
            setting.value = configured.into();
            assert_eq!(
                resolve(&s, key, None, || None),
                Some((configured.into(), EffectiveSource::Default))
            );
            assert_eq!(
                resolve(&s, key, None, || Some(raw.into())),
                Some((raw.into(), EffectiveSource::Local))
            );
            s.enforced.insert(key.into(), s.defaults[key].clone());
            assert_eq!(
                resolve(&s, key, None, || Some(raw.into())),
                Some((configured.into(), EffectiveSource::Enforced))
            );
            s.enforced.remove(key);
            s.defaults.remove(key);
            assert_eq!(resolve(&s, key, None, || Some(raw.into())), None);
        }
    }

    #[test]
    fn managed_tcp_disable_skips_the_backstop_and_fixed_transport_wins() {
        let mut s = snapshot();
        let key = keys::OPTION_ENABLE_TCP_PUNCH;
        assert!(blocks_tcp_backstop(&s, None, || Some("Y".into())));
        assert!(!blocks_tcp_backstop(&s, Some("Y".into()), || None));
        s.defaults
            .insert(key.into(), s.enforced.remove(key).unwrap());
        assert!(blocks_tcp_backstop(&s, None, || None));
        assert!(!blocks_tcp_backstop(&s, None, || Some("N".into())));
        assert!(blocks_tcp_backstop(&s, Some("N".into()), || Some(
            "Y".into()
        )));
        s.defaults.get_mut(key).unwrap().value = true.into();
        assert!(!blocks_tcp_backstop(&s, Some("N".into()), || None));
        s.defaults.remove(key);
        assert!(!blocks_tcp_backstop(&s, Some("N".into()), || None));
    }

    #[test]
    fn managed_windows_delivery_reports_profile_dependent_defaults() {
        let mut s = snapshot();
        let key = keys::OPTION_THEME;
        assert_eq!(
            delivery_source(&s, key, "windows"),
            Some(EffectiveSource::SessionDependent)
        );
        assert_eq!(delivery_source(&s, key, "linux"), None);
        s.enforced.insert(key.into(), s.defaults.remove(key).unwrap());
        assert_eq!(
            delivery_source(&s, key, "windows"),
            Some(EffectiveSource::Enforced)
        );
    }

    #[test]
    fn managed_relay_delay_report_trims_a_raw_preference() {
        assert_eq!(reported_relay_delay_seconds(" \t1.3 "), 1.3);
    }

    #[test]
    fn managed_language_catalog_matches_the_compiled_language_ids() {
        let options = base::managed_policy::allowed_values(keys::OPTION_LANGUAGE).unwrap();
        let expected: Vec<_> = std::iter::once("default")
            .chain(crate::lang::LANGS.iter().map(|(id, _)| *id))
            .collect();
        assert_eq!(
            options
                .iter()
                .map(Value::as_str)
                .collect::<Option<Vec<_>>>()
                .unwrap(),
            expected
        );
    }
}
