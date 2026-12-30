use super::{check, denied};
use std::{
    ffi::OsString,
    fs, io,
    mem::size_of,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle},
    },
    ptr::{addr_of_mut, null, null_mut},
    sync::Arc,
};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use usb_tunnel_proto::BoxStream;
use windows_sys::{
    core::w,
    Win32::{
        Foundation::{
            CompareObjectHandles, LocalFree, ERROR_PIPE_BUSY, HANDLE, INVALID_HANDLE_VALUE,
            STILL_ACTIVE,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                SDDL_REVISION_1, SE_KERNEL_OBJECT,
            },
            EqualSid, GetTokenInformation, IsWellKnownSid, TokenStatistics, TokenUser,
            WinLocalSystemSid, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_STATISTICS, TOKEN_USER,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_READ_ATTRIBUTES, FILE_READ_DATA,
            FILE_WRITE_DATA, OPEN_EXISTING, READ_CONTROL, SECURITY_IDENTIFICATION,
            SECURITY_SQOS_PRESENT, SYNCHRONIZE,
        },
        System::{
            Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, WaitNamedPipeW},
            RemoteDesktop::{
                ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
            },
            Services::{
                CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx,
                SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
                SERVICE_STATUS_PROCESS,
            },
            Threading::{
                GetCurrentProcess, GetExitCodeProcess, OpenProcess, OpenProcessToken,
                QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    },
};

const PIPE: &str = r"\\.\pipe\TcDesk-USB-v1";

fn pipe(first: bool) -> io::Result<NamedPipeServer> {
    // Interactive users only need data, attributes, READ_CONTROL and SYNCHRONIZE.
    // GENERIC_WRITE would also grant FILE_CREATE_PIPE_INSTANCE.
    let mut descriptor = null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("O:SYD:P(A;;GA;;;SY)(A;;0x00120083;;;IU)"),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let result = unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(PIPE, addr_of_mut!(attrs).cast())
    };
    unsafe { LocalFree(descriptor) };
    result
}

fn service_pid() -> io::Result<u32> {
    let scm = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
    if scm.is_null() {
        return Err(denied());
    }
    let service = unsafe { OpenServiceW(scm, w!("TcDesk"), SERVICE_QUERY_STATUS) };
    unsafe { CloseServiceHandle(scm) };
    if service.is_null() {
        return Err(denied());
    }
    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut needed = 0;
    let ok = unsafe {
        QueryServiceStatusEx(
            service,
            SC_STATUS_PROCESS_INFO,
            addr_of_mut!(status).cast(),
            size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        )
    };
    unsafe { CloseServiceHandle(service) };
    if ok == 0 || status.dwCurrentState != SERVICE_RUNNING || status.dwProcessId == 0 {
        return Err(denied());
    }
    Ok(status.dwProcessId)
}

fn open_service_pipe(name: &str) -> io::Result<OwnedHandle> {
    let wide: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
    let open = || unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE,
            0,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            null_mut(),
        )
    };
    let mut raw = open();
    for _ in 0..4 {
        if raw != INVALID_HANDLE_VALUE
            || io::Error::last_os_error().raw_os_error() != Some(ERROR_PIPE_BUSY as i32)
            || unsafe { WaitNamedPipeW(wide.as_ptr(), 100) } == 0
        {
            break;
        }
        raw = open();
    }
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut pid = 0;
    if unsafe { GetNamedPipeServerProcessId(raw, &mut pid) } == 0 || pid != service_pid()? {
        return Err(denied());
    }
    let mut owner = null_mut();
    let mut descriptor = null_mut();
    if unsafe {
        GetSecurityInfo(
            raw,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    } != 0
    {
        return Err(denied());
    }
    let system = !owner.is_null() && unsafe { IsWellKnownSid(owner, WinLocalSystemSid) } != 0;
    unsafe { LocalFree(descriptor) };
    if !system {
        return Err(denied());
    }
    Ok(handle)
}

