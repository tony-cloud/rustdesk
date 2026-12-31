use base::{
    config::keys,
    managed_policy::{Disposition, EffectiveSource, Signed, Snapshot},
};
use hbb_common::{
    anyhow::{ensure, Context},
    config::{self, LocalConfig},
    log,
    rendezvous_proto::{control_permissions::Permission, ControlPermissions},
    ResultType,
};
use serde_derive::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(crate) mod backend;
pub(crate) mod delivery;
pub(crate) mod desktop;
#[cfg(all(feature = "transport-v1", target_os = "macos"))]
pub(crate) mod desktop_source;
pub(crate) mod display;
mod fleet;
pub(crate) mod host;
pub(crate) mod image;
pub(crate) mod local_ui;
pub(crate) mod overlay;
mod store;
#[cfg(windows)]
pub(crate) use store::installation_disabled;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    // Distinguishes local approvals even if a recovered ticket returns the same server enrollment.
    local_enrollment: String,
    authority: String,
    device_guid: String,
    enrollment_id: String,
    public_key: String,
    device_public_key: String,
    snapshot: Signed,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_password: Option<Signed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    password_v2: Option<Signed>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    password_v2_pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fleet_password: Option<delivery::device_password::FleetPassword>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    device_password_disabled: bool,
    last_sync: u64,
    #[serde(default)]
    last_restarted_nonce: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<delivery::recovery::Ticket>,
}

impl Record {
    fn verify(&self) -> ResultType<Snapshot> {
        ensure!(
            self.device_guid == delivery::device_guid()?,
            "policy belongs to another machine"
        );
        self.verify_binding()
    }

