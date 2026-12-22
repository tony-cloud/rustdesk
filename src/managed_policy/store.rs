use hbb_common::{bail, config, sodiumoxide::crypto::sign, ResultType};

const MAX_STATE_BYTES: usize = 1024 * 1024;
pub(super) const DISABLED: &[u8] = br#""disabled""#;

// Both the approval attempt and the absence of a policy must still match when
// a response arrives. Older clients kept their identity after local unenrollment.
pub(super) enum BootstrapWrite<'a> {
    Begin(&'a [u8]),
    Recover {
        expected: Option<&'a [u8]>,
        next: &'a [u8],
    },
    Progress {
        expected: &'a [u8],
        next: &'a [u8],
    },
    Enroll {
        expected: &'a [u8],
        record: &'a [u8],
        marker: &'a [u8],
    },
}

impl<'a> BootstrapWrite<'a> {
    fn checked(
        self,
        state: Option<&[u8]>,
        attempt: Option<&[u8]>,
        has_identity: impl FnOnce() -> ResultType<bool>,
    ) -> ResultType<(&'a [u8], Option<&'a [u8]>)> {
        compare(state, None)?;
        match self {
            Self::Begin(next) => {
                compare(attempt, None)?;
                Ok((if has_identity()? { DISABLED } else { next }, None))
            }
            Self::Recover { expected, next } => {
                compare(attempt, expected)?;
                Ok((next, None))
            }
            Self::Progress { expected, next } => {
                compare(attempt, Some(expected))?;
                Ok((next, None))
            }
            Self::Enroll { expected, record, marker } => {
                compare(attempt, Some(expected))?;
                Ok((marker, Some(record)))
            }
        }
    }
}

pub(super) fn bootstrap() -> ResultType<Option<Vec<u8>>> {
    if installed() {
        machine::bootstrap()
    } else {
        Ok(None)
    }
}

pub(super) fn write_bootstrap(change: BootstrapWrite<'_>) -> ResultType<()> {
    if !installed() {
        bail!("Managed policy requires an installed TcDesk desktop client");
    }
    machine::write_bootstrap(change)
}

#[cfg(all(feature = "transport-v1", target_os = "macos"))]
pub(super) use machine::watched_state;

pub(super) fn installed() -> bool {
    if crate::get_app_name() != config::DEFAULT_APP_NAME {
        return false;
    }
    #[cfg(windows)]
    return crate::platform::is_cur_exe_the_installed();
    #[cfg(target_os = "macos")]
    return std::env::current_exe().is_ok_and(|exe| {
        exe.parent()
            == Some(std::path::Path::new(
                "/Applications/TcDesk.app/Contents/MacOS",
            ))
    });
    #[cfg(target_os = "linux")]
    return std::env::current_exe().is_ok_and(|exe| {
        exe == std::path::Path::new("/usr/share/tcdesk/tcdesk")
            || exe == std::path::Path::new("/usr/bin/tcdesk")
    });
}

pub(super) use machine::{
    branding, image_marker, initialize_image_identity, prepare_image, write_branding,
};

