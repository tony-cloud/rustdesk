use super::{
    ch9329::{self, Reply, MAX_FRAME, MAX_PAYLOAD, PREFIX_LEN},
    config::serial_speed,
};
use hbb_common::{libc, ResultType};
use nix::sys::termios::{self, ControlFlags, InputFlags, SpecialCharacterIndices, Termios};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    time::{Duration, Instant},
};

pub(super) const RESPONSE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PortIdentity {
    filesystem: u64,
    inode: u64,
    device: u64,
}

impl PortIdentity {
    pub fn read(port: &File) -> io::Result<Self> {
        let metadata = port.metadata()?;
        Ok(Self {
            filesystem: metadata.dev(),
            inode: metadata.ino(),
            device: metadata.rdev(),
        })
    }
}

pub(super) struct Serial {
    port: File,
    baud_rate: u32,
    synchronized: bool,
}

impl Serial {
    pub fn configure(port: File, baud_rate: u32) -> ResultType<Self> {
        let baud = serial_speed(baud_rate)?;
        let fd = port.as_raw_fd();
        // TIOCEXCL blocks later opens. The lock also covers simultaneous opens.
        check(unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) })?;
        check(unsafe { libc::ioctl(fd, libc::TIOCEXCL) })?;
        let mut parameters = termios::tcgetattr(&port)?;
        configure_raw(&mut parameters);
        termios::cfsetspeed(&mut parameters, baud)?;
        termios::tcsetattr(&port, termios::SetArg::TCSANOW, &parameters)?;
        termios::tcflush(&port, termios::FlushArg::TCIOFLUSH)?;
        Ok(Self {
            port,
            baud_rate,
            synchronized: true,
        })
    }

    pub fn exchange(
        &mut self,
        address: u8,
        command: u8,
        payload: &[u8],
        data: &mut [u8],
    ) -> io::Result<()> {
        if !self.synchronized {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "CH9329 port must be reopened after a communication failure",
            ));
        }
        let mut request = [0; MAX_FRAME];
        let request = ch9329::encode_frame(&mut request, address, command, payload)?;
        let result = self.exchange_frame(address, command, request, data);
        match result {
            Ok(Reply::Success) => Ok(()),
            Ok(Reply::Rejected(code)) => Err(io::Error::other(format!(
                "CH9329 rejected command {command:#04x} with status {code:#04x}"
            ))),
            Err(error) => {
                // An incomplete or unexpected reply can leave an old ACK in flight.
                self.synchronized = false;
                Err(error)
            }
        }
    }

    pub fn identity(&self) -> io::Result<PortIdentity> {
        PortIdentity::read(&self.port)
    }

    fn exchange_frame(
        &self,
        address: u8,
        command: u8,
        request: &[u8],
        data: &mut [u8],
    ) -> io::Result<Reply> {
        write_until(&self.port, request, Instant::now() + RESPONSE_TIMEOUT)?;
        // A successful write queues bytes in the tty. At 8N1 each takes ten bit periods.
        let transmit_time = Duration::from_micros(
            (request.len() as u64 * 10_000_000).div_ceil(u64::from(self.baud_rate)),
        );
        let deadline = Instant::now() + transmit_time + RESPONSE_TIMEOUT;
        let mut prefix = [0; PREFIX_LEN];
        read_until(&self.port, &mut prefix, deadline)?;
        let length = ch9329::response_length(&prefix, address)?;
        let mut body = [0; MAX_PAYLOAD + 1];
        read_until(&self.port, &mut body[..=length], deadline)?;
        let reply = ch9329::decode_reply(&prefix, &body[..=length], command, data.len())?;
        if matches!(reply, Reply::Success) {
            data.copy_from_slice(&body[..length]);
        }
        Ok(reply)
    }
}

fn configure_raw(parameters: &mut Termios) {
    termios::cfmakeraw(parameters);
    parameters.control_flags.remove(
        ControlFlags::CSIZE
            | ControlFlags::PARENB
            | ControlFlags::PARODD
            | ControlFlags::CSTOPB
            | ControlFlags::CRTSCTS
            | ControlFlags::HUPCL,
    );
    parameters
        .control_flags
        .insert(ControlFlags::CS8 | ControlFlags::CLOCAL | ControlFlags::CREAD);
    parameters
        .input_flags
        .remove(InputFlags::IXOFF | InputFlags::IXANY | InputFlags::INPCK);
    parameters.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
    parameters.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
}

