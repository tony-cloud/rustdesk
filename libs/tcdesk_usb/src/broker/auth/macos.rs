use super::{denied, protected};
use std::{
    ffi::OsString,
    fs, io,
    mem::size_of,
    os::unix::{ffi::OsStringExt, fs::MetadataExt, io::AsRawFd},
    path::{Path, PathBuf},
};
use tokio::net::UnixStream;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AuditToken([u32; 8]);

#[link(name = "bsm")]
extern "C" {
    fn audit_token_to_pid(token: AuditToken) -> i32;
    fn audit_token_to_pidversion(token: AuditToken) -> i32;
    fn audit_token_to_euid(token: AuditToken) -> u32;
    fn audit_token_to_asid(token: AuditToken) -> u32;
}

#[link(name = "Security", kind = "framework")]
extern "C" {
    fn SessionGetInfo(session: u32, id: *mut u32, flags: *mut u32) -> i32;
}

const BUNDLE: &str = "/Applications/TcDesk.app";
const GUI: &str = "/Applications/TcDesk.app/Contents/MacOS/TcDesk";
const SERVICE: &str = "/Applications/TcDesk.app/Contents/MacOS/service";

fn image(pid: i32) -> io::Result<PathBuf> {
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    if len <= 0 {
        return Err(denied());
    }
    path.truncate(len as usize);
    let path = PathBuf::from(OsString::from_vec(path));
    if !path.starts_with(BUNDLE) {
        return Err(denied());
    }
    for component in path.ancestors().take_while(|p| p.starts_with(BUNDLE)) {
        protected(component)?;
    }
    Ok(path)
}

pub(super) fn service(pid: i32) -> io::Result<()> {
    let path = image(pid)?;
    if path != Path::new(SERVICE) && path != Path::new(GUI) {
        return Err(denied());
    }
    Ok(())
}

#[derive(Clone, PartialEq)]
pub(super) struct Session {
    uid: u32,
    pid: i32,
    version: i32,
    login: u32,
}

impl Session {
    pub(super) fn from_peer(socket: &UnixStream) -> io::Result<Self> {
        let mut token = AuditToken::default();
        let mut len = size_of::<AuditToken>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERTOKEN,
                std::ptr::addr_of_mut!(token).cast(),
                &mut len,
            )
        } != 0
            || len as usize != size_of::<AuditToken>()
        {
            return Err(denied());
        }
        Ok(Self {
            uid: unsafe { audit_token_to_euid(token) },
            pid: unsafe { audit_token_to_pid(token) },
            version: unsafe { audit_token_to_pidversion(token) },
            login: unsafe { audit_token_to_asid(token) },
        })
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        const GRAPHIC: u32 = 0x0010;
        const REMOTE: u32 = 0x1000;
        let mut id = 0;
        let mut flags = 0;
        if self.uid == 0
            || self.pid <= 0
            || matches!(self.login, 0 | u32::MAX)
            || self.uid != fs::metadata("/dev/console")?.uid()
            || image(self.pid)? != Path::new(GUI)
            || unsafe { SessionGetInfo(self.login, &mut id, &mut flags) } != 0
            || id != self.login
            || flags & (GRAPHIC | REMOTE) != GRAPHIC
        {
            return Err(denied());
        }
        Ok(())
    }
}
