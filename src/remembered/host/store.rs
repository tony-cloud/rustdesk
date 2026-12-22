use super::super::{crypto, valid_nonce, valid_uuid, Advertisement, Attempt};
use crate::{
    managed_policy::delivery::device_password::signing_key,
    trusted_devices::config::personal_password_digest,
};
use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    config::Config,
    sodiumoxide::{
        crypto::{hash::sha256, secretbox},
        utils,
    },
    ResultType,
};
use serde_derive::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

const DAY: i64 = 86_400;
const MAX_BYTES: usize = 1024 * 1024;
static STORE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Generations {
    pub reset: i64,
    pub personal: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Token {
    pub management_id: String,
    pub source: String,
    pub access_generation: i64,
    binding: [u8; 32],
    verifier: [u8; 32],
    created: i64,
    last_used: i64,
}

fn binding(host: &Advertisement, attempt: &Attempt) -> ResultType<[u8; 32]> {
    // Only the stable identity and resource scope survive the login challenge.
    let bytes = serde_json::to_vec(&(
        &host.peer_id,
        &host.peer_public_key,
        &host.authority,
        &host.enrollment_id,
        &host.peer_guid,
        &attempt.client_id,
        &attempt.client_public_key,
        &attempt.proof_public_key,
        &attempt.mode,
        &attempt.scope,
    ))?;
    Ok(sha256::hash(&bytes).0)
}

fn verifier(handle: &str) -> ResultType<[u8; 32]> {
    ensure!(valid_nonce(handle), "Invalid remembered connection");
    Ok(sha256::hash(handle.as_bytes()).0)
}

impl Token {
    fn current(&self, now: i64) -> bool {
        self.created <= self.last_used
            && self.last_used <= now
            && now < self.created.saturating_add(30 * DAY)
            && now < self.last_used.saturating_add(7 * DAY)
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    generations: Generations,
    pending_sync: bool,
    personal: Option<[u8; 32]>,
    tokens: Vec<Token>,
}

impl State {
    fn refresh(&mut self, personal: Option<[u8; 32]>) -> ResultType<bool> {
        if self.personal == personal {
            return Ok(false);
        }
        self.generations.personal = self
            .generations
            .personal
            .checked_add(1)
            .context("Personal password generation exhausted")?;
        self.tokens.retain(|token| token.source != "personal");
        self.personal = personal;
        self.pending_sync = true;
        Ok(true)
    }

    fn clear(&mut self) -> ResultType<Generations> {
        self.generations.reset = self
            .generations
            .reset
            .checked_add(1)
            .context("Remembered connection generation exhausted")?;
        self.tokens.clear();
        self.pending_sync = true;
        Ok(self.generations)
    }

    fn check(&self, gens: Generations, source: &str) -> ResultType<()> {
        ensure!(
            self.generations.reset == gens.reset
                && (source == "managed"
                    || (source == "personal"
                        && self.personal.is_some()
                        && self.generations.personal == gens.personal)),
            "Remembered access has changed"
        );
        Ok(())
    }

    fn token(&mut self, gens: Generations, id: &str, now: i64) -> ResultType<&mut Token> {
        let index = self
            .tokens
            .iter()
            .position(|token| token.management_id == id && token.current(now))
            .context("Remembered connection expired or revoked")?;
        self.check(gens, &self.tokens[index].source)?;
        Ok(&mut self.tokens[index])
    }

    fn verify(
        &mut self,
        host: &Advertisement,
        attempt: &Attempt,
        gens: Generations,
        handle: &str,
        now: i64,
    ) -> ResultType<Token> {
        ensure!(
            attempt.action == "use" && attempt.destination == "client",
            "Invalid remembered connection"
        );
        let id = attempt
            .management_id
            .as_deref()
            .context("Missing remembered connection")?;
        let token = self.token(gens, id, now)?;
        ensure!(
            token.binding == binding(host, attempt)?
                && utils::memcmp(&token.verifier, &verifier(handle)?),
            "Invalid remembered connection"
        );
        Ok(token.clone())
    }

    fn insert(&mut self, token: Token, gens: Generations) -> ResultType<()> {
        self.check(gens, &token.source)?;
        self.tokens
            .retain(|record| record.last_used > token.created || record.current(token.created));
        ensure!(
            !self
                .tokens
                .iter()
                .any(|item| item.management_id == token.management_id),
            "Remembered connection already registered"
        );
        self.tokens.push(token);
        Ok(())
    }
}

pub(super) fn snapshot() -> ResultType<Generations> {
    transaction(false, |state| Ok(state.generations))
}

pub(super) fn pending_sync() -> ResultType<bool> {
    transaction(false, |state| Ok(state.pending_sync))
}

pub(super) fn synced(gens: Generations) -> ResultType<()> {
    transaction(true, |state| {
        ensure!(state.generations == gens, "Remembered access has changed");
        state.pending_sync = false;
        Ok(())
    })
}

pub(super) fn clear() -> ResultType<Generations> {
    transaction(true, State::clear)
}

pub(super) fn issue(
    host: &Advertisement,
    attempt: &Attempt,
    gens: Generations,
    source: &str,
    access_generation: i64,
    management_id: &str,
    handle: &str,
) -> ResultType<()> {
    ensure!(
        attempt.action == "remember"
            && attempt.destination == "client"
            && attempt.management_id.is_none()
            && valid_uuid(management_id)
            && (source != "managed" || host.authority.is_some()),
        "Invalid remembered connection request"
    );
    let now = chrono::Utc::now().timestamp();
    let token = Token {
        management_id: management_id.into(),
        source: source.into(),
        access_generation,
        binding: binding(host, attempt)?,
        verifier: verifier(handle)?,
        created: now,
        last_used: now,
    };
    transaction(true, |state| state.insert(token, gens))
}

pub(super) fn verify(
    host: &Advertisement,
    attempt: &Attempt,
    gens: Generations,
    handle: &str,
) -> ResultType<Token> {
    transaction(false, |state| {
        state.verify(host, attempt, gens, handle, chrono::Utc::now().timestamp())
    })
}

fn validate(gens: Generations, token: &Token, touch: bool) -> ResultType<()> {
    transaction(touch, |state| {
        let now = chrono::Utc::now().timestamp();
        let current = state.token(gens, &token.management_id, now)?;
        ensure!(
            current.binding == token.binding && utils::memcmp(&current.verifier, &token.verifier),
            "Remembered connection replaced"
        );
        if touch {
            current.last_used = now;
        }
        Ok(())
    })
}

pub(super) fn touch(gens: Generations, token: &Token) -> ResultType<()> {
    validate(gens, token, true)
}

pub(super) fn revalidate(gens: Generations, token: &Token) -> ResultType<()> {
    validate(gens, token, false)
}

pub(super) fn invalidate(management_id: &str) -> ResultType<()> {
    transaction(true, |state| {
        state
            .tokens
            .retain(|token| token.management_id != management_id);
        Ok(())
    })
}

fn path() -> PathBuf {
    Config::path("remembered-host-v2")
}

pub(crate) fn password_change<T>(apply: impl FnOnce() -> ResultType<T>) -> ResultType<T> {
    if matches!(path().try_exists(), Ok(false)) {
        return apply();
    }
    // A lost host key must not prevent the owner from changing the password.
    // Admission independently verifies the encrypted state and the current password.
    let _guard = STORE_LOCK.lock().unwrap();
    let store = Store::current();
    let before = personal_password_digest();
    let result = apply()?;
    let refreshed = store.and_then(|store| {
        let mut state = store
            .read()?
            .context("Missing remembered connection state")?;
        // If the two config copies disagreed before sync, discard personal access.
        let mut changed = state.refresh(before.unwrap_or(None))?;
        changed |= state.refresh(personal_password_digest()?)?;
        if changed {
            store.write(&state)?;
        }
        Ok(())
    });
    if refreshed.is_err() {
        hbb_common::throttled_log!(
            std::time::Duration::from_secs(30),
            warn,
            "Could not update remembered access after a password change. Check the host profile and identity."
        );
    }
    Ok(result)
}

fn transaction<T>(write: bool, apply: impl FnOnce(&mut State) -> ResultType<T>) -> ResultType<T> {
    let _guard = STORE_LOCK.lock().unwrap();
    let store = Store::current()?;
    let personal = personal_password_digest()?;
    let mut state = match store.read()? {
        Some(mut state) => {
            if state.refresh(personal)? {
                store.write(&state)?;
            }
            state
        }
        None => {
            let state = State {
                personal,
                ..State::default()
            };
            store.write(&state)?;
            state
        }
    };
    let result = apply(&mut state)?;
    if write {
        store.write(&state)?;
    }
    Ok(result)
}

struct Store {
    path: PathBuf,
    key: secretbox::Key,
    _lock: File,
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(hbb_common::libc::O_NOFOLLOW | hbb_common::libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options
            .share_mode(0)
            .custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    options
}

#[cfg(unix)]
fn private_file(path: &Path, lock: bool) -> ResultType<File> {
    Ok(options()
        .read(true)
        .write(true)
        .create(true)
        .create_new(!lock)
        .truncate(false)
        .open(path)?)
}

#[cfg(windows)]
fn private_file(path: &Path, lock: bool) -> ResultType<File> {
    use std::os::windows::{ffi::OsStrExt, io::FromRawHandle};
    use windows::{
        core::{Owned, PCWSTR},
        Win32::{
            Foundation::{GENERIC_READ, GENERIC_WRITE, HLOCAL},
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
            },
            Storage::FileSystem::{
                CreateFileW, CREATE_NEW, FILE_FLAG_OPEN_REPARSE_POINT, OPEN_ALWAYS,
            },
        },
    };
    let sid = crate::platform::current_process_user_sid_string()?;
    let acl: Vec<_> = format!("D:P(A;;FA;;;{sid})\0").encode_utf16().collect();
    let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(acl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
        let _descriptor = Owned::new(HLOCAL(descriptor.0));
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let handle = CreateFileW(
            PCWSTR(path.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            Default::default(),
            Some(&attributes),
            if lock { OPEN_ALWAYS } else { CREATE_NEW },
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )?;
        Ok(File::from_raw_handle(handle.0))
    }
}

fn check_file(file: &File) -> ResultType<()> {
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Invalid remembered connection file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.uid() == unsafe { hbb_common::libc::geteuid() }
                && metadata.mode() & 0o077 == 0
                && metadata.nlink() == 1,
            "Unsafe remembered connection file permissions"
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            metadata.file_attributes()
                & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT.0
                == 0,
            "Invalid remembered connection file"
        );
    }
    Ok(())
}

impl Store {
    fn current() -> ResultType<Self> {
        crypto()?;
        let secret = signing_key().context("Host identity unavailable")?;
        let mut digest = sha256::State::new();
        digest.update(b"TcDesk/remember/v2/host-storage\0");
        digest.update(&secret.0);
        Self::open(path(), secretbox::Key(digest.finalize().0))
    }

    fn open(path: PathBuf, key: secretbox::Key) -> ResultType<Self> {
        let parent = path.parent().context("Missing host profile")?;
        let metadata = fs::symlink_metadata(parent)?;
        ensure!(metadata.is_dir(), "Invalid host profile");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                metadata.uid() == unsafe { hbb_common::libc::geteuid() }
                    && metadata.mode() & 0o022 == 0,
                "Unsafe host profile permissions"
            );
        }
        // Keep a separate lock inode across atomic replacements.
        let lock = private_file(&path.with_extension("lock"), true)?;
        check_file(&lock)?;
        #[cfg(unix)]
        {
            use hbb_common::libc;
            use std::os::fd::AsRawFd;
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(Self {
            path,
            key,
            _lock: lock,
        })
    }

    fn read(&self) -> ResultType<Option<State>> {
        let file = match options().read(true).open(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        check_file(&file)?;
        let mut data = Vec::new();
        file.take((MAX_BYTES + 1) as u64).read_to_end(&mut data)?;
        ensure!(
            data.len() <= MAX_BYTES && data.len() > secretbox::NONCEBYTES,
            "Invalid remembered connection state"
        );
        let (nonce, ciphertext) = data.split_at(secretbox::NONCEBYTES);
        let nonce =
            secretbox::Nonce::from_slice(nonce).context("Invalid remembered connection nonce")?;
        let plain = secretbox::open(ciphertext, &nonce, &self.key).map_err(|_| {
            anyhow!("Cannot open remembered connections. Check the host profile and restore the original host identity.")
        })?;
        let state = serde_json::from_slice(&plain)
            .map_err(|_| anyhow!("Invalid remembered connection state"))?;
        Ok(Some(state))
    }

    fn write(&self, state: &State) -> ResultType<()> {
        let nonce = secretbox::gen_nonce();
        let ciphertext = secretbox::seal(&serde_json::to_vec(state)?, &nonce, &self.key);
        ensure!(
            nonce.0.len() + ciphertext.len() <= MAX_BYTES,
            "Remembered connection store is full"
        );
        let temp = self
            .path
            .with_extension(uuid::Uuid::new_v4().simple().to_string());
        let mut file = private_file(&temp, false)?;
        let result = (|| -> ResultType<()> {
            check_file(&file)?;
            file.write_all(&nonce.0)?;
            file.write_all(&ciphertext)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, &self.path)?;
            Ok(())
        })();
        if let Err(error) = result {
            fs::remove_file(&temp)
                .context("Cannot remove temporary remembered connection state")?;
            return Err(error);
        }
        #[cfg(unix)]
        File::open(self.path.parent().context("Missing host profile")?)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HANDLE: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    fn connection(source: &str) -> (Advertisement, Attempt, Token) {
        let host = Advertisement {
            nonce: "challenge".into(),
            peer_id: "host".into(),
            peer_public_key: "host-key".into(),
            authority: Some("https://example.org".into()),
            enrollment_id: Some("enrollment".into()),
            peer_guid: Some(uuid::Uuid::new_v4().to_string()),
        };
        let id = uuid::Uuid::new_v4().to_string();
        let attempt = Attempt {
            challenge: "challenge".into(),
            client_id: "device".into(),
            client_public_key: "device-key".into(),
            proof_public_key: "proof-key".into(),
            session_id: "7".into(),
            mode: "desktop".into(),
            scope: "display".into(),
            action: "use".into(),
            destination: "client".into(),
            management_id: Some(id.clone()),
        };
        let token = Token {
            management_id: id,
            source: source.into(),
            access_generation: 1,
            binding: binding(&host, &attempt).unwrap(),
            verifier: verifier(HANDLE).unwrap(),
            created: DAY,
            last_used: DAY,
        };
        (host, attempt, token)
    }

    #[test]
    fn client_proof_is_scoped_and_expires_after_idle_or_absolute_limit() {
        let (host, mut attempt, mut token) = connection("managed");
        let mut state = State::default();
        let gens = state.generations;
        state.insert(token.clone(), gens).unwrap();
        assert!(state
            .verify(&host, &attempt, gens, HANDLE, 8 * DAY - 1)
            .is_ok());
        assert!(state
            .verify(&host, &attempt, gens, HANDLE, 8 * DAY)
            .is_err());
        token.last_used = 30 * DAY;
        let mut state = State {
            tokens: vec![token],
            ..State::default()
        };
        let time = 31 * DAY;
        assert!(state.verify(&host, &attempt, gens, HANDLE, time).is_err());
        assert!(state
            .verify(&host, &attempt, gens, HANDLE, time - 1)
            .is_ok());
        let invalid_handle = crate::remembered::random_nonce().unwrap();
        assert!(state
            .verify(&host, &attempt, gens, &invalid_handle, time - 1)
            .is_err());
        attempt.proof_public_key = "different-key".into();
        assert!(state
            .verify(&host, &attempt, gens, HANDLE, time - 1)
            .is_err());
        attempt.proof_public_key = "proof-key".into();
        attempt.mode = "files".into();
        assert!(state
            .verify(&host, &attempt, gens, HANDLE, time - 1)
            .is_err());
    }

    #[test]
    fn changing_then_restoring_password_revokes_only_personal_access() {
        let (host, attempt, personal) = connection("personal");
        let (other, request, managed) = connection("managed");
        let mut state = State {
            personal: Some([1; 32]),
            ..State::default()
        };
        let gens = state.generations;
        state.insert(personal.clone(), gens).unwrap();
        state.insert(managed, gens).unwrap();
        state.refresh(None).unwrap();
        state.refresh(Some([1; 32])).unwrap();
        assert!(state.insert(personal, gens).is_err());
        assert!(state
            .verify(&host, &attempt, state.generations, HANDLE, DAY)
            .is_err());
        assert!(state.verify(&other, &request, gens, HANDLE, DAY).is_ok());
    }

    #[test]
    fn offline_reset_survives_restart_and_rejects_pending_issuance() -> ResultType<()> {
        crypto()?;
        let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory)?;
        let path = directory.join("verifiers");
        let open = || Store::open(path.clone(), secretbox::Key([42; 32]));
        let (host, attempt, token) = connection("managed");
        let mut state = State::default();
        let old = state.generations;
        state.insert(token.clone(), old)?;
        open()?.write(&state)?;
        let mut state = open()?.read()?.unwrap();
        state.verify(&host, &attempt, old, HANDLE, DAY)?;
        let next = state.clear()?;
        open()?.write(&state)?;
        let mut state = open()?.read()?.unwrap();
        assert!(state.pending_sync && state.generations == next);
        assert!(state.verify(&host, &attempt, next, HANDLE, DAY).is_err());
        assert!(state.insert(token, old).is_err());
        fs::write(&path, [0; 64])?;
        assert!(open()?.read().is_err());
        fs::remove_dir_all(directory)?;
        Ok(())
    }
}
