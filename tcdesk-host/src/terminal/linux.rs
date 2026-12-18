use base::message_proto::{
    message, terminal_action::Union as Action, terminal_response::Union as Response, Message,
    OpenTerminal, TerminalClosed, TerminalData, TerminalError, TerminalOpened, TerminalResponse,
    TestDelay,
};
use hbb_common::{
    anyhow::{ensure, Context},
    futures::future::select_all,
    protobuf::Message as _,
    users::{get_user_by_uid, os::unix::UserExt},
    ResultType, Stream,
};
use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{fs::OpenOptionsExt, process::ExitStatusExt},
    },
    process::ExitStatus,
    time::Duration,
};
use tokio::{
    io::{unix::AsyncFd, Interest},
    process::{Child, Command},
    sync::{Semaphore, SemaphorePermit},
    time::{self, Instant},
};

static SLOTS: Semaphore = Semaphore::const_new(2);
const MAX_INPUT: usize = 256 * 1024;

struct Pty {
    id: i32,
    master: AsyncFd<File>,
    child: Child,
    status: Option<ExitStatus>,
    input: VecDeque<u8>,
    tail: Vec<u8>,
    _slot: SemaphorePermit<'static>,
}

fn resize(master: &File, rows: u32, cols: u32) -> ResultType<()> {
    ensure!(rows > 0 && cols > 0, "Invalid terminal size");
    let size = libc::winsize {
        ws_row: rows.try_into()?,
        ws_col: cols.try_into()?,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

impl Pty {
    fn open(open: OpenTerminal, slot: SemaphorePermit<'static>) -> ResultType<Self> {
        let uid = unsafe { libc::geteuid() };
        ensure!(
            unsafe { uid == libc::getuid() && libc::getegid() == libc::getgid() },
            "Invalid terminal user"
        );
        let user = get_user_by_uid(uid).context("Unknown terminal user")?;
        let master = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open("/dev/ptmx")?;
        let fd = master.as_raw_fd();
        if unsafe { libc::grantpt(fd) < 0 || libc::unlockpt(fd) < 0 } {
            return Err(io::Error::last_os_error().into());
        }
        // Open the peer atomically with CLOEXEC so concurrent shells cannot inherit it.
        let slave = unsafe {
            libc::ioctl(
                fd,
                libc::TIOCGPTPEER,
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if slave < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let slave = unsafe { File::from_raw_fd(slave) };
        resize(&master, open.rows, open.cols)?;
        let master = AsyncFd::new(master)?;
        let mut shell = Command::new("/bin/sh");
        shell
            .arg("-i")
            .env_clear()
            .env("HOME", user.home_dir())
            .env("USER", user.name())
            .env("LOGNAME", user.name())
            .env("SHELL", "/bin/sh")
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("TERM", "xterm-256color")
            .env("LANG", "C.UTF-8")
            .current_dir(user.home_dir())
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave)
            .kill_on_drop(true);
        unsafe {
            shell.pre_exec(|| {
                if libc::setsid() < 0
                    || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0
                    || libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(Self {
            id: open.terminal_id,
            master,
            child: shell.spawn()?,
            status: None,
            input: VecDeque::new(),
            tail: Vec::new(),
            _slot: slot,
        })
    }

    fn enqueue(&mut self, data: TerminalData) -> ResultType<()> {
        let remaining = MAX_INPUT - self.input.len();
        if data.compressed {
            self.input
                .extend(zstd::bulk::decompress(&data.data, remaining)?);
        } else {
            ensure!(data.data.len() <= remaining, "Terminal input buffer full");
            self.input.extend(data.data);
        }
        Ok(())
    }

    async fn next(&mut self) -> ResultType<Response> {
        let mut buf = [0; 8192];
        loop {
            let read = if self.status.is_some() {
                // Drain bytes written before exit, even if a background job holds the slave.
                match self.master.get_ref().read(&mut buf) {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(0),
                    result => result,
                }
            } else {
                tokio::select! {
                    read = self.master.async_io(Interest::READABLE, |mut fd| fd.read(&mut buf)) => read,
                    written = self.master.async_io(Interest::WRITABLE, |mut fd| fd.write(self.input.as_slices().0)), if !self.input.is_empty() => {
                        let n = written?;
                        ensure!(n > 0, "Terminal input closed");
                        self.input.drain(..n);
                        continue;
                    }
                    status = self.child.wait() => {
                        self.status = Some(status?);
                        continue;
                    }
                }
            };
            let len = match read {
                // Linux reports EIO on the master when the last slave closes.
                Err(e) if e.raw_os_error() == Some(libc::EIO) => 0,
                result => result?,
            };
            if len == 0 && self.tail.is_empty() {
                let status = match self.status {
                    Some(status) => status,
                    None => time::timeout(Duration::from_secs(2), self.child.wait()).await??,
                };
                return Ok(closed(
                    self.id,
                    status
                        .code()
                        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
                ));
            }
            let mut output = std::mem::take(&mut self.tail);
            output.extend_from_slice(&buf[..len]);
            // Flutter decodes each response separately.
            if len != 0 {
                if let Err(e) = std::str::from_utf8(&output) {
                    if e.error_len().is_none() {
                        self.tail = output.split_off(e.valid_up_to());
                        if output.is_empty() {
                            continue;
                        }
                    }
                }
            }
            let compressed = if output.len() > 1024 {
                let encoded = zstd::bulk::compress(&output, 1)?;
                if encoded.len() < output.len() {
                    output = encoded;
                    true
                } else {
                    false
                }
            } else {
                false
            };
            return Ok(Response::Data(TerminalData {
                terminal_id: self.id,
                data: output.into(),
                compressed,
                ..Default::default()
            }));
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        fn terminate_group(group: libc::pid_t) {
            if unsafe { libc::kill(-group, libc::SIGKILL) } < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::ESRCH) {
                    hbb_common::throttled_log!(
                        Duration::from_secs(60),
                        warn,
                        "Could not terminate terminal process group: {e}"
                    );
                }
            }
        }

        // A foreground job can have its own process group. Tokio kills and reaps
        // the shell on drop, including when the connection task is cancelled.
        if let Some(pid) = self.child.id() {
            let leader = pid as libc::pid_t;
            let fg = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
            if fg > 1 && fg != leader && unsafe { libc::getsid(fg) } == leader {
                terminate_group(fg);
            }
            terminate_group(leader);
        }
    }
}

fn closed(terminal_id: i32, exit_code: i32) -> Response {
    Response::Closed(TerminalClosed {
        terminal_id,
        exit_code,
        ..Default::default()
    })
}

fn error(terminal_id: i32, message: String) -> Response {
    Response::Error(TerminalError {
        terminal_id,
        message,
        ..Default::default()
    })
}

async fn action(terminals: &mut Vec<Pty>, action: Action) -> Option<Response> {
    if let Action::Open(open) = action {
        let id = open.terminal_id;
        let mut reply = TerminalOpened {
            terminal_id: id,
            ..Default::default()
        };
        if terminals.iter().any(|t| t.id == id) {
            reply.message = "Terminal already open".into();
        } else if let Ok(slot) = SLOTS.try_acquire() {
            match tokio::task::spawn_blocking(move || Pty::open(open, slot)).await {
                Ok(Ok(pty)) => {
                    reply.success = true;
                    reply.pid = pty.child.id().unwrap_or_default();
                    terminals.push(pty);
                }
                Ok(Err(e)) => reply.message = format!("Could not open terminal: {e}"),
                Err(_) => reply.message = "Could not start terminal".into(),
            }
        } else {
            reply.message = "Terminal limit reached".into();
        }
        return Some(Response::Opened(reply));
    }
    let id = match &action {
        Action::Data(data) => data.terminal_id,
        Action::Resize(size) => size.terminal_id,
        Action::Close(close) => close.terminal_id,
        _ => return None,
    };
    let index = terminals.iter().position(|t| t.id == id)?;
    let pty = &mut terminals[index];
    let result = match action {
        Action::Data(data) => pty.enqueue(data),
        Action::Resize(size) => resize(pty.master.get_ref(), size.rows, size.cols),
        Action::Close(_) => {
            terminals.swap_remove(index);
            return Some(closed(id, -1));
        }
        _ => return None,
    };
    result.err().map(|e| error(id, e.to_string()))
}

async fn next_output(terminals: &mut [Pty]) -> (ResultType<Response>, usize) {
    let (result, index, _) = select_all(terminals.iter_mut().map(|p| Box::pin(p.next()))).await;
    (result, index)
}

pub(super) async fn serve(stream: &mut Stream) -> ResultType<()> {
    let mut terminals = Vec::new();
    let mut heartbeat = time::interval(Duration::from_secs(5));
    let mut last_received = Instant::now();
    loop {
        let response = tokio::select! {
            _ = heartbeat.tick() => {
                ensure!(last_received.elapsed() < Duration::from_secs(120), "Terminal peer timed out");
                let mut ping = Message::new();
                ping.set_test_delay(TestDelay::new());
                stream.send(&ping).await?;
                continue;
            }
            frame = stream.next() => {
                let Some(frame) = frame else { return Ok(()) };
                let bytes = frame?;
                if bytes.is_empty() {
                    continue;
                }
                last_received = Instant::now();
                let message = Message::parse_from_bytes(&bytes)?;
                match message.union {
                    Some(message::Union::TerminalAction(a)) => {
                        let Some(a) = a.union else { continue };
                        let Some(reply) = action(&mut terminals, a).await else { continue };
                        reply
                    }
                    Some(message::Union::TestDelay(ref delay)) if delay.from_client => {
                        stream.send(&message).await?;
                        continue;
                    }
                    Some(message::Union::Misc(misc)) if misc.has_close_reason() => return Ok(()),
                    _ => continue,
                }
            }
            (result, index) = next_output(&mut terminals), if !terminals.is_empty() => {
                match result {
                    Ok(Response::Data(data)) => {
                        terminals.rotate_left(1);
                        Response::Data(data)
                    }
                    other => {
                        let id = terminals.swap_remove(index).id;
                        other.unwrap_or_else(|e| error(id, e.to_string()))
                    }
                }
            }
        };
        let mut msg = Message::new();
        msg.set_terminal_response(TerminalResponse {
            union: Some(response),
            ..Default::default()
        });
        stream.send(&msg).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{LoginRequest, ResizeTerminal, TerminalAction};
    use tokio::net::{TcpListener, TcpStream};

    async fn send(peer: &mut Stream, action: Action) {
        let mut msg = Message::new();
        msg.set_terminal_action(TerminalAction {
            union: Some(action),
            ..Default::default()
        });
        peer.send(&msg).await.unwrap();
    }

    async fn receive(peer: &mut Stream) -> Response {
        loop {
            let bytes = peer.next().await.unwrap().unwrap();
            let msg = Message::parse_from_bytes(&bytes).unwrap();
            if let Some(message::Union::TerminalResponse(reply)) = msg.union {
                return reply.union.unwrap();
            }
            assert!(msg.has_test_delay());
            peer.send(&msg).await.unwrap();
        }
    }

    #[tokio::test]
    async fn cli_terminal_resizes_drains_output_and_reports_shell_exit() {
        let open = OpenTerminal {
            rows: 24,
            cols: 80,
            ..Default::default()
        };
        time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let peer = TcpStream::connect(addr).await.unwrap();
            let (socket, addr) = listener.accept().await.unwrap();
            assert_eq!(addr, peer.local_addr().unwrap());
            let mut peer = Stream::from(peer, addr);
            let mut settings = crate::settings::test_settings();
            let key = hbb_common::sodiumoxide::crypto::secretbox::gen_key();
            peer.set_key(key.clone());
            let server = tokio::spawn(async move {
                let mut host = Stream::from(socket, addr);
                host.set_key(key);
                let mut request = LoginRequest::new();
                request.set_terminal(Default::default());
                settings.terminal = false;
                assert!(crate::terminal::run(&mut host, &request, &settings)
                    .await
                    .is_err());
                settings.terminal = true;
                crate::terminal::run(&mut host, &request, &settings)
                    .await
                    .unwrap();
            });
            send(&mut peer, Action::Open(open.clone())).await;
            let opened = receive(&mut peer).await;
            assert!(
                matches!(&opened, Response::Opened(o) if o.success && o.terminal_id == 0
                && o.pid != 0 && o.service_id.is_empty()),
                "{opened:?}"
            );
            send(
                &mut peer,
                Action::Resize(ResizeTerminal {
                    rows: 33,
                    cols: 91,
                    ..Default::default()
                }),
            )
            .await;
            send(
                &mut peer,
                Action::Data(TerminalData {
                    data: b"stty size; printf '%s\\n' \"$TERM\"; id -u; exit 37\n"
                        .as_slice()
                        .into(),
                    ..Default::default()
                }),
            )
            .await;
            let mut output = Vec::new();
            loop {
                match receive(&mut peer).await {
                    Response::Data(data) if data.terminal_id == 0 => {
                        if data.compressed {
                            output.extend(zstd::bulk::decompress(&data.data, 8195).unwrap());
                        } else {
                            output.extend(data.data);
                        }
                    }
                    Response::Closed(close) => {
                        assert_eq!((close.terminal_id, close.exit_code), (0, 37));
                        break;
                    }
                    other => panic!("Unexpected terminal response: {other:?}"),
                }
            }
            let output = String::from_utf8(output).unwrap();
            let uid = unsafe { libc::geteuid() };
            assert!(
                output.contains(&format!("33 91\r\nxterm-256color\r\n{uid}\r\n")),
                "{output:?}"
            );
            send(
                &mut peer,
                Action::Open(OpenTerminal {
                    terminal_id: 7,
                    ..open
                }),
            )
            .await;
            let Response::Opened(second) = receive(&mut peer).await else {
                panic!("Expected the second terminal to open");
            };
            assert!(second.success && second.terminal_id == 7 && second.pid > 1);
            assert!(
                matches!(receive(&mut peer).await, Response::Data(data) if data.terminal_id == 7)
            );
            drop(peer);
            server.await.unwrap();
            while unsafe { libc::kill(second.pid as libc::pid_t, 0) } == 0 {
                time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        })
        .await
        .unwrap();
    }
}
