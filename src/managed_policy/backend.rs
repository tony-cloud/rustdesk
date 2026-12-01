use super::active_snapshot;
use base::{
    config::keys::{
        OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER, OPTION_ALLOW_D3D_RENDER,
        OPTION_ENABLE_DIRECTX_CAPTURE, OPTION_ENABLE_HWCODEC, OPTION_TEXTURE_RENDER,
    },
    managed_policy::{Disposition, EffectiveSource, Snapshot},
};
use hbb_common::{
    anyhow::{bail, ensure, Context},
    config::{self, Config, LocalConfig},
    ResultType,
};
use std::{collections::BTreeMap, sync::OnceLock};

const KEYS: &[&str] = &[
    OPTION_TEXTURE_RENDER,
    OPTION_ENABLE_DIRECTX_CAPTURE,
    OPTION_ALLOW_D3D_RENDER,
    OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER,
    OPTION_ENABLE_HWCODEC,
];

#[derive(Clone, Copy)]
struct Rule {
    value: bool,
    enforced: bool,
}

#[derive(Default)]
struct Startup {
    rules: BTreeMap<&'static str, Rule>,
    d3d_admitted: Option<bool>,
}

static STARTUP: OnceLock<Startup> = OnceLock::new();

pub(crate) fn initialize() {
    let startup = STARTUP.get_or_init(|| {
        let Some(snapshot) = active_snapshot() else {
            return Startup::default();
        };
        let rules: BTreeMap<_, _> = KEYS
            .iter()
            .filter(|key| !unsupported(key))
            .filter_map(|&key| Some((key, rule(&snapshot, key)?)))
            .collect();
        let d3d_admitted = rules
            .get(OPTION_ALLOW_D3D_RENDER)
            .map(|rule| resolve_cached(OPTION_ALLOW_D3D_RENDER, *rule));
        Startup {
            rules,
            d3d_admitted,
        }
    });
    if !startup.rules.is_empty() {
        scrap::codec::register_backend_option(runtime_option);
    }
}

pub(super) fn is_key(key: &str) -> bool {
    KEYS.contains(&key)
}

pub(super) fn unsupported(key: &str) -> bool {
    match key {
        OPTION_TEXTURE_RENDER => !cfg!(feature = "flutter"),
        OPTION_ENABLE_DIRECTX_CAPTURE => !cfg!(windows),
        OPTION_ALLOW_D3D_RENDER => !cfg!(all(windows, feature = "flutter", feature = "vram")),
        OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER => !cfg!(all(target_os = "linux", feature = "flutter")),
        OPTION_ENABLE_HWCODEC => !cfg!(feature = "hwcodec"),
        _ => false,
    }
}

pub(super) fn is_local_key(key: &str) -> bool {
    matches!(key, OPTION_TEXTURE_RENDER | OPTION_ALLOW_D3D_RENDER)
}

fn rule(snapshot: &Snapshot, key: &str) -> Option<Rule> {
    if snapshot.disposition != Disposition::Active {
        return None;
    }
    if let Some(setting) = snapshot.enforced.get(key) {
        return Some(Rule {
            value: setting.value.as_bool()?,
            enforced: true,
        });
    }
    Some(Rule {
        value: snapshot.defaults.get(key)?.value.as_bool()?,
        enforced: false,
    })
}

fn startup_rule(key: &str) -> Option<Rule> {
    STARTUP.get()?.rules.get(key).copied()
}

pub(super) fn has_startup_rule(key: &str) -> bool {
    startup_rule(key).is_some()
}

pub(super) fn startup_locked(key: &str) -> bool {
    startup_rule(key).is_some_and(|rule| rule.enforced)
}

fn fixed(key: &str) -> Option<String> {
    if is_local_key(key) {
        config::OVERWRITE_LOCAL_SETTINGS
            .read()
            .unwrap()
            .get(key)
            .cloned()
    } else {
        config::OVERWRITE_SETTINGS.read().unwrap().get(key).cloned()
    }
}

