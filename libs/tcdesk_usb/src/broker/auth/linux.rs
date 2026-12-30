use super::{denied, protected};
use dbus::{
    blocking::{stdintf::org_freedesktop_dbus::Properties, Connection},
    Path as ObjectPath,
};
use std::{fs, io, os::unix::fs::MetadataExt, time::Duration};
use tokio::net::UnixStream;

const LOGIN: &str = "org.freedesktop.login1";
const SYSTEMD: &str = "org.freedesktop.systemd1";
const TIMEOUT: Duration = Duration::from_millis(250);

pub(super) fn service(pid: i32) -> io::Result<()> {
    // An ordinary user cannot necessarily inspect /proc/<root pid>/exe.
    let bus = Connection::new_system().map_err(io::Error::other)?;
    let manager = bus.with_proxy(SYSTEMD, "/org/freedesktop/systemd1", TIMEOUT);
    let (unit,): (ObjectPath<'static>,) = manager
        .method_call(
            "org.freedesktop.systemd1.Manager",
            "GetUnit",
            ("tcdesk.service",),
        )
        .map_err(io::Error::other)?;
    let main: u32 = bus
        .with_proxy(SYSTEMD, unit, TIMEOUT)
        .get("org.freedesktop.systemd1.Service", "MainPID")
        .map_err(io::Error::other)?;
    if main != pid as u32 {
        return Err(denied());
    }
    Ok(())
}

#[derive(Clone, PartialEq)]
pub(super) struct Session {
    pid: u32,
    uid: u32,
    login: ObjectPath<'static>,
}

fn console(bus: &Connection) -> io::Result<ObjectPath<'static>> {
    let (id, session): (String, ObjectPath<'static>) = bus
        .with_proxy(LOGIN, "/org/freedesktop/login1/seat/seat0", TIMEOUT)
        .get("org.freedesktop.login1.Seat", "ActiveSession")
        .map_err(io::Error::other)?;
    if id.is_empty() {
        return Err(denied());
    }
    Ok(session)
}

impl Session {
    pub(super) fn from_peer(socket: &UnixStream) -> io::Result<Self> {
        let cred = socket.peer_cred()?;
        let pid = cred.pid().filter(|pid| *pid > 0).ok_or_else(denied)? as u32;
        if cred.uid() == 0 {
            return Err(denied());
        }
        let bus = Connection::new_system().map_err(io::Error::other)?;
        let login = console(&bus)?;
        // The daemon starts --server as the seat user through sudo. It stays
        // in the service cgroup instead of the user's logind session scope.
        let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
        if !cgroup
            .lines()
            .any(|line| line == "0::/system.slice/tcdesk.service")
            || cgroup != fs::read_to_string("/proc/self/cgroup")?
        {
            let (peer,): (ObjectPath<'static>,) = bus
                .with_proxy(LOGIN, "/org/freedesktop/login1", TIMEOUT)
                .method_call("org.freedesktop.login1.Manager", "GetSessionByPID", (pid,))
                .map_err(io::Error::other)?;
            if peer != login {
                return Err(denied());
            }
        }
        Ok(Self {
            pid,
            uid: cred.uid(),
            login,
        })
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        let expected = fs::canonicalize("/usr/bin/tcdesk")?;
        for component in expected.ancestors() {
            protected(component)?;
        }
        let installed = fs::metadata(expected)?;
        let running = fs::metadata(format!("/proc/{}/exe", self.pid))?;
        if (installed.dev(), installed.ino()) != (running.dev(), running.ino()) {
            return Err(denied());
        }
        let bus = Connection::new_system().map_err(io::Error::other)?;
        if console(&bus)? != self.login {
            return Err(denied());
        }
        let session = bus.with_proxy(LOGIN, &self.login, TIMEOUT);
        let (uid, _): (u32, ObjectPath<'static>) = session
            .get("org.freedesktop.login1.Session", "User")
            .map_err(io::Error::other)?;
        let class: String = session
            .get("org.freedesktop.login1.Session", "Class")
            .map_err(io::Error::other)?;
        let remote: bool = session
            .get("org.freedesktop.login1.Session", "Remote")
            .map_err(io::Error::other)?;
        if uid != self.uid || class != "user" || remote {
            return Err(denied());
        }
        Ok(())
    }
}