#[cfg(windows)]
mod machine {
    use super::{compare, generate_identity, sign, MAX_STATE_BYTES};
    use crate::managed_policy::image;
    use hbb_common::{anyhow::Context, bail, log, ResultType};
    use std::{mem::size_of, ptr::null_mut, sync::Mutex};
    use windows::{
        core::{w, Error, PCWSTR},
        Win32::{
            Foundation::{
                CloseHandle, LocalFree, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
                ERROR_PATH_NOT_FOUND, HANDLE, HLOCAL, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
            },
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                    SDDL_REVISION_1, SE_KERNEL_OBJECT, SE_OBJECT_TYPE, SE_REGISTRY_KEY,
                },
                GetAce, GetSecurityDescriptorControl, GetSecurityDescriptorOwner, IsWellKnownSid,
                WinBuiltinAdministratorsSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACE_HEADER,
                DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
                SECURITY_ATTRIBUTES, SE_DACL_PROTECTED,
            },
            System::{
                Registry::{
                    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegFlushKey, RegGetValueW,
                    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE,
                    KEY_CREATE_SUB_KEY, KEY_READ, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_BINARY,
                    REG_OPTION_NON_VOLATILE, REG_OPTION_OPEN_LINK, REG_SAM_FLAGS,
                    RRF_RT_REG_BINARY,
                },
                Threading::{
                    AddSIDToBoundaryDescriptor, CreateBoundaryDescriptorW, CreateMutexW,
                    CreatePrivateNamespaceW, DeleteBoundaryDescriptor, OpenPrivateNamespaceW,
                    ReleaseMutex, WaitForSingleObject,
                },
            },
        },
    };

    const STATE_KEY: PCWSTR = w!("TonyCloud.TcDesk.ManagedPolicy");
    const STATE_VALUE: PCWSTR = w!("State");
    const BOOTSTRAP: PCWSTR = w!("Bootstrap");
    const BRANDING: PCWSTR = w!("Branding");
    const IMAGE_KEY: PCWSTR = w!("TonyCloud.TcDesk.Instance");
    const IMAGE: PCWSTR = w!("Instance");
    const IDENTITY_KEY: PCWSTR = w!("TonyCloud.TcDesk.PolicyIdentity");
    const IDENTITY_VALUE: PCWSTR = w!("SigningKey");
    const STATE_ACL: PCWSTR = w!("O:BAD:P(A;;KA;;;SY)(A;;KA;;;BA)(A;;KR;;;AU)");
    const IDENTITY_ACL: PCWSTR = w!("O:BAD:P(A;;KA;;;SY)(A;;KA;;;BA)");
    const NAMESPACE_NAME: PCWSTR = w!("TonyCloud.TcDesk.Policy");
    const LOCK_ACL: PCWSTR = w!("O:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)");
    static NAMESPACE_OPEN: Mutex<bool> = Mutex::new(false);

    pub(super) fn read() -> ResultType<Option<Vec<u8>>> {
        match open_store(STATE_KEY, KEY_READ, None, KEY_READ.0)? {
            Some(key) => read_state(&key),
            None => Ok(None),
        }
    }

    pub(super) fn replace(expected: Option<&[u8]>, next: Option<&[u8]>) -> ResultType<()> {
        require_admin()?;
        let _lock = lock()?;
        let flags = KEY_READ | KEY_SET_VALUE;
        let create = next.filter(|_| expected.is_none()).map(|_| STATE_ACL);
        let Some(key) = open_store(STATE_KEY, flags, create, KEY_READ.0)? else {
            return compare(None, expected);
        };
        let current = read_state(&key)?;
        compare(current.as_deref(), expected)?;
        match next {
            Some(bytes) => write_binary(&key, STATE_VALUE, bytes)?,
            None if current.is_some() => {
                unsafe { RegDeleteValueW(key.0, STATE_VALUE) }.ok()?;
            }
            None => return Ok(()),
        }
        unsafe { RegFlushKey(key.0) }
            .ok()
            .context("Failed to sync managed policy registry key")
    }

    pub(in crate::managed_policy) fn branding() -> ResultType<Option<Vec<u8>>> {
        match open_store(STATE_KEY, KEY_READ, None, KEY_READ.0)? {
            Some(key) => read_value(&key, BRANDING),
            None => Ok(None),
        }
    }

    pub(in crate::managed_policy) fn write_branding(
        expected: &[u8],
        bytes: &[u8],
    ) -> ResultType<()> {
        require_admin()?;
        let _lock = lock()?;
        let key = open_store(STATE_KEY, KEY_READ | KEY_SET_VALUE, None, KEY_READ.0)?
            .context("Missing managed policy store")?;
        compare(read_state(&key)?.as_deref(), Some(expected))?;
        write_binary(&key, BRANDING, bytes)?;
        unsafe { RegFlushKey(key.0) }.ok()?;
        Ok(())
    }

    pub(super) fn bootstrap() -> ResultType<Option<Vec<u8>>> {
        match open_store(STATE_KEY, KEY_READ, None, KEY_READ.0)? {
            Some(key) => read_value(&key, BOOTSTRAP),
            None => Ok(None),
        }
    }

    pub(super) fn write_bootstrap(change: super::BootstrapWrite<'_>) -> ResultType<()> {
        require_admin()?;
        let _lock = lock()?;
        let key = open_store(
            STATE_KEY,
            KEY_READ | KEY_SET_VALUE,
            Some(STATE_ACL),
            KEY_READ.0,
        )?
        .context("Failed to open policy bootstrap store")?;
        let (next, record) = change.checked(
            read_state(&key)?.as_deref(),
            read_value(&key, BOOTSTRAP)?.as_deref(),
            || match open_store(IDENTITY_KEY, KEY_READ, None, 0)? {
                Some(identity) => Ok(query_binary(&identity, IDENTITY_VALUE, None)?.is_some()),
                None => Ok(false),
            },
        )?;
        if let Some(record) = record {
            write_binary(&key, STATE_VALUE, record)?;
        }
        write_binary(&key, BOOTSTRAP, next)?;
        unsafe { RegFlushKey(key.0) }.ok()?;
        Ok(())
    }

    pub(in crate::managed_policy) fn image_marker() -> ResultType<Option<Vec<u8>>> {
        match open_store(IMAGE_KEY, KEY_READ, None, KEY_READ.0)? {
            Some(key) => Ok(Some(
                read_value(&key, IMAGE)?.context("Missing TcDesk image marker")?,
            )),
            None => Ok(None),
        }
    }

    fn set_marker(key: &RegistryKey, value: &[u8]) -> ResultType<()> {
        write_binary(key, IMAGE, value)?;
        unsafe { RegFlushKey(key.0) }.ok()?;
        Ok(())
    }

    fn remove_value(key: &RegistryKey, name: PCWSTR) -> ResultType<()> {
        match unsafe { RegDeleteValueW(key.0, name) }.ok() {
            Ok(()) => unsafe { RegFlushKey(key.0) }.ok()?,
            Err(error) if missing(&error) => (),
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    pub(in crate::managed_policy) fn prepare_image() -> ResultType<()> {
        require_admin()?;
        let _lock = lock()?;
        image::require_stopped()?;
        let flags = KEY_READ | KEY_SET_VALUE;
        let instance = open_store(IMAGE_KEY, flags, Some(STATE_ACL), KEY_READ.0)?
            .context("Cannot open the TcDesk instance store")?;
        set_marker(&instance, image::PREPARING)?;
        image::scrub_profiles()?;
        if let Some(state) = open_store(STATE_KEY, flags, None, KEY_READ.0)? {
            remove_value(&state, STATE_VALUE)?;
            remove_value(&state, BOOTSTRAP)?;
            remove_value(&state, BRANDING)?;
        }
        if let Some(key) = open_store(IDENTITY_KEY, flags, None, 0)? {
            remove_value(&key, IDENTITY_VALUE)?;
        }
        set_marker(&instance, image::READY)
    }

    pub(in crate::managed_policy) fn initialize_image_identity() -> ResultType<Vec<u8>> {
        require_admin()?;
        let _lock = lock()?;
        let state = open_store(IMAGE_KEY, KEY_READ | KEY_SET_VALUE, None, KEY_READ.0)?
            .context("Missing TcDesk instance store")?;
        let marker = read_value(&state, IMAGE)?.context("Missing TcDesk image marker")?;
        if marker != image::READY {
            return Ok(marker);
        }
        let uuid = image::seed_host()?;
        set_marker(&state, &uuid)?;
        Ok(uuid)
    }

    pub(super) fn clear(disable: bool) -> ResultType<()> {
        require_admin()?;
        let _lock = lock()?;
        let Some(key) = open_store(
            STATE_KEY,
            KEY_READ | KEY_SET_VALUE,
            disable.then_some(STATE_ACL),
            KEY_READ.0,
        )?
        else {
            return Ok(());
        };
        if disable || query_binary(&key, BOOTSTRAP, None)?.is_some() {
            write_binary(&key, BOOTSTRAP, super::DISABLED)?;
            unsafe { RegFlushKey(key.0) }.ok()?;
        }
        match unsafe { RegDeleteValueW(key.0, STATE_VALUE) }.ok() {
            Ok(()) => unsafe { RegFlushKey(key.0) }
                .ok()
                .context("Failed to sync managed policy registry key"),
            Err(error) if missing(&error) => Ok(()),
            Err(error) => Err(error).context("Failed to clear managed policy state"),
        }?;
        remove_value(&key, BRANDING)
    }

    pub(super) fn identity(create: bool) -> ResultType<sign::SecretKey> {
        require_admin()?;
        let _lock = create.then(lock).transpose()?;
        let flags = if create {
            KEY_READ | KEY_SET_VALUE
        } else {
            KEY_READ
        };
        let Some(key) = open_store(IDENTITY_KEY, flags, create.then_some(IDENTITY_ACL), 0)? else {
            bail!("Managed policy identity has not been created");
        };
        let mut secret = sign::SecretKey([0; sign::SECRETKEYBYTES]);
        match query_binary(&key, IDENTITY_VALUE, Some(&mut secret.0))? {
            Some(size) if size == sign::SECRETKEYBYTES => return Ok(secret),
            Some(_) => bail!("Managed policy identity has an invalid length"),
            None if !create => bail!("Managed policy identity has not been created"),
            None => {}
        }
        let secret = generate_identity()?;
        write_binary(&key, IDENTITY_VALUE, &secret.0)?;
        unsafe { RegFlushKey(key.0) }.ok()?;
        Ok(secret)
    }

    fn require_admin() -> ResultType<()> {
        if !crate::platform::is_root() && !crate::platform::is_elevated(None)? {
            bail!("Changing managed policy or accessing its signing identity requires elevation");
        }
        Ok(())
    }

    struct RegistryKey(HKEY);

    impl Drop for RegistryKey {
        fn drop(&mut self) {
            if let Err(error) = unsafe { RegCloseKey(self.0) }.ok() {
                log::warn!("Failed to close managed policy registry handle: {error}");
            }
        }
    }

    fn open_store(
        name: PCWSTR,
        flags: REG_SAM_FLAGS,
        create: Option<PCWSTR>,
        untrusted_access: u32,
    ) -> ResultType<Option<RegistryKey>> {
        let mut software = HKEY::default();
        let software_flags = if create.is_some() {
            KEY_READ | KEY_CREATE_SUB_KEY
        } else {
            KEY_READ
        };
        unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                w!("Software"),
                Some(REG_OPTION_OPEN_LINK.0),
                software_flags | KEY_WOW64_64KEY,
                &mut software,
            )
        }
        .ok()
        .context("Failed to open the machine software registry")?;
        let software = RegistryKey(software);
        reject_link(&software)?;

        let mut key = HKEY::default();
        let flags = flags | KEY_WOW64_64KEY;
        match unsafe {
            RegOpenKeyExW(
                software.0,
                name,
                Some(REG_OPTION_OPEN_LINK.0),
                flags,
                &mut key,
            )
        }
        .ok()
        {
            Ok(()) => {}
            Err(error) if missing(&error) => {
                let Some(acl) = create else { return Ok(None) };
                let descriptor = SecurityDescriptor::from_sddl(acl)?;
                unsafe {
                    RegCreateKeyExW(
                        software.0,
                        name,
                        None,
                        PCWSTR::null(),
                        REG_OPTION_NON_VOLATILE,
                        flags,
                        Some(&descriptor.attributes()),
                        &mut key,
                        None,
                    )
                }
                .ok()
                .context("Failed to create protected managed policy registry key")?;
            }
            Err(error) => return Err(error).context("Failed to open managed policy registry key"),
        }
        let key = RegistryKey(key);
        reject_link(&key)?;
        verify_security(HANDLE(key.0 .0), SE_REGISTRY_KEY, untrusted_access)?;
        Ok(Some(key))
    }

    fn reject_link(key: &RegistryKey) -> ResultType<()> {
        let mut size = 0;
        match unsafe {
            RegQueryValueExW(
                key.0,
                w!("SymbolicLinkValue"),
                None,
                None,
                None,
                Some(&mut size),
            )
        }
        .ok()
        {
            Err(error) if missing(&error) => Ok(()),
            Err(error) => Err(error).context("Failed to inspect managed policy registry path"),
            Ok(()) => bail!("Managed policy registry paths must not contain symbolic links"),
        }
    }

    fn missing(error: &Error) -> bool {
        error.code() == ERROR_FILE_NOT_FOUND.to_hresult()
    }

    fn query_binary(
        key: &RegistryKey,
        value: PCWSTR,
        buffer: Option<&mut [u8]>,
    ) -> ResultType<Option<usize>> {
        let mut size = buffer.as_ref().map_or(0, |buffer| buffer.len() as u32);
        let pointer = buffer.map(|buffer| buffer.as_mut_ptr().cast());
        match unsafe {
            RegGetValueW(
                key.0,
                PCWSTR::null(),
                value,
                RRF_RT_REG_BINARY,
                None,
                pointer,
                Some(&mut size),
            )
        }
        .ok()
        {
            Ok(()) => Ok(Some(size as usize)),
            Err(error) if missing(&error) => Ok(None),
            Err(error) => Err(error).context("Failed to read managed policy registry value"),
        }
    }

    fn read_state(key: &RegistryKey) -> ResultType<Option<Vec<u8>>> {
        read_value(key, STATE_VALUE)
    }

    fn read_value(key: &RegistryKey, value: PCWSTR) -> ResultType<Option<Vec<u8>>> {
        let Some(size) = query_binary(key, value, None)? else {
            return Ok(None);
        };
        if size > MAX_STATE_BYTES {
            bail!("Managed policy state is too large");
        }
        let mut bytes = vec![0; size];
        let Some(size) = query_binary(key, value, Some(&mut bytes))? else {
            return Ok(None);
        };
        bytes.truncate(size);
        Ok(Some(bytes))
    }

    fn write_binary(key: &RegistryKey, value: PCWSTR, bytes: &[u8]) -> ResultType<()> {
        unsafe { RegSetValueExW(key.0, value, None, REG_BINARY, Some(bytes)) }
            .ok()
            .context("Failed to write managed policy registry value")
    }

    struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

    impl SecurityDescriptor {
        fn from_sddl(sddl: PCWSTR) -> ResultType<Self> {
            let mut descriptor = Self(PSECURITY_DESCRIPTOR::default());
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl,
                    SDDL_REVISION_1,
                    &mut descriptor.0,
                    None,
                )
            }?;
            Ok(descriptor)
        }

        fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0 .0,
                bInheritHandle: false.into(),
            }
        }
    }

    impl Drop for SecurityDescriptor {
        fn drop(&mut self) {
            if !self.0 .0.is_null() {
                unsafe { LocalFree(Some(HLOCAL(self.0 .0))) };
            }
        }
    }

    fn trusted_sid(sid: PSID) -> bool {
        !sid.0.is_null()
            && unsafe {
                IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
                    || IsWellKnownSid(sid, WinLocalSystemSid).as_bool()
            }
    }

    fn verify_security(
        handle: HANDLE,
        kind: SE_OBJECT_TYPE,
        untrusted_access: u32,
    ) -> ResultType<()> {
        let mut descriptor = SecurityDescriptor(PSECURITY_DESCRIPTOR::default());
        let mut owner = PSID::default();
        let mut dacl = null_mut();
        unsafe {
            GetSecurityInfo(
                handle,
                kind,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                Some(&mut dacl),
                None,
                Some(&mut descriptor.0),
            )
        }
        .ok()
        .context("Failed to read managed policy security descriptor")?;
        if !trusted_sid(owner) || dacl.is_null() {
            bail!("Managed policy must be owned by Administrators or SYSTEM and have a restricted ACL");
        }
        let (mut control, mut revision) = (0, 0);
        unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) }?;
        if control & SE_DACL_PROTECTED.0 == 0 {
            bail!("Managed policy must have a protected ACL");
        }
        for index in 0..unsafe { (*dacl).AceCount } {
            let mut ace = null_mut();
            unsafe { GetAce(dacl, index.into(), &mut ace) }?;
            let header = unsafe { &*ace.cast::<ACE_HEADER>() };
            if header.AceType != 0 || usize::from(header.AceSize) < size_of::<ACCESS_ALLOWED_ACE>()
            {
                bail!("Managed policy ACL has an unsupported access rule");
            }
            let ace = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
            let sid = PSID(std::ptr::addr_of!(ace.SidStart).cast_mut().cast());
            if !trusted_sid(sid) && ace.Mask & !untrusted_access != 0 {
                bail!("Managed policy ACL grants excessive access");
            }
        }
        Ok(())
    }

    struct MutationLock {
        handle: HANDLE,
        acquired: bool,
    }

    impl Drop for MutationLock {
        fn drop(&mut self) {
            if self.acquired {
                if let Err(error) = unsafe { ReleaseMutex(self.handle) } {
                    log::warn!("Failed to release managed policy lock: {error}");
                }
            }
            if let Err(error) = unsafe { CloseHandle(self.handle) } {
                log::warn!("Failed to close managed policy lock: {error}");
            }
        }
    }

    struct Boundary(HANDLE);

    impl Drop for Boundary {
        fn drop(&mut self) {
            unsafe { DeleteBoundaryDescriptor(self.0) };
        }
    }

    fn ensure_namespace(descriptor: &SecurityDescriptor) -> ResultType<()> {
        let mut initialized = NAMESPACE_OPEN.lock().unwrap();
        if *initialized {
            return Ok(());
        }

        let mut admin = PSID::default();
        let mut defaulted = false.into();
        unsafe { GetSecurityDescriptorOwner(descriptor.0, &mut admin, &mut defaulted) }?;
        let boundary = unsafe { CreateBoundaryDescriptorW(NAMESPACE_NAME, 0) };
        if boundary.is_invalid() {
            return Err(Error::from_win32()).context("Failed to create managed policy boundary");
        }
        let mut boundary = Boundary(boundary);
        unsafe { AddSIDToBoundaryDescriptor(&mut boundary.0, admin) }
            .context("Failed to restrict the managed policy boundary")?;

        let attributes = descriptor.attributes();
        for _ in 0..3 {
            let namespace = unsafe {
                CreatePrivateNamespaceW(Some(&attributes), boundary.0 .0, NAMESPACE_NAME)
            };
            if !namespace.is_invalid() {
                // Keep the namespace handle open for this process's lifetime. Closing it
                // between mutations could split concurrent writers across namespaces.
                *initialized = true;
                return Ok(());
            }
            let error = Error::from_win32();
            if error.code() != ERROR_ALREADY_EXISTS.to_hresult() {
                return Err(error).context("Failed to create managed policy namespace");
            }

            let namespace = unsafe { OpenPrivateNamespaceW(boundary.0 .0, NAMESPACE_NAME) };
            if !namespace.is_invalid() {
                *initialized = true;
                return Ok(());
            }
            let error = Error::from_win32();
            if !missing(&error) && error.code() != ERROR_PATH_NOT_FOUND.to_hresult() {
                return Err(error).context("Failed to open managed policy namespace");
            }
        }
        bail!("Managed policy namespace disappeared during initialization");
    }

    fn lock() -> ResultType<MutationLock> {
        let descriptor = SecurityDescriptor::from_sddl(LOCK_ACL)?;
        ensure_namespace(&descriptor)?;
        let handle = unsafe {
            CreateMutexW(
                Some(&descriptor.attributes()),
                false,
                w!("TonyCloud.TcDesk.Policy\\Mutation"),
            )
        }
        .context("Failed to open managed policy lock")?;
        let mut lock = MutationLock {
            handle,
            acquired: false,
        };
        verify_security(handle, SE_KERNEL_OBJECT, 0)?;
        match unsafe { WaitForSingleObject(handle, 10_000) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => lock.acquired = true,
            WAIT_TIMEOUT => bail!("Timed out waiting for the managed policy lock"),
            _ => return Err(Error::from_win32()).context("Failed to lock managed policy"),
        }
        Ok(lock)
    }
}