fn parse(key: &str, value: &str) -> bool {
    if key == OPTION_TEXTURE_RENDER {
        #[cfg(target_os = "macos")]
        return value == "Y";
        #[cfg(all(windows, not(debug_assertions)))]
        if !crate::platform::is_win_10_or_greater() {
            return value == "Y";
        }
    }
    config::option2bool(key, value)
}

fn resolve(
    key: &str,
    rule: Rule,
    fixed: Option<&str>,
    explicit: impl FnOnce() -> Option<String>,
) -> (bool, EffectiveSource) {
    if let Some(value) = fixed {
        (parse(key, value), EffectiveSource::Fixed)
    } else if rule.enforced {
        (rule.value, EffectiveSource::Enforced)
    } else if let Some(value) = explicit() {
        (parse(key, &value), EffectiveSource::Local)
    } else {
        (rule.value, EffectiveSource::Default)
    }
}

fn startup_value(key: &str, explicit: impl FnOnce() -> Option<String>) -> Option<bool> {
    let rule = startup_rule(key)?;
    Some(resolve(key, rule, fixed(key).as_deref(), explicit).0)
}

fn resolve_cached(key: &str, rule: Rule) -> bool {
    resolve(key, rule, fixed(key).as_deref(), || {
        if is_local_key(key) {
            LocalConfig::get_cached_explicit_option(key)
        } else {
            Config::get_explicit_option(key)
        }
    })
    .0
}

pub(crate) fn option(key: &str) -> Option<bool> {
    Some(resolve_cached(key, startup_rule(key)?))
}

pub(crate) fn d3d_admitted_at_start() -> Option<bool> {
    STARTUP.get()?.d3d_admitted
}

fn runtime_option(key: &str) -> Option<bool> {
    // Flutter caches GPU texture support for each display and event stream.
    // A subsequent preference edit can only use resources admitted at startup.
    if key == OPTION_ALLOW_D3D_RENDER && d3d_admitted_at_start() == Some(false) {
        return Some(false);
    }
    option(key)
}

fn option_string(value: bool) -> String {
    if value { "Y" } else { "N" }.to_owned()
}

pub(super) fn host_ui_value(
    key: &str,
    explicit: impl FnOnce() -> Option<String>,
) -> Option<String> {
    startup_value(key, explicit).map(option_string)
}

pub(super) fn local_value(key: &str) -> Option<String> {
    is_local_key(key)
        .then(|| option(key).map(option_string))
        .flatten()
}

fn local_write_allowed(captured: Option<Rule>, current: Option<Rule>, fixed: bool) -> bool {
    !fixed
        && !captured.is_some_and(|rule| rule.enforced)
        && !current.is_some_and(|rule| rule.enforced)
}

pub(super) fn local_locked(key: &str) -> bool {
    if !is_local_key(key) || unsupported(key) {
        return false;
    }
    !local_write_allowed(
        startup_rule(key),
        active_snapshot().and_then(|snapshot| rule(&snapshot, key)),
        fixed(key).is_some(),
    )
}

pub(crate) fn write_local(key: &str, value: &str) -> Option<ResultType<()>> {
    if !is_local_key(key) || unsupported(key) {
        return None;
    }
    let captured = startup_rule(key);
    let current = active_snapshot().and_then(|snapshot| rule(&snapshot, key));
    if captured.is_none() && current.is_none() {
        return None;
    }
    if !local_write_allowed(captured, current, fixed(key).is_some()) {
        return Some(Err(hbb_common::anyhow::anyhow!(
            "Managed backend setting is locked"
        )));
    }
    if value.is_empty() {
        LocalConfig::set_option(key.to_owned(), String::new());
        return Some(Ok(()));
    }
    Some(LocalConfig::set_explicit_option(
        key.to_owned(),
        option_string(parse(key, value)),
    ))
}

pub(super) fn controller_config2_key(key: &str) -> bool {
    matches!(
        key,
        OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER | OPTION_ENABLE_HWCODEC
    )
}