    fn verify_binding(&self) -> ResultType<Snapshot> {
        self.snapshot.verify_stored_snapshot(
            &self.public_key,
            &self.authority,
            &self.device_guid,
            &self.enrollment_id,
            std::env::consts::OS,
        )
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    attempt: String,
    authority: String,
}

enum State {
    None,
    Pending(Pending),
    Applied(Vec<u8>, Record, Snapshot),
}

fn read_record() -> ResultType<State> {
    let Some(bytes) = store::read()? else {
        return Ok(State::None);
    };
    if let Ok(pending) = serde_json::from_slice(&bytes) {
        return Ok(State::Pending(pending));
    }
    let record: Record = serde_json::from_slice(&bytes).context("invalid enrollment record")?;
    let snapshot = record.verify()?;
    Ok(State::Applied(bytes, record, snapshot))
}

const HOST: &[(&str, &str, Permission)] = &[
    ("enable-keyboard", "keyboard", Permission::keyboard),
    ("enable-clipboard", "clipboard", Permission::clipboard),
    ("enable-file-transfer", "file", Permission::file),
    ("enable-audio", "audio", Permission::audio),
    ("enable-camera", "camera", Permission::camera),
    ("enable-terminal", "terminal", Permission::terminal),
    ("enable-tunnel", "tunnel", Permission::tunnel),
    ("enable-remote-restart", "restart", Permission::restart),
    ("enable-record-session", "recording", Permission::recording),
    ("enable-block-input", "block_input", Permission::block_input),
    (
        "enable-remote-printer",
        "remote_printer",
        Permission::remote_printer,
    ),
    (
        "enable-privacy-mode",
        "privacy_mode",
        Permission::privacy_mode,
    ),
];

fn is_ui_key(key: &str) -> bool {
    matches!(
        key,
        "enable-confirm-closing-tabs"
            | "enable-open-new-connections-in-tabs"
            | "keep-awake-during-outgoing-sessions"
            | "disable-discovery-panel"
            | "disable-group-panel"
    ) || (cfg!(feature = "flutter") && is_address_book_key(key))
}

fn is_address_book_key(key: &str) -> bool {
    matches!(
        key,
        keys::OPTION_SYNC_AB_TAGS | keys::OPTION_FILTER_AB_BY_INTERSECTION
    )
}

fn is_profile_key(key: &str) -> bool {
    is_ui_key(key)
        || (cfg!(feature = "flutter") && key == display::MONITOR_TOOLBAR)
        || (desktop::is_key(key) && !desktop::unsupported(key))
}

fn host_profile_source(s: &Snapshot, key: &str) -> bool {
    host::is_key(key)
        && !backend::is_key(key)
        && !host::unsupported(key)
        && (s.defaults.contains_key(key) || s.enforced.contains_key(key))
        && host::delivery_source(s, key).is_none()
}

fn backend_profile_source(s: &Snapshot, key: &str) -> bool {
    backend::is_key(key)
        && !backend::unsupported(key)
        && s.defaults.contains_key(key)
        && backend::delivery_source(s, key).is_none()
}

fn unsupported_on_build(key: &str) -> bool {
    backend::unsupported(key)
        || display::unsupported(key)
        || desktop::unsupported(key)
        || host::unsupported(key)
        || local_ui::unsupported(key)
        || overlay::unsupported(key)
        || (!cfg!(feature = "flutter") && is_address_book_key(key))
}

fn local_bool(key: &str, value: &str) -> bool {
    if is_address_book_key(key) || matches!(key, "disable-discovery-panel" | "disable-group-panel")
    {
        value == "Y"
    } else {
        config::option2bool(key, value)
    }
}

pub(crate) fn suppress_legacy_strategy() -> bool {
    store::installed() && !matches!(store::read(), Ok(None))
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Denials(u64);

impl Denials {
    #[cfg(all(feature = "transport-v1", target_os = "macos"))]
    pub(crate) fn desktop_ceiling(allows: impl Fn(&str) -> bool) -> Self {
        let mut mask = 0;
        for &(key, _, permission) in HOST {
            if !allows(key) {
                mask |= 1u64 << (2 * permission as u32);
            }
        }
        Self(mask)
    }

    pub(crate) fn current() -> Self {
        if !store::installed() {
            return Self::default();
        }
        let snapshot = match read_record() {
            Ok(State::Applied(_, _, s)) => Some(s),
            Ok(State::None | State::Pending(_)) => return Self::default(),
            Err(_) => None,
        };
        Self::from_snapshot(snapshot.as_ref())
    }

    pub(crate) fn from_snapshot(snapshot: Option<&Snapshot>) -> Self {
        let mut mask = 0;
        #[cfg(feature = "usb-tunnel")]
        if snapshot.is_none() {
            mask |= 1u64 << (2 * Permission::usb as u32);
        }
        for &(key, _, permission) in HOST {
            if snapshot.map_or(true, |s| s.enforced.contains_key(key)) {
                mask |= 1u64 << (2 * permission as u32);
            }
        }
        Self(mask)
    }

    pub(crate) fn cap(&self, permissions: &mut Option<ControlPermissions>) {
        if self.0 != 0 {
            let p = permissions.get_or_insert_with(ControlPermissions::default);
            p.permissions = (p.permissions & !(self.0 << 1)) | self.0;
        }
    }

    pub(crate) fn blocks_switch(&self, name: &str) -> bool {
        self.0 != 0
            && HOST.iter().any(|&(_, cm_name, permission)| {
                name == cm_name && self.0 & (1u64 << (2 * permission as u32)) != 0
            })
    }

    #[cfg(any(windows, feature = "unix-file-copy-paste"))]
    pub(crate) fn blocks_file_clipboard(&self) -> bool {
        self.blocks_switch("clipboard") || self.blocks_switch("file")
    }

    pub(crate) fn cm_names(&self) -> Vec<String> {
        HOST.iter()
            .filter(|(_, name, _)| self.blocks_switch(name))
            .map(|(_, name, _)| (*name).to_owned())
            .collect()
    }

    pub(crate) fn blocks_option(&self, key: &str) -> bool {
        self.0 != 0
            && HOST
                .iter()
                .any(|&(k, _, p)| key == k && self.0 & (1u64 << (2 * p as u32)) != 0)
    }
}

pub(crate) fn host_denied(key: &str) -> bool {
    HOST.iter().any(|&(k, _, _)| k == key) && Denials::current().blocks_option(key)
}

fn ui_snapshot(key: &str) -> Option<Snapshot> {
    if !is_ui_key(key)
        || !store::installed()
        || config::OVERWRITE_LOCAL_SETTINGS
            .read()
            .unwrap()
            .contains_key(key)
    {
        return None;
    }
    active_snapshot()
}

pub(crate) fn active_snapshot() -> Option<Snapshot> {
    match read_record() {
        Ok(State::Applied(_, _, snapshot)) => Some(snapshot),
        _ => None,
    }
}

pub(crate) fn local_value(key: &str) -> Option<String> {
    if let Some(value) = local_ui::local_option(key) {
        return Some(value);
    }
    if backend::is_local_key(key) {
        return backend::local_value(key);
    }
    let s = ui_snapshot(key)?;
    resolve_local(&s, key, || LocalConfig::get_explicit_option(key))
}

fn resolve_local(
    s: &Snapshot,
    key: &str,
    explicit: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if let Some(setting) = s.enforced.get(key) {
        return Some(if setting.value.as_bool()? { "Y" } else { "N" }.into());
    }
    let default = s.defaults.get(key)?.value.as_bool()?;
    Some(explicit().unwrap_or_else(|| if default { "Y" } else { "N" }.to_owned()))
}

pub(crate) fn write_local(key: &str, value: &str) -> bool {
    if local_ui::locked(key) {
        return true;
    }
    if desktop::write_local(key, value) {
        return true;
    }
    let Some(s) = ui_snapshot(key) else {
        return false;
    };
    if s.enforced.contains_key(key) {
        return true;
    }
    if s.defaults.contains_key(key) {
        let v = if local_bool(key, value) { "Y" } else { "N" };
        hbb_common::allow_err!(LocalConfig::set_explicit_option(
            key.to_owned(),
            v.to_owned()
        ));
        return true;
    }
    false
}

pub(crate) fn locked(key: &str) -> bool {
    host_denied(key) || ui_snapshot(key).is_some_and(|s| s.enforced.contains_key(key))
        || local_ui::locked(key)
        || backend::local_locked(key)
        || display::locked(key)
        || desktop::locked(key)
        || host::locked(key)
        || overlay::locked(key)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileSources {
    enrollment_id: String,
    revision: String,
    sources: BTreeMap<String, EffectiveSource>,
}

pub(crate) fn profile_sources() -> Option<String> {
    #[cfg(unix)]
    if unsafe { hbb_common::libc::geteuid() } == 0 {
        return None;
    }
    #[cfg(windows)]
    if crate::platform::is_root() {
        return None;
    }
    let State::Applied(_, _, s) = read_record().ok()? else {
        return None;
    };
    let mut sources = BTreeMap::new();
    for key in s
        .defaults
        .keys()
        .filter(|key| is_profile_key(key) && !s.enforced.contains_key(*key))
        .chain(
            s.defaults
                .keys()
                .chain(s.enforced.keys())
                .filter(|key| host_profile_source(&s, key)),
        )
        .chain(s.defaults.keys().filter(|key| backend_profile_source(&s, key)))
        .chain(s.defaults.keys().filter(|key| overlay::needs_profile_source(&s, key)))
    {
        let source = if overlay::is_key(key) {
            let Some((_, source)) = overlay::report(&s, key, Some(&config::Config2::get().options))
            else {
                continue;
            };
            source
        } else if backend::is_key(key) {
            backend::report(&s, key, Some(backend::profile_option(key))).1
        } else if host::is_key(key) {
            host::report(&s, key, &config::Config2::get().options).1
        } else if desktop::is_key(key) {
            let Some((_, source)) = desktop::report(&s, key) else {
                continue;
            };
            source
        } else if key == display::MONITOR_TOOLBAR {
            let Some((source, _)) = display::monitor_toolbar(&s) else {
                continue;
            };
            source
        } else if config::OVERWRITE_LOCAL_SETTINGS
            .read()
            .unwrap()
            .contains_key(key)
        {
            EffectiveSource::Fixed
        } else if LocalConfig::get_explicit_option(key).is_some() {
            EffectiveSource::Local
        } else {
            EffectiveSource::Default
        };
        sources.insert(key.clone(), source);
    }
    serde_json::to_string(&ProfileSources {
        enrollment_id: s.enrollment_id,
        revision: s.revision,
        sources,
    })
    .ok()
}

fn effective_sources(s: &Snapshot) -> Option<BTreeMap<String, EffectiveSource>> {
    if s.disposition == Disposition::Revoked {
        return None;
    }
    let mut sources = BTreeMap::new();
    for key in s.enforced.keys().chain(s.defaults.keys()) {
        let source = if unsupported_on_build(key) {
            EffectiveSource::Unsupported
        } else if HOST.iter().any(|&(host, _, _)| key == host) {
            EffectiveSource::PermissionCeiling
        } else if let Some((_, source)) = host::direction_report(s, key) {
            source
        } else if overlay::is_key(key) {
            let Some(source) = overlay::delivery_source(s, key) else {
                continue;
            };
            source
        } else if backend::is_key(key) {
            let Some(source) = backend::delivery_source(s, key) else {
                continue;
            };
            source
        } else if host::is_key(key) {
            let Some(source) = host::delivery_source(s, key) else {
                continue;
            };
            source
        } else if let Some((source, _)) =
            display::report(s, key).or_else(|| local_ui::report(s, key))
        {
            source
        } else if desktop::is_key(key) {
            let Some(source) = desktop::delivery_source(s, key, std::env::consts::OS) else {
                continue;
            };
            source
        } else if is_ui_key(key)
            && config::OVERWRITE_LOCAL_SETTINGS
                .read()
                .unwrap()
                .contains_key(key)
        {
            EffectiveSource::Fixed
        } else if s.enforced.contains_key(key) {
            EffectiveSource::Enforced
        } else {
            continue;
        };
        sources.insert(key.clone(), source);
    }
    #[cfg(unix)]
    if s.defaults
        .keys()
        .any(|k| is_profile_key(k) && !sources.contains_key(k))
        || s.defaults
            .keys()
            .chain(s.enforced.keys())
            .any(|key| host_profile_source(s, key))
        || s.defaults.keys().any(|key| backend_profile_source(s, key))
        || s.defaults.keys().any(|key| overlay::needs_profile_source(s, key))
    {
        // This synchronous IPC entry runs only on the CLI or dedicated delivery thread.
        let _scope = crate::ipc::UserMainIpcScope::new();
        if let Ok(Some(raw)) = crate::ipc::get_config("managed-policy-sources") {
            if raw.len() <= 8192 {
                if let Ok(report) = serde_json::from_str::<ProfileSources>(&raw) {
                    if report.enrollment_id == s.enrollment_id && report.revision == s.revision {
                        for (key, source) in report.sources {
                            if ((host_profile_source(s, &key)
                                || backend_profile_source(s, &key)
                                || overlay::needs_profile_source(s, &key))
                                && matches!(
                                    source,
                                    EffectiveSource::Fixed
                                        | EffectiveSource::Enforced
                                        | EffectiveSource::Local
                                        | EffectiveSource::Default
                                        | EffectiveSource::SessionDependent
                                ))
                                || is_profile_key(&key)
                                && s.defaults.contains_key(&key)
                                && (matches!(
                                    source,
                                    EffectiveSource::Default | EffectiveSource::Local
                                ) || (desktop::is_key(&key)
                                    && source == EffectiveSource::SessionDependent)
                                    || (key == keys::OPTION_LANGUAGE
                                        && crate::lang::cjk_ui_unavailable()
                                        && source == EffectiveSource::Fixed))
                            {
                                sources.entry(key).or_insert(source);
                            }
                        }
                    }
                }
            }
        }
    }
    for key in s.defaults.keys().filter(|key| {
        backend_profile_source(s, key) || overlay::needs_profile_source(s, key)
    }) {
        sources.entry(key.clone()).or_insert(EffectiveSource::SessionDependent);
    }
    (!sources.is_empty()).then_some(sources)
}

pub(crate) fn status() -> Value {
    status_with_host_profile(false)
}

#[cfg(feature = "flutter")]
pub(crate) fn ui_status() -> Value {
    let mut status = status_with_host_profile(true);
    let managed_local_keys: Vec<_> = [keys::OPTION_TEXTURE_RENDER, keys::OPTION_ALLOW_D3D_RENDER]
        .into_iter()
        .filter(|key| {
            backend::has_startup_rule(key)
                || status["settings"].as_array().is_some_and(|settings| {
                    settings.iter().any(|entry| entry["key"] == *key)
                })
        })
        .collect();
    if !managed_local_keys.is_empty() {
        status["managed_backend_local_options"] = json!(managed_local_keys);
    }
    let managed_config2_keys: Vec<_> = [
        keys::OPTION_ENABLE_DIRECTX_CAPTURE,
        keys::OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER,
        keys::OPTION_ENABLE_HWCODEC,
    ]
    .into_iter()
    .filter(|key| status["scope"] == "machine" && !backend::unsupported(key))
    .collect();
    if !managed_config2_keys.is_empty() {
        status["managed_backend_config2_options"] = json!(managed_config2_keys);
    }
    if backend::d3d_admitted_at_start() == Some(false) {
        status["d3d_requires_restart"] = json!(true);
    }
    status
}

fn status_with_host_profile(from_ui: bool) -> Value {
    if !store::installed() {
        return json!({"state":"unsupported","scope":"portable"});
    }
    overlay::apply_current();
    let (r, s) = match read_record() {
        Ok(State::Applied(_, record, snapshot)) => (record, snapshot),
        Ok(State::None) => return delivery::bootstrap::status(),
        Ok(State::Pending(pending)) => {
            return json!({"state":"pending","scope":"machine","authority":pending.authority})
        }
        Err(error) => {
            let mut status =
                json!({"state":"repair-required","scope":"machine","error":error.to_string()});
            if let Some(record) = store::read()
                .ok()
                .flatten()
                .and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok())
                .filter(|record| record.verify_binding().is_ok())
            {
                if delivery::device_guid().is_ok_and(|guid| guid != record.device_guid) {
                    status["recovery"] = json!("machine-changed");
                    status["recovery_action"] = json!("--register-as-new");
                }
            }
            return status;
        }
    };
    let state = if s.disposition == Disposition::Revoked {
        "revoked"
    } else {
        "active"
    };
    let local_host_options = config::Config2::get().options;
    let cached_host_options = from_ui
        .then(crate::ui_interface::confirmed_host_options)
        .flatten();
    let host_options = if from_ui {
        cached_host_options.as_ref()
    } else {
        Some(&local_host_options)
    };
    let mut unsupported = s.unsupported.clone();
    let mut settings = Vec::new();
    for (mode, values) in [("default", &s.defaults), ("enforced", &s.enforced)] {
        for (key, setting) in values {
            if unsupported_on_build(key) {
                if !unsupported.contains(key) {
                    unsupported.push(key.clone());
                }
                continue;
            }
            if let Some((effective, source)) = host::direction_report(&s, key) {
                settings.push(json!({"key":key,"mode":mode,"value":setting.value,"scope":setting.scope,
                    "effect":base::managed_policy::effect(key),"effective":effective,"source":source}));
                continue;
            }
            if overlay::is_key(key) {
                if let Some((effective, source)) = overlay::report(&s, key, host_options) {
                    settings.push(json!({"key":key,"mode":mode,"value":setting.value,"scope":setting.scope,
                        "effect":base::managed_policy::effect(key),
                        "effective":effective,"source":source}));
                }
                continue;
            }
            if backend::is_key(key) {
                let profile = if backend::is_local_key(key) || backend::controller_config2_key(key) {
                    (!crate::platform::is_root()).then(|| backend::profile_option(key))
                } else if cfg!(windows) && !from_ui && crate::platform::is_root() {
                    None
                } else {
                    host_options.map(|raw| raw.get(key).cloned())
                };
                let (effective, source) = backend::report(&s, key, profile.clone());
                let mut entry = json!({"key":key,"mode":mode,"value":setting.value,"scope":setting.scope,
                    "effect":base::managed_policy::effect(key),
                    "effective":effective,"source":source});
                if let Some(raw) = profile {
                    entry["local_value"] = json!(raw);
                }
                settings.push(entry);
                continue;
            }
            let display_report = if key == display::MONITOR_TOOLBAR {
                display::monitor_toolbar(&s).map(|(source, value)| (source, Some(value.into())))
            } else {
                display::report(&s, key).or_else(|| local_ui::report(&s, key))
            };
            if let Some((source, effective)) = display_report {
                settings.push(json!({"key":key,"mode":mode,"value":setting.value,"scope":setting.scope,
                    "effect":base::managed_policy::effect(key),
                    "effective":effective,"source":source}));
                continue;
            }
            if desktop::is_key(key) {
                if let Some((effective, source)) = desktop::report(&s, key) {
                    settings.push(json!({"key":key,"mode":mode,"value":setting.value,"scope":setting.scope,
                        "effect":base::managed_policy::effect(key),
                        "effective":effective,"source":source}));
                }
                continue;
            }
            if host::is_key(key) {
                let (effective, source) = host::status_report(&s, key, host_options);
                let mut entry = json!({"key":key,"mode":mode,"value":setting.value,"scope":setting.scope,
                    "effect":base::managed_policy::effect(key),
                    "effective":effective,"source":source});
                if let Some(raw) = host_options {
                    entry["local_value"] = json!(raw.get(key));
                }
                settings.push(entry);
                continue;
            }
            let (raw, effective, source) = if is_ui_key(key) {
                let Some(configured) = setting.value.as_bool() else {
                    continue;
                };
                let raw = LocalConfig::get_explicit_option(key);
                let fixed = config::OVERWRITE_LOCAL_SETTINGS
                    .read()
                    .unwrap()
                    .get(key)
                    .cloned();
                let (effective, source) = if let Some(v) = fixed {
                    (local_bool(key, &v), EffectiveSource::Fixed)
                } else if mode == "enforced" || s.enforced.contains_key(key) {
                    (
                        s.enforced
                            .get(key)
                            .and_then(|v| v.value.as_bool())
                            .unwrap_or(configured),
                        EffectiveSource::Enforced,
                    )
                } else if let Some(v) = raw.as_ref() {
                    (local_bool(key, v), EffectiveSource::Local)
                } else {
                    (configured, EffectiveSource::Default)
                };
                (raw, effective, source)
            } else {
                (
                    local_host_options.get(key).cloned(),
                    false,
                    EffectiveSource::PermissionCeiling,
                )
            };
            settings.push(
                json!({"key":key,"mode":mode,"value":setting.value,"scope":setting.scope,
                "effect":base::managed_policy::effect(key),
                "local_value":raw,"effective":effective,"source":source}),
            );
        }
    }
    let mut status = json!({"state":state,"scope":"machine","authority":r.authority,"device_guid":r.device_guid,
        "revision":s.revision,"last_sync":r.last_sync,"error":r.error,"settings":settings,"unsupported":unsupported});
    status["managed_password"] = json!(delivery::device_password::status(&r, s.disposition));
    if delivery::bootstrap::authority().as_deref() == Some(r.authority.as_str()) {
        status["fingerprint"] = json!(delivery::bootstrap::fingerprint(&r.device_public_key));
        if let Some(ticket) = &r.recovery {
            ticket.status(&mut status);
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_yield_to_local_choices_and_releasing_enforcement_restores_them() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../libs/base/policy/wire-v1.json")).unwrap();
        let signed: Signed = serde_json::from_value(fixture["snapshot"].clone()).unwrap();
        let field = |name: &str| fixture[name].as_str().unwrap();
        let s = signed
            .verify_snapshot(
                field("policy_public_key"),
                field("authority"),
                field("device_guid"),
                field("enrollment_id"),
                "linux",
            )
            .unwrap();
        let default_off = &s.defaults["enable-confirm-closing-tabs"];
        for key in [
            "enable-confirm-closing-tabs",
            keys::OPTION_SYNC_AB_TAGS,
            keys::OPTION_FILTER_AB_BY_INTERSECTION,
        ] {
            let mut s = s.clone();
            s.defaults.insert(key.to_owned(), default_off.clone());
            s.enforced.remove(key);
            let local = || Some("Y".to_owned());
            assert_eq!(resolve_local(&s, key, || None).as_deref(), Some("N"));
            assert_eq!(resolve_local(&s, key, local).as_deref(), Some("Y"));
            s.enforced.insert(key.to_owned(), s.defaults[key].clone());
            assert_eq!(resolve_local(&s, key, local).as_deref(), Some("N"));
            s.enforced.clear();
            assert_eq!(resolve_local(&s, key, local).as_deref(), Some("Y"));
            s.defaults.clear();
            assert_eq!(resolve_local(&s, key, || None), None);
        }
        for key in [
            keys::OPTION_SYNC_AB_TAGS,
            keys::OPTION_FILTER_AB_BY_INTERSECTION,
        ] {
            assert!(!local_bool(key, ""));
            assert_eq!(unsupported_on_build(key), !cfg!(feature = "flutter"));
        }
    }
}
