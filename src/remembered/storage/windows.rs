use super::{anyhow, ensure, ResultType, INVALID, SERVICE, UNAVAILABLE};
use std::{io, ptr, slice};
use winapi::{
    shared::winerror::ERROR_NOT_FOUND,
    um::wincred::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_MAX_CREDENTIAL_BLOB_SIZE,
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    },
};

fn target(key: &str) -> Vec<u16> {
    format!("{SERVICE}/{key}\0").encode_utf16().collect()
}

fn missing() -> bool {
    io::Error::last_os_error().raw_os_error() == Some(ERROR_NOT_FOUND as i32)
}

pub(super) fn load(key: &str) -> ResultType<Option<Vec<u8>>> {
    let name = target(key);
    let mut credential = ptr::null_mut();
    unsafe {
        if CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) == 0 {
            return if missing() {
                Ok(None)
            } else {
                Err(anyhow!(UNAVAILABLE))
            };
        }
        let blob = (*credential).CredentialBlob;
        let len = (*credential).CredentialBlobSize;
        let bytes = if blob.is_null() || len == 0 || len > CRED_MAX_CREDENTIAL_BLOB_SIZE {
            Err(anyhow!(INVALID))
        } else {
            Ok(Some(slice::from_raw_parts(blob, len as usize).to_vec()))
        };
        CredFree(credential.cast());
        bytes
    }
}

pub(super) fn save(key: &str, bytes: &[u8]) -> ResultType<()> {
    ensure!(
        bytes.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize,
        INVALID
    );
    let mut name = target(key);
    let mut credential: CREDENTIALW = unsafe { std::mem::zeroed() };
    credential.Type = CRED_TYPE_GENERIC;
    credential.TargetName = name.as_mut_ptr();
    credential.CredentialBlobSize = bytes.len() as u32;
    credential.CredentialBlob = bytes.as_ptr().cast_mut();
    credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
    ensure!(unsafe { CredWriteW(&mut credential, 0) } != 0, UNAVAILABLE);
    Ok(())
}

pub(super) fn forget(key: &str) -> ResultType<()> {
    let name = target(key);
    let deleted = unsafe { CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0) };
    ensure!(deleted != 0 || missing(), UNAVAILABLE);
    Ok(())
}
