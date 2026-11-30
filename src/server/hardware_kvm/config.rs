use hbb_common::{anyhow::Context, bail, libc, toml, ResultType};
use nix::sys::termios::BaudRate;
use serde::Deserialize;
use std::{
    ffi::CStr,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
};

const MAX_PROFILE_BYTES: usize = 16 * 1024;
const PROFILE: &str = "/etc/tcdesk/hardware-kvm.toml";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    version: u8,
    pub enabled: bool,
    pub target: String,
    pub video_device: PathBuf,
    pub serial_device: PathBuf,
    pub baud_rate: u32,
    pub address: u8,
    #[serde(default)]
    protocol_confirmed: bool,
    pub video_mode: Option<VideoMode>,
    pub active_rect: Option<ActiveRect>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct VideoMode {
    pub fourcc: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct ActiveRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Profile {
    pub fn load() -> ResultType<Option<Self>> {
        let Some(file) = open_profile().with_context(|| format!("Opening {PROFILE}"))? else {
            return Ok(None);
        };
        let mut text = String::new();
        file.take((MAX_PROFILE_BYTES + 1) as u64)
            .read_to_string(&mut text)
            .with_context(|| format!("Reading {PROFILE}"))?;
        Self::parse(&text)
            .with_context(|| format!("Invalid hardware KVM profile at {PROFILE}"))
            .map(Some)
    }

    fn parse(text: &str) -> ResultType<Self> {
        if text.len() > MAX_PROFILE_BYTES {
            bail!("Hardware KVM profile is too large");
        }
        let profile: Self = toml::from_str(text)?;
        if profile.version != 1 {
            bail!(
                "Unsupported hardware KVM profile version {}",
                profile.version
            );
        }
        if profile.enabled && !profile.protocol_confirmed {
            bail!("Confirm CH9329 binary protocol mode before enabling hardware KVM");
        }
        if profile.target.trim().is_empty()
            || profile.target.len() > 128
            || profile.target.chars().any(char::is_control)
        {
            bail!("Invalid hardware KVM target name");
        }
        if !stable_link(&profile.video_device, "/dev/v4l") {
            bail!("Select video using a V4L by-id or by-path link");
        }
        if !stable_link(&profile.serial_device, "/dev/serial")
            && !board_uart(&profile.serial_device)
        {
            bail!("Select serial using a by-id or by-path link or an explicit board UART");
        }
        if profile.address == u8::MAX {
            bail!("CH9329 requires a unicast address (0 to 254)");
        }
        serial_speed(profile.baud_rate)?;
        if let Some(mode) = &profile.video_mode {
            if !matches!(mode.fourcc.as_str(), "MJPG" | "YUYV" | "NV12")
                || mode.width == 0
                || mode.height == 0
                || mode.fps == 0
            {
                bail!("Invalid hardware KVM video mode");
            }
        }
        if let Some(rect) = profile.active_rect {
            let right = rect.x.checked_add(rect.width);
            let bottom = rect.y.checked_add(rect.height);
            if rect.width == 0
                || rect.height == 0
                || right.is_none()
                || bottom.is_none()
                || profile
                    .video_mode
                    .as_ref()
                    .is_some_and(|mode| right > Some(mode.width) || bottom > Some(mode.height))
            {
                bail!("Invalid hardware KVM active rectangle");
            }
        }
        Ok(profile)
    }

    pub fn open_serial(&self) -> ResultType<File> {
        if !self.enabled || !self.protocol_confirmed {
            bail!("Hardware KVM serial access requires an enabled, confirmed local profile");
        }
        // A board UART is a character node itself. The udev selections must be links.
        let selection = SelectedDevice::resolve(
            &self.serial_device,
            !board_uart(&self.serial_device),
            |name| name.starts_with("tty"),
        )?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(&selection.node)
            .with_context(|| format!("Opening selected serial device {:?}", self.serial_device))?;
        selection.verify(&file.metadata()?)?;
        Ok(file)
    }

    pub fn select_video(&self) -> ResultType<SelectedDevice<'_>> {
        if !self.enabled {
            bail!("Hardware KVM is disabled");
        }
        SelectedDevice::resolve(&self.video_device, true, |name| {
            name.strip_prefix("video").is_some_and(numeric_suffix)
        })
    }
}

