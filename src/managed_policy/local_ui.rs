use base::{
    config::keys,
    managed_policy::{EffectiveSource, Snapshot},
};
use hbb_common::config::OVERWRITE_LOCAL_SETTINGS;

fn supported(key: &str) -> bool {
    match key {
        keys::OPTION_SYNC_AB_WITH_RECENT_SESSIONS => cfg!(feature = "flutter"),
        keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING => true,
        _ => false,
    }
}

pub(super) fn unsupported(key: &str) -> bool {
    key == keys::OPTION_SYNC_AB_WITH_RECENT_SESSIONS && !supported(key)
}

fn winner(snapshot: &Snapshot, key: &str) -> Option<(EffectiveSource, bool)> {
    if !supported(key) {
        return None;
    }
    let value = snapshot.enforced.get(key)?.value.as_bool()?;
    if let Some(fixed) = OVERWRITE_LOCAL_SETTINGS.read().unwrap().get(key) {
        return Some((EffectiveSource::Fixed, fixed == "Y"));
    }
    Some((EffectiveSource::Enforced, value))
}

pub(crate) fn current_value(key: &str) -> Option<bool> {
    if !supported(key) {
        return None;
    }
    winner(&super::active_snapshot()?, key).map(|(_, value)| value)
}

pub(super) fn local_option(key: &str) -> Option<String> {
    current_value(key).map(|value| if value { "Y" } else { "N" }.to_owned())
}

pub(super) fn locked(key: &str) -> bool {
    current_value(key).is_some()
}

pub(super) fn report(
    snapshot: &Snapshot,
    key: &str,
) -> Option<(EffectiveSource, Option<serde_json::Value>)> {
    let (source, value) = winner(snapshot, key)?;
    if key == keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING && value {
        return Some((EffectiveSource::SessionDependent, None));
    }
    Some((source, Some(value.into())))
}

#[cfg(feature = "flutter")]
pub(crate) fn automatic_ab_sync_denied() -> bool {
    current_value(keys::OPTION_SYNC_AB_WITH_RECENT_SESSIONS) == Some(false)
}