pub(super) fn read_until(
    mut file: &File,
    mut bytes: &mut [u8],
    deadline: Instant,
) -> io::Result<()> {
    while !bytes.is_empty() {
        wait_for(file, libc::POLLIN, deadline)?;
        match file.read(bytes) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Serial port closed",
                ))
            }
            Ok(count) => bytes = &mut bytes[count..],
            Err(error) if retry(&error) => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn write_until(mut file: &File, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        wait_for(file, libc::POLLOUT, deadline)?;
        match file.write(bytes) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "Serial port closed",
                ))
            }
            Ok(count) => bytes = &bytes[count..],
            Err(error) if retry(&error) => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn wait_for(file: &File, events: libc::c_short, deadline: Instant) -> io::Result<()> {
    let mut fd = libc::pollfd {
        fd: file.as_raw_fd(),
        events,
        revents: 0,
    };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "CH9329 serial transaction timed out",
            ));
        }
        let timeout = (remaining.as_millis() + 1).min(libc::c_int::MAX as u128) as libc::c_int;
        match check(unsafe { libc::poll(&mut fd, 1, timeout) }) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
            Ok(0) => continue,
            Ok(_) if fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "CH9329 serial port disconnected",
                ));
            }
            Ok(_) if fd.revents & events != 0 => return Ok(()),
            Ok(_) => continue,
        }
    }
}

fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use nix::pty::openpty;
    use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt, thread};

    const REQUEST: [u8; 6] = [0x57, 0xAB, 0x23, 0x01, 0x00, 0x26];
    const STATUS: [u8; 8] = [0x30, 0x01, 0, 0, 0, 0, 0, 0];

    pub(in super::super) fn fixture_port() -> (Serial, File) {
        let pty = openpty(None, None).unwrap();
        check(unsafe { libc::fcntl(pty.master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) })
            .unwrap();
        let slave = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(format!("/proc/self/fd/{}", pty.slave.as_raw_fd()))
            .unwrap();
        let serial = Serial::configure(slave, 9600).unwrap();
        (serial, File::from(pty.master))
    }

    fn read_request(master: &File) {
        let mut request = [0; REQUEST.len()];
        read_until(
            master,
            &mut request,
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(request, REQUEST);
    }

    #[test]
    fn reads_fragmented_reply_and_rejects_invalid_replies() {
        for (address, reply_command, length, valid_checksum, expected) in [
            (0x23, 0x81, 8, true, None),
            (0x24, 0x81, 8, true, Some(io::ErrorKind::InvalidData)),
            (0x23, 0x82, 8, true, Some(io::ErrorKind::InvalidData)),
            (0x23, 0x81, 7, true, Some(io::ErrorKind::InvalidData)),
            (0x23, 0x81, 8, false, Some(io::ErrorKind::InvalidData)),
            (0x23, 0xC1, 1, true, Some(io::ErrorKind::Other)),
        ] {
            let (mut serial, mut master) = fixture_port();
            thread::scope(|scope| {
                let (done, keep_open) = std::sync::mpsc::channel();
                scope.spawn(move || {
                    read_request(&master);
                    let mut frame = [0; MAX_FRAME];
                    let frame_len =
                        ch9329::encode_frame(&mut frame, address, reply_command, &STATUS[..length])
                            .unwrap()
                            .len();
                    if !valid_checksum {
                        frame[frame_len - 1] ^= 1;
                    }
                    master.write_all(&frame[..2]).unwrap();
                    thread::sleep(Duration::from_millis(5));
                    master.write_all(&frame[2..frame_len]).unwrap();
                    keep_open.recv().unwrap();
                });
                let mut data = [0; STATUS.len()];
                let result = serial.exchange(0x23, 0x01, &[], &mut data);
                done.send(()).unwrap();
                match expected {
                    Some(kind) => assert_eq!(result.unwrap_err().kind(), kind),
                    None => {
                        result.unwrap();
                        assert_eq!(data, STATUS);
                    }
                }
            });
        }
    }

    #[test]
    fn timeout_and_disconnect_invalidate_the_port() {
        for expected in [io::ErrorKind::TimedOut, io::ErrorKind::BrokenPipe] {
            let (mut serial, master) = fixture_port();
            thread::scope(|scope| {
                let (done, keep_open) = std::sync::mpsc::channel();
                scope.spawn(move || {
                    read_request(&master);
                    if expected == io::ErrorKind::TimedOut {
                        keep_open.recv().unwrap();
                    }
                });
                let mut status = [0; 8];
                let result = serial.exchange(0x23, 0x01, &[], &mut status);
                if expected == io::ErrorKind::TimedOut {
                    done.send(()).unwrap();
                }
                assert_eq!(result.unwrap_err().kind(), expected);
                assert_eq!(
                    serial
                        .exchange(0x23, 0x01, &[], &mut status)
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::NotConnected,
                );
            });
        }
    }

    #[test]
    fn distinguishes_a_replacement_tty_from_the_verified_port() {
        let (original, _original_master) = fixture_port();
        let (replacement, _replacement_master) = fixture_port();
        assert_ne!(
            original.identity().unwrap(),
            replacement.identity().unwrap()
        );
    }
}
