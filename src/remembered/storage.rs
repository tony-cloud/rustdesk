//! Blocking OS-profile storage shared by the GUI and CLI.

use super::Signed;
use hbb_common::{
    anyhow::{anyhow, ensure},
    sodiumoxide::{crypto::sign, utils::memzero},
    ResultType,
};

#[cfg(target_os = "linux")]
#[path = "storage/linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "storage/macos.rs"]
mod platform;
#[cfg(target_os = "windows")]
#[path = "storage/windows.rs"]
mod platform;
#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod platform {
    use super::*;

    pub fn load(_: &str) -> ResultType<Option<Vec<u8>>> {
        Err(anyhow!(UNAVAILABLE))
    }

    pub fn save(_: &str, _: &[u8]) -> ResultType<()> {
        Err(anyhow!(UNAVAILABLE))
    }

    pub fn forget(_: &str) -> ResultType<()> {
        Err(anyhow!(UNAVAILABLE))
    }
}

const SERVICE: &str = "org.tonycloud.tcdesk.remembered.v1";
const UNAVAILABLE: &str = "Could not access secure storage for remembered connections";
const INVALID: &str = "Invalid remembered connection in secure storage";

pub(crate) struct Record {
    pub management_id: String,
    pub handle: String,
    pub secret_key: sign::SecretKey,
}

pub(crate) fn supported() -> bool {
    #[cfg(target_os = "linux")]
    return std::path::Path::new(platform::TOOL).is_file();
    #[cfg(not(target_os = "linux"))]
    cfg!(any(target_os = "macos", target_os = "windows"))
}

// The target is the controller's digest of the authenticated identities, mode and scope.
fn slot(target: &str, kind: &str) -> ResultType<String> {
    ensure!(
        target.len() == 64
            && target
                .bytes()
                .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')),
        "Invalid remembered connection target"
    );
    Ok(format!("{kind}.{target}"))
}

pub(crate) fn save(target: &str, value: &Record) -> ResultType<()> {
    let key = slot(target, "client")?;
    let mut bytes = encode(target, value)?;
    let result = platform::save(&key, &bytes);
    memzero(&mut bytes);
    result
}

pub(crate) fn load(target: &str) -> ResultType<Option<Record>> {
    let Some(mut bytes) = platform::load(&slot(target, "client")?)? else {
        return Ok(None);
    };
    let record = decode(target, &bytes);
    memzero(&mut bytes);
    record.map(Some)
}

pub(crate) fn forget(target: &str) -> ResultType<()> {
    platform::forget(&slot(target, "client")?)
}

// A pending revocation survives removal of the handle and private key.
pub(crate) fn save_pending(target: &str, signed: &Signed) -> ResultType<()> {
    platform::save(
        &slot(target, "revoke")?,
        &serde_json::to_vec(&(target, signed))?,
    )
}

pub(crate) fn pending(target: &str) -> ResultType<Option<Signed>> {
    let Some(bytes) = platform::load(&slot(target, "revoke")?)? else {
        return Ok(None);
    };
    let (stored_target, signed): (String, Signed) =
        serde_json::from_slice(&bytes).map_err(|_| anyhow!(INVALID))?;
    ensure!(stored_target == target, INVALID);
    Ok(Some(signed))
}

pub(crate) fn clear_pending(target: &str) -> ResultType<()> {
    platform::forget(&slot(target, "revoke")?)
}

fn encode(target: &str, value: &Record) -> ResultType<Vec<u8>> {
    ensure!(
        !value.management_id.is_empty() && !value.handle.is_empty(),
        INVALID
    );
    Ok(serde_json::to_vec(&(
        target,
        &value.management_id,
        &value.handle,
        value.secret_key.as_ref(),
    ))?)
}

fn decode(target: &str, bytes: &[u8]) -> ResultType<Record> {
    let (stored_target, management_id, handle, mut secret): (String, String, String, Vec<u8>) =
        serde_json::from_slice(bytes).map_err(|_| anyhow!(INVALID))?;
    let secret_key = sign::SecretKey::from_slice(&secret);
    memzero(&mut secret);
    ensure!(
        stored_target == target && !management_id.is_empty() && !handle.is_empty(),
        INVALID
    );
    Ok(Record {
        management_id,
        handle,
        secret_key: secret_key.ok_or_else(|| anyhow!(INVALID))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembered_key_and_handle_are_bound_to_the_authenticated_target() {
        let target = "a".repeat(64);
        let (public_key, secret_key) = sign::keypair_from_seed(&sign::Seed([7; sign::SEEDBYTES]));
        let record = Record {
            management_id: "management-id".into(),
            handle: "test-handle".into(),
            secret_key,
        };
        let bytes = encode(&target, &record).unwrap();
        let loaded = decode(&target, &bytes).unwrap();
        assert_eq!(loaded.secret_key.public_key(), public_key);
        assert_eq!(loaded.management_id, record.management_id);
        assert_eq!(loaded.handle, record.handle);
        assert!(decode(&"b".repeat(64), &bytes).is_err());
    }

    #[test]
    fn rejects_legacy_or_incomplete_credentials_without_disclosing_them() {
        let target = "c".repeat(64);
        let short_key = serde_json::to_vec(&(&target, "id", "test-handle", [1, 2])).unwrap();
        for bytes in [b"legacy-password".as_slice(), &short_key] {
            assert_eq!(decode(&target, bytes).err().unwrap().to_string(), INVALID);
        }
    }
}