pub(super) fn serial_speed(baud_rate: u32) -> ResultType<BaudRate> {
    Ok(match baud_rate {
        1200 => BaudRate::B1200,
        2400 => BaudRate::B2400,
        4800 => BaudRate::B4800,
        9600 => BaudRate::B9600,
        19200 => BaudRate::B19200,
        38400 => BaudRate::B38400,
        57600 => BaudRate::B57600,
        115200 => BaudRate::B115200,
        230400 => BaudRate::B230400,
        460800 => BaudRate::B460800,
        921600 => BaudRate::B921600,
        _ => bail!("Unsupported hardware KVM serial baud rate {baud_rate}"),
    })
}

pub(super) struct SelectedDevice<'a> {
    identity: &'a Path,
    link: bool,
    pub node: PathBuf,
    metadata: Metadata,
}

impl<'a> SelectedDevice<'a> {
    fn resolve(
        identity: &'a Path,
        link: bool,
        valid_name: impl Fn(&str) -> bool,
    ) -> ResultType<Self> {
        let node = resolve_device(identity, link)?;
        if !device_name(&node).is_some_and(valid_name) {
            bail!("Selected device {identity:?} resolves to an unexpected node {node:?}");
        }
        let metadata = fs::symlink_metadata(&node)?;
        if !metadata.file_type().is_char_device() {
            bail!("Selected device {identity:?} is not a character device");
        }
        Ok(Self {
            identity,
            link,
            node,
            metadata,
        })
    }

    pub fn verify(&self, opened: &Metadata) -> ResultType<()> {
        let current = fs::symlink_metadata(resolve_device(self.identity, self.link)?)?;
        if !opened.file_type().is_char_device()
            || !same_node(opened, &self.metadata)
            || !same_node(opened, &current)
        {
            bail!(
                "Selected device {:?} changed while opening it",
                self.identity
            );
        }
        Ok(())
    }
}

fn resolve_device(path: &Path, link: bool) -> ResultType<PathBuf> {
    if fs::symlink_metadata(path)?.file_type().is_symlink() != link {
        bail!("Unexpected device node or link type for {path:?}");
    }
    Ok(fs::canonicalize(path)?)
}

fn same_node(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino() && a.rdev() == b.rdev()
}

fn stable_link(path: &Path, parent: &str) -> bool {
    let Ok(tail) = path.strip_prefix(parent) else {
        return false;
    };
    let mut parts = tail.components();
    matches!(parts.next(), Some(Component::Normal(kind)) if kind == "by-id" || kind == "by-path")
        && matches!(parts.next(), Some(Component::Normal(_)))
        && parts.next().is_none()
}

fn board_uart(path: &Path) -> bool {
    device_name(path).is_some_and(|name| {
        ["ttyS", "ttyAMA", "ttyTHS", "ttyFIQ"]
            .into_iter()
            .any(|prefix| name.strip_prefix(prefix).is_some_and(numeric_suffix))
    })
}

fn device_name(path: &Path) -> Option<&str> {
    (path.parent() == Some(Path::new("/dev")))
        .then(|| path.file_name()?.to_str())
        .flatten()
}

fn numeric_suffix(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn open_profile() -> ResultType<Option<File>> {
    let mut parent = None;
    let components: [(&[u8], _); 4] = [
        (b"/\0", libc::O_DIRECTORY),
        (b"etc\0", libc::O_DIRECTORY),
        (b"tcdesk\0", libc::O_DIRECTORY),
        (b"hardware-kvm.toml\0", 0),
    ];
    for (name, flags) in components {
        let file = match open_at(parent.as_ref(), CStr::from_bytes_with_nul(name)?, flags) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let metadata = file.metadata()?;
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            bail!("Hardware KVM profile and its directories must be writable only by root");
        }
        if flags == 0 && (!metadata.is_file() || metadata.nlink() != 1) {
            bail!("Hardware KVM profile must be a regular file with a single link");
        }
        parent = Some(file);
    }
    Ok(parent)
}

fn open_at(parent: Option<&File>, name: &CStr, flags: i32) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd),
            name.as_ptr(),
            flags | libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_local_binary_mode_confirmation_and_stable_device_paths() {
        let profile = r#"
version = 1
enabled = true
target = "Target PC"
video_device = "/dev/v4l/by-path/pci-capture-video-index0"
serial_device = "/dev/serial/by-id/usb-adapter"
baud_rate = 9600
address = 0
"#;
        assert!(Profile::parse(profile).is_err());
        let profile = format!("{profile}protocol_confirmed = true\n");
        assert!(Profile::parse(&profile).is_ok());
        assert!(
            Profile::parse(&profile.replace("/dev/serial/by-id/usb-adapter", "/dev/ttyUSB0"))
                .is_err()
        );
        assert!(Profile::parse(&profile.replace("address = 0", "address = 255")).is_err());
    }
}