// The staged installer runs outside the installed directory. Only expose the
// installation decision to that process, never the rest of the machine policy.
#[cfg(windows)]
pub(crate) fn installation_disabled() -> bool {
    if config::is_disable_installation() {
        return true;
    }
    if crate::get_app_name() != config::DEFAULT_APP_NAME {
        return false;
    }
    let check = || -> ResultType<bool> {
        let Some(bytes) = machine::read()? else {
            return Ok(false);
        };
        if serde_json::from_slice::<super::Pending>(&bytes).is_ok() {
            return Ok(false);
        }
        if !installed() {
            super::image::startup(false);
        }
        let snapshot = serde_json::from_slice::<super::Record>(&bytes)?.verify()?;
        let key = "disable-installation";
        Ok(snapshot.disposition == super::Disposition::Active
            && snapshot
                .enforced
                .get(key)
                .or_else(|| snapshot.defaults.get(key))
                .is_some_and(|setting| setting.value.as_bool() == Some(true)))
    };
    check().unwrap_or_else(|err| {
        hbb_common::log::error!("Cannot verify installation policy: {err}");
        true
    })
}

pub(super) fn read() -> ResultType<Option<Vec<u8>>> {
    if installed() {
        machine::read()
    } else {
        Ok(None)
    }
}

pub(super) fn replace(expected: Option<&[u8]>, next: Option<&[u8]>) -> ResultType<()> {
    if !installed() {
        bail!("Managed policy requires an installed TcDesk desktop client");
    }
    if next.is_some_and(|bytes| bytes.len() > MAX_STATE_BYTES) {
        bail!("Managed policy state is too large");
    }
    machine::replace(expected, next)
}

