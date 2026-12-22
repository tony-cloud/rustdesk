use super::{anyhow, ResultType, SERVICE, UNAVAILABLE};
use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};

const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

pub(super) fn load(key: &str) -> ResultType<Option<Vec<u8>>> {
    match get_generic_password(SERVICE, key) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
        Err(_) => Err(anyhow!(UNAVAILABLE)),
    }
}

pub(super) fn save(key: &str, bytes: &[u8]) -> ResultType<()> {
    set_generic_password(SERVICE, key, bytes).map_err(|_| anyhow!(UNAVAILABLE))
}

pub(super) fn forget(key: &str) -> ResultType<()> {
    match delete_generic_password(SERVICE, key) {
        Ok(()) => Ok(()),
        Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
        Err(_) => Err(anyhow!(UNAVAILABLE)),
    }
}