pub(crate) fn manages_config2_edits(key: &str) -> bool {
    is_key(key) && super::host::manages_edits(key)
}

pub(crate) fn config2_rule_applies(key: &str) -> bool {
    has_startup_rule(key)
        || active_snapshot().is_some_and(|snapshot| rule(&snapshot, key).is_some())
}

fn ensure_config2_editable(key: &str) -> ResultType<()> {
    ensure!(
        fixed(key).is_none() && !super::host::locked(key),
        "Managed backend setting is locked"
    );
    Ok(())
}

pub(crate) enum HostWrite {
    Unavailable,
    Saved(Option<String>),
}

pub(crate) enum Config2Write {
    LocalFallback,
    Saved,
}

pub(crate) fn write_config2_option(
    key: &str,
    value: &str,
    governed: bool,
    save_host: impl FnOnce(String) -> ResultType<HostWrite>,
) -> ResultType<Config2Write> {
    ensure_config2_editable(key)?;
    let value = (!value.is_empty()).then(|| option_string(parse(key, value)));
    if governed && key == OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER {
        Config::write_explicit_option_leaf(key, value.as_deref())?;
        return Ok(Config2Write::Saved);
    }
    match save_host(value.clone().unwrap_or_default())? {
        HostWrite::Saved(saved) => {
            if !governed || key == OPTION_ENABLE_HWCODEC {
                ensure_config2_editable(key)
                    .and_then(|()| Config::write_explicit_option_leaf(key, saved.as_deref()))
                    .context(
                        "The host preference was saved. Retry to save the controller preference",
                    )?;
            }
            Ok(Config2Write::Saved)
        }
        HostWrite::Unavailable if governed => {
            bail!("The host is unavailable. Retry the setting change")
        }
        HostWrite::Unavailable => {
            ensure_config2_editable(key)?;
            Config::write_explicit_option_leaf(key, value.as_deref())?;
            Ok(Config2Write::LocalFallback)
        }
    }
}

fn reported(key: &str, value: bool, source: EffectiveSource) -> (Option<bool>, EffectiveSource) {
    let session_dependent = match key {
        OPTION_TEXTURE_RENDER => !value,
        OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER => false,
        _ => value,
    };
    if session_dependent {
        (None, EffectiveSource::SessionDependent)
    } else {
        (Some(value), source)
    }
}

pub(super) fn report(
    snapshot: &Snapshot,
    key: &str,
    profile_option: Option<Option<String>>,
) -> (Option<bool>, EffectiveSource) {
    let Some(rule) = rule(snapshot, key) else {
        return (None, EffectiveSource::SessionDependent);
    };
    let fixed = fixed(key);
    if fixed.is_none() && !rule.enforced && profile_option.is_none() {
        return (None, EffectiveSource::SessionDependent);
    }
    let (value, source) = resolve(key, rule, fixed.as_deref(), || profile_option.flatten());
    reported(key, value, source)
}

pub(super) fn delivery_source(snapshot: &Snapshot, key: &str) -> Option<EffectiveSource> {
    let rule = rule(snapshot, key)?;
    if let Some(value) = fixed(key) {
        return Some(reported(key, parse(key, &value), EffectiveSource::Fixed).1);
    }
    if rule.enforced {
        return Some(reported(key, rule.value, EffectiveSource::Enforced).1);
    }
    cfg!(windows).then_some(EffectiveSource::SessionDependent)
}

