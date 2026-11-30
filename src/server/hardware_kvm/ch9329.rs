use super::{
    config::Profile,
    serial::{PortIdentity, Serial},
};
use hbb_common::{anyhow::Context, bail, ResultType};
use std::io;

const HEADER: [u8; 2] = [0x57, 0xAB];
pub(super) const PREFIX_LEN: usize = 5;
pub(super) const MAX_PAYLOAD: usize = 64;
pub(super) const MAX_FRAME: usize = PREFIX_LEN + MAX_PAYLOAD + 1;

const GET_INFO: u8 = 0x01;
const KEYBOARD: u8 = 0x02;
const ABSOLUTE_POINTER: u8 = 0x04;
const RELATIVE_POINTER: u8 = 0x05;
const GET_PARA_CFG: u8 = 0x08;

pub(super) const POINTER_MAX: u16 = 4095;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct KeyboardReport([u8; 8]);

impl KeyboardReport {
    pub fn set_key(&mut self, hid_usage: u32, down: bool) -> bool {
        if hid_usage >> 16 != 0x07 {
            return false;
        }
        let usage = hid_usage as u16;
        match usage {
            0xE0..=0xE7 => {
                let previous = self.0[0];
                let bit = 1 << (usage - 0xE0);
                self.0[0] = if down {
                    previous | bit
                } else {
                    previous & !bit
                };
                self.0[0] != previous
            }
            0x04..=0xA4 | 0xB0..=0xDD => {
                let usage = usage as u8;
                let keys = &mut self.0[2..];
                let pressed = keys.iter_mut().find(|key| **key == usage);
                match (pressed, down) {
                    (Some(key), false) => *key = 0,
                    (None, true) => {
                        let Some(slot) = keys.iter_mut().find(|key| **key == 0) else {
                            return false;
                        };
                        *slot = usage;
                    }
                    _ => return false,
                }
                true
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AbsolutePosition(u16, u16);

impl AbsolutePosition {
    const CENTER: Self = Self(2048, 2048);

    pub fn new(x: u16, y: u16) -> Option<Self> {
        (x <= POINTER_MAX && y <= POINTER_MAX).then_some(Self(x, y))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct AbsolutePointer {
    position: AbsolutePosition,
    buttons: u8,
    wheel: i8,
}

impl AbsolutePointer {
    pub fn new(position: AbsolutePosition, buttons: u8, wheel: i8) -> Option<Self> {
        (buttons <= 0x07 && wheel != i8::MIN).then_some(Self {
            position,
            buttons,
            wheel,
        })
    }

    fn payload(self) -> [u8; 7] {
        let [xl, xh] = self.position.0.to_le_bytes();
        let [yl, yh] = self.position.1.to_le_bytes();
        [0x02, self.buttons, xl, xh, yl, yh, self.wheel as u8]
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct RelativePointer {
    buttons: u8,
    x: i8,
    y: i8,
    wheel: i8,
}

impl RelativePointer {
    pub fn new(buttons: u8, x: i8, y: i8, wheel: i8) -> Option<Self> {
        (buttons <= 0x07 && wheel != i8::MIN).then_some(Self {
            buttons,
            x,
            y,
            wheel,
        })
    }

    fn payload(self) -> [u8; 5] {
        [
            0x01,
            self.buttons,
            self.x as u8,
            self.y as u8,
            self.wheel as u8,
        ]
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ChipInfo {
    pub firmware: u8,
    pub usb_enumerated: bool,
}

pub(super) struct Ch9329 {
    serial: Serial,
    address: u8,
    baud_rate: u32,
    absolute_position: Option<AbsolutePosition>,
    probed: bool,
}

impl Ch9329 {
    pub fn open(
        profile: &Profile,
        absolute_position: Option<AbsolutePosition>,
    ) -> ResultType<Self> {
        Self::configured(profile, profile.open_serial()?, absolute_position)
    }

    pub fn reopen_same(
        profile: &Profile,
        position: Option<AbsolutePosition>,
        identity: PortIdentity,
    ) -> ResultType<Self> {
        let port = profile.open_serial()?;
        if PortIdentity::read(&port)? != identity {
            bail!("Selected KVM serial device changed during input release recovery");
        }
        Self::configured(profile, port, position)
    }

    pub fn identity(&self) -> io::Result<PortIdentity> {
        self.serial.identity()
    }

    fn configured(
        profile: &Profile,
        port: std::fs::File,
        absolute_position: Option<AbsolutePosition>,
    ) -> ResultType<Self> {
        let serial = Serial::configure(port, profile.baud_rate)
            .context("Configuring the CH9329 serial port")?;
        Ok(Self {
            serial,
            address: profile.address,
            baud_rate: profile.baud_rate,
            absolute_position,
            probed: false,
        })
    }

    pub fn probe(&mut self) -> ResultType<ChipInfo> {
        self.probed = false;
        let params = self
            .query::<50>(GET_PARA_CFG)
            .context("Reading CH9329 parameters")?;
        if !matches!(params[0], 0x00 | 0x80) {
            bail!(
                "CH9329 needs keyboard and mouse operating mode 0 (got {:#04x})",
                params[0]
            );
        }
        if !matches!(params[1], 0x00 | 0x80) {
            bail!(
                "CH9329 needs serial protocol mode 0 (got {:#04x})",
                params[1]
            );
        }
        if params[2] != self.address {
            bail!("CH9329 address differs from the configured unicast address");
        }
        let configured_baud = u32::from_be_bytes([params[3], params[4], params[5], params[6]]);
        if configured_baud != self.baud_rate {
            bail!("CH9329 baud rate differs from the configured serial baud rate");
        }
        let info = self.info()?;
        self.probed = true;
        Ok(info)
    }

    pub fn info(&mut self) -> ResultType<ChipInfo> {
        let info = self.query::<8>(GET_INFO).context("Reading CH9329 status")?;
        if info[1] > 1 {
            bail!("Invalid CH9329 USB enumeration status {:#04x}", info[1]);
        }
        Ok(ChipInfo {
            firmware: info[0],
            usb_enumerated: info[1] == 1,
        })
    }

    pub fn prepare_for_control(&mut self) -> ResultType<bool> {
        if !self.probe()?.usb_enumerated {
            return Ok(false);
        }
        self.neutralize()?;
        Ok(self.info()?.usb_enumerated)
    }

    pub fn keyboard(&mut self, report: KeyboardReport) -> ResultType<()> {
        self.acknowledge(KEYBOARD, &report.0)
            .context("Sending CH9329 keyboard report")
    }

    pub fn absolute_pointer(&mut self, report: AbsolutePointer) -> ResultType<()> {
        self.acknowledge(ABSOLUTE_POINTER, &report.payload())
            .context("Sending CH9329 absolute pointer report")?;
        self.absolute_position = Some(report.position);
        Ok(())
    }

    pub fn relative_pointer(&mut self, report: RelativePointer) -> ResultType<()> {
        self.acknowledge(RELATIVE_POINTER, &report.payload())
            .context("Sending CH9329 relative pointer report")
    }

    pub fn absolute_position(&self) -> Option<AbsolutePosition> {
        self.absolute_position
    }

    pub fn neutralize(&mut self) -> ResultType<()> {
        let position = self.absolute_position.unwrap_or(AbsolutePosition::CENTER);
        let keyboard = self.keyboard(KeyboardReport::default());
        let relative = self.relative_pointer(RelativePointer::default());
        let absolute = self.absolute_pointer(AbsolutePointer {
            position,
            buttons: 0,
            wheel: 0,
        });
        keyboard.and(relative).and(absolute)
    }

    fn query<const LEN: usize>(&mut self, command: u8) -> ResultType<[u8; LEN]> {
        let mut data = [0; LEN];
        self.serial
            .exchange(self.address, command, &[], &mut data)?;
        Ok(data)
    }

    fn acknowledge(&mut self, command: u8, payload: &[u8]) -> ResultType<()> {
        if !self.probed {
            bail!("CH9329 mode and address must be probed before sending HID reports");
        }
        let mut status = [0];
        self.serial
            .exchange(self.address, command, payload, &mut status)?;
        if status[0] != 0 {
            bail!(
                "CH9329 command {command:#04x} returned status {:#04x}",
                status[0]
            );
        }
        Ok(())
    }
}

pub(super) fn encode_frame<'a>(
    frame: &'a mut [u8; MAX_FRAME],
    address: u8,
    command: u8,
    payload: &[u8],
) -> io::Result<&'a [u8]> {
    if address == u8::MAX || payload.len() > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid CH9329 frame",
        ));
    }
    let end = PREFIX_LEN + payload.len();
    frame[..PREFIX_LEN].copy_from_slice(&[
        HEADER[0],
        HEADER[1],
        address,
        command,
        payload.len() as u8,
    ]);
    frame[PREFIX_LEN..end].copy_from_slice(payload);
    frame[end] = checksum(&frame[..end]);
    Ok(&frame[..=end])
}

pub(super) fn response_length(prefix: &[u8; PREFIX_LEN], address: u8) -> io::Result<usize> {
    let length = prefix[4] as usize;
    if prefix[..2] != HEADER || prefix[2] != address || length > MAX_PAYLOAD {
        return Err(invalid_reply(
            "Invalid CH9329 reply header, address or payload length",
        ));
    }
    Ok(length)
}

pub(super) fn decode_reply(
    prefix: &[u8; PREFIX_LEN],
    body: &[u8],
    command: u8,
    expected_len: usize,
) -> io::Result<Reply> {
    let Some((&sum, payload)) = body.split_last() else {
        return Err(invalid_reply("Missing CH9329 reply body"));
    };
    if usize::from(prefix[4]) != payload.len()
        || checksum(prefix).wrapping_add(checksum(payload)) != sum
    {
        return Err(invalid_reply("Invalid CH9329 reply length or checksum"));
    }
    match prefix[3] {
        reply if reply == command | 0x80 && payload.len() == expected_len => Ok(Reply::Success),
        reply if reply == command | 0xC0 && payload.len() == 1 => Ok(Reply::Rejected(payload[0])),
        _ => Err(invalid_reply("Unexpected CH9329 reply command or length")),
    }
}

pub(super) enum Reply {
    Success,
    Rejected(u8),
}

fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().copied().fold(0u8, u8::wrapping_add)
}

fn invalid_reply(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn matches_wch_keyboard_and_pointer_examples() {
        let mut frame = [0; MAX_FRAME];
        let mut keyboard = KeyboardReport::default();
        assert!(keyboard.set_key(0x0007_0004, true));
        assert_eq!(
            encode_frame(&mut frame, 0, KEYBOARD, &keyboard.0).unwrap(),
            [0x57, 0xAB, 0, 0x02, 8, 0, 0, 4, 0, 0, 0, 0, 0, 0x10],
        );
        assert!(keyboard.set_key(0x0007_0004, false));
        assert_eq!(
            encode_frame(&mut frame, 0, KEYBOARD, &keyboard.0).unwrap(),
            [0x57, 0xAB, 0, 0x02, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0x0C],
        );
        let absolute =
            AbsolutePointer::new(AbsolutePosition::new(320, 533).unwrap(), 0, 0).unwrap();
        assert_eq!(
            encode_frame(&mut frame, 0, ABSOLUTE_POINTER, &absolute.payload()).unwrap(),
            [0x57, 0xAB, 0, 0x04, 7, 0x02, 0, 0x40, 0x01, 0x15, 0x02, 0, 0x67],
        );
        let relative = RelativePointer::new(0, -3, 0, 0).unwrap();
        assert_eq!(
            encode_frame(&mut frame, 0, RELATIVE_POINTER, &relative.payload()).unwrap(),
            [0x57, 0xAB, 0, 0x05, 5, 0x01, 0, 0xFD, 0, 0, 0x0A],
        );
    }

    #[test]
    fn preserves_held_keys_and_distinguishes_modifier_sides() {
        let mut keyboard = KeyboardReport::default();
        for usage in 0x0007_0004..=0x0007_0009 {
            assert!(keyboard.set_key(usage, true));
        }
        assert!(!keyboard.set_key(0x0007_000A, true));
        assert!(!keyboard.set_key(0x0007_0009, true));
        assert!(!keyboard.set_key(0x000C_00E9, true));
        assert!(keyboard.set_key(0x0007_00E0, true));
        assert!(keyboard.set_key(0x0007_00E4, true));
        assert_eq!(keyboard.0, [0x11, 0, 4, 5, 6, 7, 8, 9]);
        assert!(keyboard.set_key(0x0007_00E0, false));
        assert!(keyboard.set_key(0x0007_0006, false));
        assert_eq!(keyboard.0, [0x10, 0, 4, 5, 0, 7, 8, 9]);
    }

    #[test]
    fn requires_target_usb_and_every_neutral_ack_before_control() {
        use super::super::serial::{read_until, tests::fixture_port};

        for (usb, status, ready) in [(0, 0, Some(false)), (1, 0, Some(true)), (1, 0x23, None)] {
            let (serial, mut master) = fixture_port();
            let mut driver = Ch9329 {
                serial,
                address: 0,
                baud_rate: 9600,
                absolute_position: None,
                probed: false,
            };
            thread::scope(|scope| {
                let (done, keep_open) = std::sync::mpsc::channel();
                scope.spawn(move || {
                    let mut parameters = [0; 50];
                    parameters[..7].copy_from_slice(&[0x80, 0x00, 0, 0, 0, 0x25, 0x80]);
                    let info = [0x30, usb, 0, 0, 0, 0, 0, 0];
                    let mut response = [0; MAX_FRAME];
                    let mut transact = |command, request: &[u8], data: &[u8]| {
                        let mut frame = [0; MAX_FRAME];
                        let expected = encode_frame(&mut frame, 0, command, request).unwrap();
                        let mut received = [0; MAX_FRAME];
                        read_until(
                            &master,
                            &mut received[..expected.len()],
                            Instant::now() + Duration::from_secs(2),
                        )
                        .unwrap();
                        assert_eq!(&received[..expected.len()], expected);
                        master
                            .write_all(
                                encode_frame(&mut response, 0, command | 0x80, data).unwrap(),
                            )
                            .unwrap();
                    };
                    transact(GET_PARA_CFG, &[], &parameters);
                    transact(GET_INFO, &[], &info);
                    if usb == 1 {
                        transact(KEYBOARD, &[0; 8], &[status]);
                        transact(RELATIVE_POINTER, &[1, 0, 0, 0, 0], &[0]);
                        transact(ABSOLUTE_POINTER, &[2, 0, 0, 8, 0, 8, 0], &[0]);
                        if status == 0 {
                            transact(GET_INFO, &[], &info);
                        }
                    }
                    keep_open.recv().unwrap();
                });
                let result = driver.prepare_for_control();
                done.send(()).unwrap();
                assert_eq!(result.ok(), ready);
            });
        }
    }
}