pub(in crate::broker) async fn connect() -> io::Result<BoxStream> {
    let handle = check(|| open_service_pipe(PIPE)).await?;
    let client = unsafe { NamedPipeClient::from_raw_handle(handle.into_raw_handle())? };
    Ok(Box::new(client))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_local_named_pipe_cannot_impersonate_the_installed_service() {
        let name = format!(r"\\.\pipe\TcDesk-USB-test-{}", std::process::id());
        let _server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .unwrap();
        assert_eq!(
            open_service_pipe(&name).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}

// TOKEN_USER points into its own buffer. Keep it aligned and at a stable address.
struct User(Box<[usize; 16]>);

impl User {
    fn from_token(token: OwnedHandle) -> io::Result<Self> {
        let mut buffer = Box::new([0usize; 16]);
        let mut needed = 0;
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size_of::<[usize; 16]>() as u32,
                &mut needed,
            )
        } == 0
        {
            return Err(denied());
        }
        Ok(Self(buffer))
    }

    fn from_process(handle: HANDLE) -> io::Result<Self> {
        let mut token = null_mut();
        if unsafe { OpenProcessToken(handle, TOKEN_QUERY, &mut token) } == 0 {
            return Err(denied());
        }
        Self::from_token(unsafe { OwnedHandle::from_raw_handle(token) })
    }

    fn sid(&self) -> PSID {
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn system(&self) -> bool {
        unsafe { IsWellKnownSid(self.sid(), WinLocalSystemSid) != 0 }
    }
}

pub(in crate::broker) struct Listener(NamedPipeServer);

pub(in crate::broker) fn bind() -> io::Result<Listener> {
    if !User::from_process(unsafe { GetCurrentProcess() })?.system() {
        return Err(denied());
    }
    Ok(Listener(pipe(true)?))
}

impl Listener {
    pub(in crate::broker) async fn accept(&mut self) -> io::Result<(BoxStream, Caller)> {
        self.0.connect().await?;
        let socket = std::mem::replace(&mut self.0, pipe(false)?);
        check(move || {
            let caller = Caller::verify(&socket)?;
            Ok((Box::new(socket) as BoxStream, caller))
        })
        .await
    }
}

#[derive(Clone)]
pub(in crate::broker) struct Caller {
    process: Arc<OwnedHandle>,
    session: u32,
    login: (u32, i32),
}

impl Caller {
    pub(in crate::broker) fn matches(&self, other: &Self) -> bool {
        self.login == other.login
            && self.session == other.session
            && unsafe {
                CompareObjectHandles(self.process.as_raw_handle(), other.process.as_raw_handle())
                    != 0
            }
    }

    fn verify(socket: &NamedPipeServer) -> io::Result<Self> {
        let mut pid = 0;
        if unsafe { GetNamedPipeClientProcessId(socket.as_raw_handle(), &mut pid) } == 0 {
            return Err(denied());
        }
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            return Err(denied());
        }
        let process = Arc::new(unsafe { OwnedHandle::from_raw_handle(raw) });
        let mut session = 0;
        let mut image = vec![0u16; 32768];
        let mut len = image.len() as u32;
        if unsafe { ProcessIdToSessionId(pid, &mut session) } == 0
            || unsafe { QueryFullProcessImageNameW(raw, 0, image.as_mut_ptr(), &mut len) } == 0
            || fs::canonicalize(OsString::from_wide(&image[..len as usize]))?
                != fs::canonicalize(std::env::current_exe()?)?
        {
            return Err(denied());
        }
        let login = Self::console_login(raw, session)?;
        Ok(Self {
            process,
            session,
            login,
        })
    }

    fn console_login(raw: HANDLE, session: u32) -> io::Result<(u32, i32)> {
        let mut code = 0;
        let mut token = null_mut();
        if matches!(session, 0 | u32::MAX)
            || session != unsafe { WTSGetActiveConsoleSessionId() }
            || unsafe { GetExitCodeProcess(raw, &mut code) } == 0
            || code != STILL_ACTIVE as u32
            || unsafe { WTSQueryUserToken(session, &mut token) } == 0
        {
            return Err(denied());
        }
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut stats = TOKEN_STATISTICS::default();
        let mut needed = 0;
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenStatistics,
                addr_of_mut!(stats).cast(),
                size_of::<TOKEN_STATISTICS>() as u32,
                &mut needed,
            )
        } == 0
        {
            return Err(denied());
        }
        let console = User::from_token(token)?;
        let peer = User::from_process(raw)?;
        // The installed service starts --server as SYSTEM in the console session.
        if !peer.system() && unsafe { EqualSid(peer.sid(), console.sid()) } == 0 {
            return Err(denied());
        }
        Ok((
            stats.AuthenticationId.LowPart,
            stats.AuthenticationId.HighPart,
        ))
    }

    pub(in crate::broker) async fn active(&self) -> bool {
        let caller = self.clone();
        check(move || Self::console_login(caller.process.as_raw_handle(), caller.session))
            .await
            .is_ok_and(|login| login == self.login)
    }
}