pub(super) fn clear(disable: bool) -> ResultType<()> {
    if !installed() {
        bail!("Managed policy requires an installed TcDesk desktop client");
    }
    machine::clear(disable)
}

pub(super) fn identity(create: bool) -> ResultType<sign::SecretKey> {
    if !installed() {
        bail!("Managed policy requires an installed TcDesk desktop client");
    }
    machine::identity(create)
}

fn generate_identity() -> ResultType<sign::SecretKey> {
    hbb_common::sodiumoxide::init()
        .map_err(|_| hbb_common::anyhow::anyhow!("Failed to initialize policy cryptography"))?;
    Ok(sign::gen_keypair().1)
}

fn compare(current: Option<&[u8]>, expected: Option<&[u8]>) -> ResultType<()> {
    if current != expected {
        bail!("Managed policy state changed during the operation");
    }
    Ok(())
}

#[cfg(unix)]
mod machine {
    use super::{compare, generate_identity, sign, MAX_STATE_BYTES};
    use crate::managed_policy::image;
    use hbb_common::{anyhow::Context, bail, libc, log, ResultType};
    use std::{
        ffi::{CStr, CString},
        fs::{File, Permissions},
        io::{self, Read, Write},
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::fs::{MetadataExt, PermissionsExt},
        },
    };

    #[cfg(target_os = "linux")]
    const DIRECTORIES: &[&CStr] = &[name(b"etc\0"), name(b"tcdesk\0")];
    #[cfg(target_os = "macos")]
    const DIRECTORIES: &[&CStr] = &[
        name(b"private\0"),
        name(b"var\0"),
        name(b"db\0"),
        name(b"tcdesk\0"),
    ];
    const STATE: &CStr = name(b"managed-policy.json\0");
    const IMAGE: &CStr = name(b"tcdesk-instance-id\0");
    const BOOTSTRAP: &CStr = name(b"policy-bootstrap.json\0");
    const BRANDING: &CStr = name(b"managed-branding.json\0");
    const IDENTITY: &CStr = name(b"policy-identity.key\0");
    const LOCK: &CStr = name(b"managed-policy.lock\0");
    const DIRECTORY_FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY;

    const fn name(bytes: &'static [u8]) -> &'static CStr {
        match CStr::from_bytes_with_nul(bytes) {
            Ok(name) => name,
            Err(_) => panic!("Invalid managed policy path component"),
        }
    }

    pub(super) fn read() -> ResultType<Option<Vec<u8>>> {
        match directory(false)? {
            Some(directory) => read_state(&directory),
            None => Ok(None),
        }
    }

    pub(super) fn replace(expected: Option<&[u8]>, next: Option<&[u8]>) -> ResultType<()> {
        require_root()?;
        let Some(directory) = directory(next.is_some() && expected.is_none())? else {
            return compare(None, expected);
        };
        let _lock = lock(&directory)?;
        let current = read_state(&directory)?;
        compare(current.as_deref(), expected)?;
        match next {
            Some(bytes) => write_file(&directory, STATE, bytes, 0o644)?,
            None if current.is_some() => remove_at(&directory, STATE)?,
            None => return Ok(()),
        }
        directory
            .sync_all()
            .context("Failed to sync managed policy directory")
    }

    pub(in crate::managed_policy) fn branding() -> ResultType<Option<Vec<u8>>> {
        match directory(false)? {
            Some(directory) => read_value(&directory, BRANDING),
            None => Ok(None),
        }
    }

    pub(in crate::managed_policy) fn write_branding(
        expected: &[u8],
        bytes: &[u8],
    ) -> ResultType<()> {
        require_root()?;
        let directory = directory(false)?.context("Missing managed policy store")?;
        let _lock = lock(&directory)?;
        compare(read_state(&directory)?.as_deref(), Some(expected))?;
        write_file(&directory, BRANDING, bytes, 0o644)?;
        directory.sync_all()?;
        Ok(())
    }

    pub(super) fn bootstrap() -> ResultType<Option<Vec<u8>>> {
        match directory(false)? {
            Some(directory) => read_value(&directory, BOOTSTRAP),
            None => Ok(None),
        }
    }

    pub(super) fn write_bootstrap(change: super::BootstrapWrite<'_>) -> ResultType<()> {
        require_root()?;
        let directory = directory(true)?.context("Failed to open policy bootstrap store")?;
        let _lock = lock(&directory)?;
        let (next, record) = change.checked(
            read_state(&directory)?.as_deref(),
            read_value(&directory, BOOTSTRAP)?.as_deref(),
            || Ok(open_file(&directory, IDENTITY)?.is_some()),
        )?;
        if let Some(record) = record {
            write_file(&directory, STATE, record, 0o644)?;
        }
        write_file(&directory, BOOTSTRAP, next, 0o644)?;
        directory.sync_all()?;
        Ok(())
    }

    // Existing policy directories may be private to root. Ordinary installations
    // must not need access to them merely to determine whether cloning is enabled.
    fn image_directory() -> ResultType<File> {
        let mut parent = open_at(None, name(b"/\0"), DIRECTORY_FLAGS, 0)?;
        for component in &DIRECTORIES[..DIRECTORIES.len() - 1] {
            parent = open_at(Some(&parent), component, DIRECTORY_FLAGS, 0)?;
            verify_protected(&parent, &parent.metadata()?)?;
        }
        Ok(parent)
    }

    pub(in crate::managed_policy) fn image_marker() -> ResultType<Option<Vec<u8>>> {
        read_value(&image_directory()?, IMAGE)
    }

    fn set_marker(directory: &File, value: &[u8]) -> ResultType<()> {
        write_file(directory, IMAGE, value, 0o644)?;
        directory.sync_all()?;
        Ok(())
    }

    pub(in crate::managed_policy) fn prepare_image() -> ResultType<()> {
        require_root()?;
        image::require_stopped()?;
        let directory = directory(true)?.context("Cannot open the TcDesk machine state")?;
        let _lock = lock(&directory)?;
        let instance = image_directory()?;
        set_marker(&instance, image::PREPARING)?;
        image::scrub_profiles()?;
        for name in [STATE, BOOTSTRAP, IDENTITY, BRANDING] {
            if open_file(&directory, name)?.is_some() {
                remove_at(&directory, name)?;
            }
        }
        directory.sync_all()?;
        set_marker(&instance, image::READY)
    }

    pub(in crate::managed_policy) fn initialize_image_identity() -> ResultType<Vec<u8>> {
        require_root()?;
        let directory = directory(false)?.context("Missing TcDesk machine state")?;
        let _lock = lock(&directory)?;
        let instance = image_directory()?;
        let marker = read_value(&instance, IMAGE)?.context("Missing TcDesk image marker")?;
        if marker != image::READY {
            return Ok(marker);
        }
        let uuid = image::seed_host()?;
        set_marker(&instance, &uuid)?;
        Ok(uuid)
    }

    pub(super) fn clear(disable: bool) -> ResultType<()> {
        require_root()?;
        let Some(directory) = directory(disable)? else {
            return Ok(());
        };
        let _lock = lock(&directory)?;
        if disable || open_file(&directory, BOOTSTRAP)?.is_some() {
            write_file(&directory, BOOTSTRAP, super::DISABLED, 0o644)?;
            directory.sync_all()?;
        }
        if open_state(&directory)?.is_some() {
            remove_at(&directory, STATE)?;
            directory
                .sync_all()
                .context("Failed to sync managed policy directory")?;
        }
        if open_file(&directory, BRANDING)?.is_some() {
            remove_at(&directory, BRANDING)?;
            directory.sync_all()?;
        }
        Ok(())
    }

    pub(super) fn identity(create: bool) -> ResultType<sign::SecretKey> {
        require_root()?;
        let Some(directory) = directory(create)? else {
            bail!("Managed policy identity has not been created");
        };
        if !create {
            return read_identity(&directory);
        }
        let _lock = lock(&directory)?;
        match read_identity(&directory) {
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => {}
            result => return result,
        }
        let key = generate_identity()?;
        write_file(&directory, IDENTITY, &key.0, 0o600)?;
        directory.sync_all()?;
        Ok(key)
    }

    fn require_root() -> ResultType<()> {
        if unsafe { libc::geteuid() } != 0 {
            bail!("Changing managed policy or accessing its signing identity requires root");
        }
        Ok(())
    }

    fn lock(directory: &File) -> ResultType<File> {
        let lock = open_at(Some(directory), LOCK, libc::O_RDWR | libc::O_CREAT, 0o600)
            .context("Failed to open managed policy lock")?;
        let metadata = lock.metadata()?;
        verify_file(&lock, &metadata)?;
        if metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 {
            bail!("Managed policy lock must be accessible only to root");
        }
        // Keep the lock inode in place so all processes serialize on the same file.
        loop {
            match check(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result.context("Failed to lock managed policy")?,
            }
            break;
        }

        Ok(lock)
    }

    fn directory(create: bool) -> ResultType<Option<File>> {
        let mut parent = open_at(None, name(b"/\0"), DIRECTORY_FLAGS, 0)?;
        verify_protected(&parent, &parent.metadata()?)?;
        for (index, &name) in DIRECTORIES.iter().enumerate() {
            let mut created = false;
            let child = match open_at(Some(&parent), name, DIRECTORY_FLAGS, 0) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if !create || index + 1 != DIRECTORIES.len() {
                        return Ok(None);
                    }
                    let result = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o755) };
                    match check(result) {
                        Ok(()) => created = true,
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(error) => {
                            return Err(error).context("Failed to create managed policy directory")
                        }
                    }
                    open_at(Some(&parent), name, DIRECTORY_FLAGS, 0)
                }
                result => result,
            }
            .with_context(|| format!("Failed to open managed policy directory {name:?}"))?;
            verify_protected(&child, &child.metadata()?)?;
            if created {
                child.set_permissions(Permissions::from_mode(0o755))?;
                parent.sync_all()?;
            }
            parent = child;
        }
        Ok(Some(parent))
    }

    fn open_at(
        parent: Option<&File>,
        name: &CStr,
        flags: i32,
        mode: libc::mode_t,
    ) -> io::Result<File> {
        let fd = unsafe {
            libc::openat(
                parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                mode as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn verify_protected(file: &File, metadata: &std::fs::Metadata) -> ResultType<()> {
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            bail!("Managed policy paths must be owned by root and writable only by root");
        }
        #[cfg(target_os = "macos")]
        verify_acl(file)?;
        #[cfg(target_os = "linux")]
        let _ = file;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn verify_acl(file: &File) -> ResultType<()> {
        use std::{ffi::c_void, ptr::null_mut};

        const ACL_TYPE_EXTENDED: i32 = 0x100;
        extern "C" {
            fn acl_get_fd_np(fd: i32, acl_type: i32) -> *mut c_void;
            fn acl_free(acl: *mut c_void) -> i32;
        }

        // Darwin ACL grants can give write access without changing the mode bits.
        let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
        if acl == null_mut() {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENOENT) {
                return Ok(());
            }
            return Err(error).context("Failed to inspect managed policy ACL");
        }
        check(unsafe { acl_free(acl) })?;
        bail!("Managed policy paths must have no extended ACL");
    }

    fn verify_file(file: &File, metadata: &std::fs::Metadata) -> ResultType<()> {
        if !metadata.is_file() || metadata.nlink() > 1 {
            bail!("Managed policy files must be regular files with no additional hard links");
        }
        verify_protected(file, metadata)
    }

    fn open_state(directory: &File) -> ResultType<Option<File>> {
        open_file(directory, STATE)
    }

    fn open_file(directory: &File, name: &CStr) -> ResultType<Option<File>> {
        let file = match open_at(Some(directory), name, libc::O_RDONLY, 0) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result.context("Failed to open managed policy state")?,
        };
        verify_file(&file, &file.metadata()?)?;
        Ok(Some(file))
    }

    fn read_state(directory: &File) -> ResultType<Option<Vec<u8>>> {
        read_value(directory, STATE)
    }

    fn read_value(directory: &File, name: &CStr) -> ResultType<Option<Vec<u8>>> {
        let Some(file) = open_file(directory, name)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take((MAX_STATE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_STATE_BYTES {
            bail!("Managed policy state is too large");
        }
        Ok(Some(bytes))
    }

    #[cfg(all(feature = "transport-v1", target_os = "macos"))]
    pub(in crate::managed_policy) fn watched_state()
        -> ResultType<(crate::platform::transport_v1::macos_sources::vnode::Vnodes, Option<Vec<u8>>)>
    {
        use crate::platform::transport_v1::macos_sources::vnode::{Kind, Vnodes};

        let mut watch = Vnodes::new()?;
        let root = name(b"/\0");
        let file = open_at(None, root, DIRECTORY_FLAGS, 0)?;
        watch.pin(root, file, Kind::Directory)?;
        verify_protected(watch.last()?, &watch.last()?.metadata()?)?;
        for (index, &component) in DIRECTORIES.iter().enumerate() {
            let file = match open_at(Some(watch.last()?), component, DIRECTORY_FLAGS, 0) {
                Err(error) if error.kind() == io::ErrorKind::NotFound && index + 1 == DIRECTORIES.len() => {
                    watch.watch_policy_parent(Some(component))?;
                    return Ok((watch, None));
                }
                result => result?,
            };
            watch.pin(component, file, Kind::Directory)?;
            verify_protected(watch.last()?, &watch.last()?.metadata()?)?;
        }
        if let Some(file) = open_state(watch.last()?)? {
            watch.watch_policy_parent(None)?;
            watch.pin(STATE, file, Kind::Policy)?;
            verify_file(watch.last()?, &watch.last()?.metadata()?)?;
            let mut bytes = Vec::new();
            watch.last()?.take((MAX_STATE_BYTES + 1) as u64).read_to_end(&mut bytes)?;
            if bytes.len() > MAX_STATE_BYTES {
                bail!("Managed policy state is too large");
            }
            Ok((watch, Some(bytes)))
        } else {
            watch.watch_policy_parent(Some(STATE))?;
            Ok((watch, None))
        }
    }

    fn read_identity(directory: &File) -> ResultType<sign::SecretKey> {
        let mut file = open_at(Some(directory), IDENTITY, libc::O_RDONLY, 0)
            .context("Failed to open managed policy identity")?;
        let metadata = file.metadata()?;
        verify_file(&file, &metadata)?;
        if metadata.mode() & 0o777 != 0o600 || metadata.len() != sign::SECRETKEYBYTES as u64 {
            bail!("Managed policy identity must be a valid key accessible only to root");
        }
        let mut key = sign::SecretKey([0; sign::SECRETKEYBYTES]);
        file.read_exact(&mut key.0)?;
        Ok(key)
    }

    fn write_file(directory: &File, target: &CStr, bytes: &[u8], mode: u32) -> ResultType<()> {
        let name = CString::new(format!(".managed-policy-{}", uuid::Uuid::new_v4().simple()))?;
        let mut file = open_at(
            Some(directory),
            &name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )?;
        let result = (|| -> ResultType<()> {
            file.write_all(bytes)?;
            file.set_permissions(Permissions::from_mode(mode))?;
            verify_file(&file, &file.metadata()?)?;
            file.sync_all()?;
            check(unsafe {
                libc::renameat(
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    directory.as_raw_fd(),
                    target.as_ptr(),
                )
            })?;
            Ok(())
        })();
        if result.is_err() {
            if let Err(error) = remove_at(directory, &name) {
                log::warn!("Failed to remove temporary managed policy state: {error}");
            }
        }
        result.context("Failed to replace managed policy state")
    }

    fn remove_at(directory: &File, name: &CStr) -> io::Result<()> {
        check(unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) })
    }

    fn check(result: i32) -> io::Result<()> {
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_cannot_replace_local_decisions_or_legacy_identities() {
        let begin = || BootstrapWrite::Begin(b"attempt");
        assert_eq!(
            begin().checked(None, None, || Ok(true)).unwrap().0,
            DISABLED
        );
        assert!(begin().checked(None, Some(DISABLED), || Ok(false)).is_err());
        let enroll = || BootstrapWrite::Enroll {
            expected: b"attempt",
            record: b"approved",
            marker: b"enrolled",
        };
        assert!(enroll().checked(None, Some(DISABLED), || Ok(true)).is_err());
        assert!(enroll()
            .checked(Some(b"local"), Some(b"attempt"), || Ok(true))
            .is_err());
        assert_eq!(
            enroll()
                .checked(None, Some(b"attempt"), || Ok(true))
                .unwrap(),
            (b"enrolled".as_slice(), Some(b"approved".as_slice()))
        );
    }
}