pub(super) fn profile_option(key: &str) -> Option<String> {
    if is_local_key(key) {
        LocalConfig::get_explicit_option(key)
    } else {
        Config::get_explicit_option(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "hwcodec")]
    fn check_config2_preference_routing() {
        use std::fs;

        let key = OPTION_ENABLE_HWCODEC;
        let controller = config::Config2::file();
        let host = controller.with_extension("test-host");
        let save_host = |value: String| {
            fs::write(&host, &value)?;
            Ok(HostWrite::Saved((!value.is_empty()).then_some(value)))
        };

        write_config2_option(OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER, "Y", true, |_| {
            panic!("software rendering should only write the controller profile")
        })
        .unwrap();
        assert!(Config::get_bool_option(OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER));
        write_config2_option(OPTION_ENABLE_DIRECTX_CAPTURE, "N", true, save_host).unwrap();
        assert_eq!(fs::read_to_string(&host).unwrap(), "N");
        assert_eq!(
            Config::get_explicit_option(OPTION_ENABLE_DIRECTX_CAPTURE),
            None
        );

        write_config2_option(key, "Y", true, save_host).unwrap();
        assert_eq!(fs::read_to_string(&host).unwrap(), "Y");
        assert_eq!(Config::get_explicit_option(key).as_deref(), Some("Y"));
        assert!(
            write_config2_option(key, "N", false, |_| Err(hbb_common::anyhow::anyhow!(
                "Host rejected the edit"
            )))
            .is_err()
        );
        assert_eq!(Config::get_explicit_option(key).as_deref(), Some("Y"));
        assert_eq!(fs::read_to_string(&host).unwrap(), "Y");

        let valid = fs::read(&controller).unwrap();
        fs::write(&controller, "options = false").unwrap();
        let error = write_config2_option(key, "N", true, save_host)
            .err()
            .unwrap();
        assert!(error.to_string().contains("The host preference was saved"));
        assert_eq!(fs::read_to_string(&host).unwrap(), "N");
        assert_eq!(fs::read_to_string(&controller).unwrap(), "options = false");
        assert_eq!(Config::get_explicit_option(key).as_deref(), Some("Y"));
        fs::write(controller, valid).unwrap();
        write_config2_option(key, "", true, save_host).unwrap();
        assert_eq!(fs::read_to_string(&host).unwrap(), "");
        assert_eq!(Config::get_explicit_option(key), None);

        assert!(write_config2_option(key, "Y", true, |_| Ok(HostWrite::Unavailable)).is_err());
        assert_eq!(Config::get_explicit_option(key), None);
        assert!(matches!(
            write_config2_option(key, "Y", false, |_| Ok(HostWrite::Unavailable)).unwrap(),
            Config2Write::LocalFallback
        ));
        assert_eq!(Config::get_explicit_option(key).as_deref(), Some("Y"));
        assert_eq!(fs::read_to_string(&host).unwrap(), "");
        write_config2_option(OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER, "N", false, save_host).unwrap();
        assert_eq!(fs::read_to_string(&host).unwrap(), "N");
        assert!(!Config::get_bool_option(
            OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER
        ));
    }

    #[test]
    fn backend_default_yields_to_explicit_choice_and_fixed_policy_has_priority() {
        let key = OPTION_ENABLE_HWCODEC;
        let default = Rule {
            value: false,
            enforced: false,
        };
        let enforced = Rule {
            enforced: true,
            ..default
        };
        assert_eq!(
            resolve(key, default, None, || None),
            (false, EffectiveSource::Default),
        );
        assert_eq!(
            resolve(key, default, None, || Some("Y".into())),
            (true, EffectiveSource::Local),
        );
        assert_eq!(
            resolve(key, enforced, None, || Some("Y".into())),
            (false, EffectiveSource::Enforced),
        );
        assert_eq!(
            resolve(key, enforced, Some("Y"), || Some("N".into())),
            (true, EffectiveSource::Fixed),
        );
    }

    #[test]
    fn backend_edit_after_default_removal_still_overrides_captured_default() {
        let captured = Rule {
            value: true,
            enforced: false,
        };
        let enforced = Rule {
            enforced: true,
            ..captured
        };
        assert!(local_write_allowed(Some(captured), None, false));
        assert!(!local_write_allowed(Some(captured), Some(enforced), false));
        assert!(!local_write_allowed(Some(enforced), None, false));
        let key = OPTION_ALLOW_D3D_RENDER;
        let (value, source) = resolve(key, captured, None, || Some("N".into()));
        assert_eq!(
            reported(key, value, source),
            (Some(false), EffectiveSource::Local)
        );
        let (value, source) = resolve(key, captured, None, || None);
        assert_eq!(
            reported(key, value, source),
            (None, EffectiveSource::SessionDependent),
        );
    }

    #[cfg(feature = "hwcodec")]
    #[test]
    fn backend_hardware_disable_keeps_cache_and_skips_direct_probe() {
        use scrap::{
            codec::register_backend_option,
            hwcodec::{HwCodecConfig, HwRamDecoder, HwRamEncoder},
            CodecFormat,
        };
        use std::sync::atomic::{AtomicBool, Ordering};

        const TEST: &str = "managed_policy::backend::tests::backend_hardware_disable_keeps_cache_and_skips_direct_probe";
        const PROFILE: &str = "TCDESK_BACKEND_TEST_PROFILE";
        let Ok(profile) = std::env::var(PROFILE) else {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST])
                .env(
                    PROFILE,
                    format!("TcDeskBackendTest{}", uuid::Uuid::new_v4().simple()),
                )
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stdout)
            );
            return;
        };

        assert!(profile
            .strip_prefix("TcDeskBackendTest")
            .is_some_and(|suffix| uuid::Uuid::parse_str(suffix).is_ok()));
        *config::APP_NAME.write().unwrap() = profile;
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if self.0.exists() {
                    std::fs::remove_dir_all(&self.0).unwrap();
                }
            }
        }
        let path = Config::path("");
        assert!(!path.as_os_str().is_empty());
        let _cleanup = Cleanup(path);
        check_config2_preference_routing();
        static DISABLED: AtomicBool = AtomicBool::new(true);
        register_backend_option(|key| match key {
            OPTION_ENABLE_HWCODEC if DISABLED.load(Ordering::Relaxed) => Some(false),
            OPTION_ALLOW_D3D_RENDER => Some(true),
            _ => None,
        });
        let mut decoder = HwRamDecoder::try_get(CodecFormat::H264).unwrap();
        assert_eq!(decoder.name, "h264");
        decoder.name = "test-hardware-encoder".into();
        let cache = HwCodecConfig {
            ram_encode: vec![decoder],
            ..Default::default()
        };
        HwCodecConfig::set(serde_json::to_string(&cache).unwrap());
        assert!(HwRamEncoder::try_get(CodecFormat::H264).is_none());
        assert_eq!(
            HwRamDecoder::try_get(CodecFormat::H265).unwrap().name,
            "hevc"
        );

        let started = std::time::Instant::now();
        crate::ipc::hwcodec_process();
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
        assert_eq!(
            HwCodecConfig::get_set_value().unwrap().ram_encode,
            cache.ram_encode
        );

        #[cfg(all(windows, feature = "vram"))]
        {
            config::Config::set_option(OPTION_ENABLE_HWCODEC.into(), "N".into());
            DISABLED.store(false, Ordering::Relaxed);
            assert!(!scrap::codec::enable_vram_option(false));
        }
        #[cfg(all(windows, feature = "vram", feature = "flutter"))]
        {
            let key = OPTION_ALLOW_D3D_RENDER;
            STARTUP
                .set(Startup {
                    rules: BTreeMap::from([(
                        key,
                        Rule {
                            value: false,
                            enforced: false,
                        },
                    )]),
                    d3d_admitted: Some(false),
                })
                .ok()
                .unwrap();
            assert_eq!(
                super::super::ui_status()["managed_backend_local_options"],
                serde_json::json!([key]),
            );
            assert!(crate::ui_interface::try_set_local_option(
                key.into(),
                "Y".into()
            ));
            assert_eq!(option(key), Some(true));
            assert_eq!(runtime_option(key), Some(false));
            assert!(!crate::flutter_ffi::main_has_gpu_texture_render().0);
            assert!(crate::flutter::get_adapter_luid().is_none());
            assert!(crate::ui_interface::try_set_local_option(
                key.into(),
                "".into()
            ));
            assert_eq!(LocalConfig::get_cached_explicit_option(key), None);
        }
    }
}
