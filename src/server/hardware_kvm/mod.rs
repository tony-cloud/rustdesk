mod capture;
mod ch9329;
mod config;
mod input;
mod lease;
mod owner;
mod serial;

pub(crate) use owner::{shutdown, Session, Target, VERSION};

pub(super) const FRAME_KEY_FLAG: usize = 1 << (usize::BITS - 1);

pub(super) fn frame_key(generation: usize) -> usize {
    FRAME_KEY_FLAG | generation
}

use super::video_service::CapturerInfo;
use crate::privacy_mode::INVALID_PRIVACY_MODE_CONN_ID;
use hbb_common::{anyhow::Context, ResultType};
use scrap::{Frame, TraitCapturer};
use std::{io, time::Duration};

pub(super) fn capturer_info(generation: usize) -> ResultType<CapturerInfo> {
    let ticket =
        owner::CaptureTicket::current(generation).context("No active hardware KVM target")?;
    let result = (|| {
        let capture = capture::Capturer::open(&ticket.profile)?;
        let geometry = input::Geometry::new(
            capture.width(),
            capture.height(),
            ticket.profile.active_rect,
        )?;
        Ok((capture, geometry))
    })();
    let (capture, geometry) = match result {
        Ok(capture) => capture,
        Err(error) => {
            ticket.lost();
            return Err(error);
        }
    };
    Ok(CapturerInfo {
        origin: (0, 0),
        width: geometry.width as usize,
        height: geometry.height as usize,
        ndisplay: 1,
        current: 0,
        privacy_mode_id: INVALID_PRIVACY_MODE_CONN_ID,
        _capturer_privacy_mode_id: INVALID_PRIVACY_MODE_CONN_ID,
        capturer: Box::new(ServiceCapturer {
            capture,
            geometry,
            ticket,
        }),
    })
}

struct ServiceCapturer {
    capture: capture::Capturer,
    geometry: input::Geometry,
    ticket: owner::CaptureTicket,
}

impl TraitCapturer for ServiceCapturer {
    fn frame(&mut self, timeout: Duration) -> io::Result<Frame<'_>> {
        match self.capture.frame(timeout) {
            Ok(frame) => {
                if self.ticket.frame(self.geometry) {
                    Ok(frame)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "Hardware KVM target changed",
                    ))
                }
            }
            Err(error) => {
                if error.kind() != io::ErrorKind::WouldBlock {
                    self.ticket.lost();
                }
                Err(error)
            }
        }
    }

    #[cfg(feature = "vram")]
    fn device(&self) -> scrap::AdapterDevice {
        self.capture.device()
    }

    #[cfg(feature = "vram")]
    fn set_output_texture(&mut self, b: bool) {
        self.capture.set_output_texture(b);
    }
}
