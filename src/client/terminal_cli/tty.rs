use hbb_common::{
    anyhow::Context,
    bail,
    tokio::sync::{mpsc, oneshot},
    ResultType,
};
use std::io::{self, IsTerminal, Read, Write};

#[cfg(unix)]
mod platform {
    use hbb_common::libc;
    use std::io;

    pub struct Mode(libc::termios);

    impl Mode {
        pub fn enter(raw: bool) -> io::Result<Self> {
            unsafe {
                let mut original = std::mem::zeroed();
                if libc::tcgetattr(libc::STDIN_FILENO, &mut original) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut mode = original;
                if raw {
                    libc::cfmakeraw(&mut mode);
                } else {
                    mode.c_lflag &= !(libc::ECHO | libc::ECHONL);
                }
                if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &mode) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Self(original))
            }
        }
    }

    impl Drop for Mode {
        fn drop(&mut self) {
            if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) } != 0 {
                eprintln!("Failed to restore terminal: {}", io::Error::last_os_error());
            }
        }
    }

    pub fn size() -> io::Result<(u32, u32)> {
        unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((size.ws_row.into(), size.ws_col.into()))
        }
    }
}

#[cfg(windows)]
mod platform {
    use hbb_common::ResultType;
    use windows::Win32::System::Console::*;

    pub struct Mode {
        input: CONSOLE_MODE,
        output: CONSOLE_MODE,
    }

    impl Mode {
        pub fn enter(raw: bool) -> ResultType<Self> {
            unsafe {
                let stdin = GetStdHandle(STD_INPUT_HANDLE)?;
                let stdout = GetStdHandle(STD_OUTPUT_HANDLE)?;
                let mut input = CONSOLE_MODE::default();
                let mut output = CONSOLE_MODE::default();
                GetConsoleMode(stdin, &mut input)?;
                GetConsoleMode(stdout, &mut output)?;
                let guard = Self { input, output };
                if raw {
                    SetConsoleMode(stdin, ENABLE_VIRTUAL_TERMINAL_INPUT)?;
                    SetConsoleMode(stdout, output | ENABLE_VIRTUAL_TERMINAL_PROCESSING)?;
                } else {
                    SetConsoleMode(stdin, ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT)?;
                }
                Ok(guard)
            }
        }
    }

    impl Drop for Mode {
        fn drop(&mut self) {
            unsafe {
                for (handle, mode) in [
                    (STD_INPUT_HANDLE, self.input),
                    (STD_OUTPUT_HANDLE, self.output),
                ] {
                    if let Err(error) = GetStdHandle(handle).and_then(|h| SetConsoleMode(h, mode)) {
                        eprintln!("Failed to restore terminal: {error}");
                    }
                }
            }
        }
    }

    pub fn size() -> ResultType<(u32, u32)> {
        unsafe {
            let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
            GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE)?, &mut info)?;
            let window = info.srWindow;
            Ok((
                (window.Bottom - window.Top + 1) as u32,
                (window.Right - window.Left + 1) as u32,
            ))
        }
    }
}

pub use platform::Mode;

pub fn size() -> ResultType<(u32, u32)> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("An interactive terminal is required for stdin and stdout");
    }
    Ok(match platform::size()? {
        (0, _) | (_, 0) => (24, 80),
        size => size,
    })
}

pub async fn prompt(label: &str) -> ResultType<String> {
    let _mode = Mode::enter(false)?;
    eprint!("{label}");
    io::stderr().flush()?;
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let mut line = String::new();
        let result = io::stdin().read_line(&mut line).map(|_| line);
        let _ = tx.send(result);
    })?;
    let line = rx.await.context("Terminal input stopped")??;
    eprintln!();
    if !line.ends_with('\n') {
        bail!("Input cancelled");
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

// Tokio's stdin waits for a blocking read at runtime shutdown, even after a remote shell exits.
pub fn input() -> io::Result<mpsc::Receiver<io::Result<Vec<u8>>>> {
    let (tx, rx) = mpsc::channel(8);
    std::thread::Builder::new().spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut bytes = [0; 8192];
        loop {
            let chunk = match stdin.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => Ok(bytes[..n].to_vec()),
                Err(error) => Err(error),
            };
            if tx.blocking_send(chunk).is_err() {
                break;
            }
        }
    })?;
    Ok(rx)
}
