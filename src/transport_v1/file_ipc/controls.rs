use super::{CloseReason, Control, Descriptor, HostIo, Packet, DESCRIPTOR_MAX};
use crate::ipc::Data;
use hbb_common::{
    anyhow::{anyhow, ensure},
    ResultType,
};
use std::io::Cursor;

pub(super) fn checked_login(data: &Data, connection: i32) -> ResultType<()> {
    if let Data::Login {
        id,
        is_file_transfer,
        is_view_camera,
        is_terminal,
        port_forward,
        from_switch,
        #[cfg(target_os = "linux")]
        hardware_kvm,
        ..
    } = data
    {
        #[cfg(target_os = "linux")]
        ensure!(hardware_kvm.is_none(), "Hardware KVM on CM file login");
        ensure!(
            *id == connection
                && *is_file_transfer
                && !*is_view_camera
                && !*is_terminal
                && port_forward.is_empty()
                && !*from_switch,
            "CM login differs from the file attachment"
        );
        Ok(())
    } else {
        Err(anyhow!("Expected a CM file login"))
    }
}

pub(super) fn decode_ui(bytes: &[u8], connection: i32, login: bool) -> ResultType<Data> {
    #[derive(serde::Deserialize)]
    struct Tag<'a> {
        t: &'a str,
    }
    // Serde ignores the content during this pass. A legacy RawMessage cannot
    // expand its JSON byte array as part of login classification.
    ensure!(
        serde_json::from_slice::<Tag>(bytes)?.t == if login { "Login" } else { "FileTransferLog" },
        "Unexpected CM file control body"
    );
    let data = serde_json::from_slice(bytes)?;
    if login {
        checked_login(&data, connection)?;
    }
    Ok(data)
}

impl HostIo {
    pub(crate) fn send_ui(&self, data: &Data) -> ResultType<()> {
        match data {
            Data::Login { .. } | Data::FileTransferLog(_) => {
                let login = matches!(data, Data::Login { .. });
                if login {
                    checked_login(data, self.probe.binding.connection)?;
                }
                let mut bytes = vec![0; DESCRIPTOR_MAX];
                let mut output = Cursor::new(&mut bytes[..]);
                serde_json::to_writer(&mut output, data)?;
                let written = output.position() as usize;
                bytes.truncate(written);
                if login {
                    if let Err(error) = self.control.queue_control(Packet {
                        descriptor: Descriptor::Login(written as u32),
                        body: Some(bytes),
                    }) {
                        self.control.abort(CloseReason::ControlLost);
                        return Err(error);
                    }
                } else {
                    self.control.queue_log(bytes);
                }
                Ok(())
            }
            Data::ClickTime(value) => self.control.urgent(Descriptor::ClickTime(*value)),
            Data::Close => {
                self.control.abort(CloseReason::Peer);
                Ok(())
            }
            Data::Disconnected => {
                self.control.abort(CloseReason::Disconnected);
                Ok(())
            }
            _ => Err(anyhow!("Unsupported host file control")),
        }
    }
}

impl Control {
    /// Called directly at the accepted CM UI decision. The caller applies the
    /// existing local policy before submitting a file permission change.
    pub(crate) fn cm_ui(&self, data: &Data) -> ResultType<()> {
        ensure!(self.leg.is_none(), "File control belongs to the host");
        match data {
            Data::Close => self.abort(CloseReason::Peer),
            #[cfg(target_os = "linux")]
            Data::CmWindowClosed => self.abort(CloseReason::WindowClosed),
            Data::ClickTime(value) => self.urgent(Descriptor::ClickTime(*value))?,
            Data::Authorize => self.urgent(Descriptor::Authorize)?,
            Data::SwitchPermission { name, enabled } if name == "file" => {
                self.permission(*enabled, None)?;
            }
            _ => return Err(anyhow!("Unsupported connection-manager file control")),
        }
        Ok(())
    }
}
