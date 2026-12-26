use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    config::Config,
    sha2::{Digest, Sha256},
    ResultType,
};
use std::{
    fmt, fs,
    io::{ErrorKind, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Mutex,
};
use uuid::Uuid;

static PIN_WRITES: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug)]
pub(crate) struct PinMismatch {
    endpoint: SocketAddr,
    previous: [u8; 32],
}

impl fmt::Display for PinMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "LAN host identity changed for {}. Verify the new identity before forgetting the saved host.",
            self.endpoint
        )
    }
}

impl std::error::Error for PinMismatch {}

pub(crate) fn check(endpoint: SocketAddr, id: &str, public_key: &[u8; 32]) -> ResultType<bool> {
    Pin::new(&Config::path("lan-pins"), endpoint)?.check(id, public_key)
}

pub(crate) fn accept(endpoint: SocketAddr, id: &str, public_key: &[u8; 32]) -> ResultType<()> {
    let _guard = PIN_WRITES.lock().unwrap();
    Pin::new(&Config::path("lan-pins"), endpoint)?.accept(id, public_key)
}

pub(crate) fn forget(endpoint: SocketAddr) -> ResultType<()> {
    let _guard = PIN_WRITES.lock().unwrap();
    Pin::new(&Config::path("lan-pins"), endpoint)?.forget()
}

pub(crate) fn forget_changed(endpoint: SocketAddr, previous: &PinMismatch) -> ResultType<()> {
    let _guard = PIN_WRITES.lock().unwrap();
    Pin::new(&Config::path("lan-pins"), endpoint)?.forget_changed(previous)
}

struct Pin {
    endpoint: SocketAddr,
    path: PathBuf,
}

impl Pin {
    fn new(dir: &Path, mut endpoint: SocketAddr) -> ResultType<Self> {
        ensure!(dir.is_absolute(), "Could not locate the LAN trust directory");
        match dir.symlink_metadata() {
            Ok(meta) => ensure!(meta.is_dir(), "Invalid LAN trust directory"),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if let SocketAddr::V6(addr) = endpoint {
            if let Some(ip) = addr.ip().to_ipv4_mapped() {
                endpoint = SocketAddr::new(ip.into(), addr.port());
            }
        }
        let path = dir.join(hex::encode(Sha256::digest(endpoint.to_string())));
        Ok(Self { endpoint, path })
    }

    fn digest(&self, id: &str, public_key: &[u8; 32]) -> ResultType<[u8; 32]> {
        ensure!(!id.is_empty(), "Missing LAN host ID");
        Ok(Sha256::new()
            .chain_update(Sha256::digest(self.endpoint.to_string()))
            .chain_update(public_key)
            .chain_update(id)
            .finalize()
            .into())
    }

    fn read(&self) -> ResultType<Option<[u8; 32]>> {
        match self.path.symlink_metadata() {
            Ok(meta) => ensure!(meta.is_file() && meta.len() == 32, "Invalid LAN host pin"),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        fs::read(&self.path)?
            .try_into()
            .map(Some)
            .map_err(|_| anyhow!("Invalid LAN host pin"))
    }

    fn check(&self, id: &str, public_key: &[u8; 32]) -> ResultType<bool> {
        let expected = self.digest(id, public_key)?;
        let Some(previous) = self.read()? else {
            return Ok(false);
        };
        if previous != expected {
            return Err(PinMismatch {
                endpoint: self.endpoint,
                previous,
            }
            .into());
        }
        Ok(true)
    }

    fn accept(&self, id: &str, public_key: &[u8; 32]) -> ResultType<()> {
        if self.check(id, public_key)? {
            return Ok(());
        }
        let dir = self.path.parent().context("Missing LAN trust directory")?;
        fs::create_dir_all(dir)?;
        let temp = dir.join(format!("{}.tmp", Uuid::new_v4()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let result = (|| -> ResultType<()> {
            file.write_all(&self.digest(id, public_key)?)?;
            file.sync_all()?;
            drop(file);
            // Another window may have approved a different identity since the prompt.
            match fs::hard_link(&temp, &self.path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    ensure!(self.check(id, public_key)?, "LAN host pin disappeared");
                }
                Err(e) => return Err(e.into()),
            }
            Ok(())
        })();
        fs::remove_file(temp)?;
        result
    }

    fn forget_changed(&self, mismatch: &PinMismatch) -> ResultType<()> {
        ensure!(
            self.endpoint == mismatch.endpoint && self.read()? == Some(mismatch.previous),
            "The saved LAN host changed. Reconnect to review it."
        );
        self.forget()
    }

    fn forget(&self) -> ResultType<()> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            result => result.map_err(Into::into),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_trust_is_bound_to_endpoint_id_and_key() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let pin = Pin::new(&dir, "192.168.1.2:21118".parse().unwrap()).unwrap();
        let mapped = Pin::new(&dir, "[::ffff:192.168.1.2]:21118".parse().unwrap()).unwrap();
        let other = Pin::new(&dir, "192.168.1.2:21119".parse().unwrap()).unwrap();
        assert!(!pin.check("host", &[1; 32]).unwrap());
        pin.accept("host", &[1; 32]).unwrap();
        assert!(mapped.check("host", &[1; 32]).unwrap());
        let error = pin.check("changed", &[1; 32]).unwrap_err();
        let mismatch = error.downcast_ref::<PinMismatch>().unwrap();
        assert!(pin.accept("host", &[2; 32]).is_err());
        assert!(pin.check("host", &[1; 32]).unwrap());
        assert!(!other.check("host", &[1; 32]).unwrap());
        other.accept("host", &[2; 32]).unwrap();
        pin.forget_changed(mismatch).unwrap();
        assert!(!pin.check("host", &[1; 32]).unwrap());
        pin.accept("changed", &[1; 32]).unwrap();
        assert!(pin.forget_changed(mismatch).is_err());
        assert!(pin.check("changed", &[1; 32]).unwrap());
        assert!(other.check("host", &[2; 32]).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn damaged_lan_pin_requires_explicit_reset() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let pin = Pin::new(&dir, "192.168.1.2:21118".parse().unwrap()).unwrap();
        pin.accept("host", &[1; 32]).unwrap();
        fs::write(&pin.path, b"truncated").unwrap();
        assert!(pin.check("host", &[1; 32]).is_err());
        assert!(pin.accept("host", &[1; 32]).is_err());
        pin.forget().unwrap();
        pin.accept("host", &[2; 32]).unwrap();
        assert!(pin.check("host", &[2; 32]).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_lan_approvals_cannot_replace_each_other() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let pin = Pin::new(&dir, "192.168.1.2:21118".parse().unwrap()).unwrap();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| pin.accept("host", &[1; 32]));
            let second = pin.accept("host", &[2; 32]);
            let first = first.join().unwrap();
            assert_ne!(first.is_ok(), second.is_ok());
            let winner = if first.is_ok() { 1 } else { 2 };
            assert!(pin.check("host", &[winner; 32]).unwrap());
        });
        fs::remove_dir_all(dir).unwrap();
    }
}
