use crate::client::Data;
use base::message_proto::{
    file_action, file_response, file_transfer_send_confirm_request,
    file_transfer_send_request::FileType, login_response, message, misc, permission_info, Message,
};
use hbb_common::protobuf::{rt, Message as _};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Login,
    Authorized,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PeerRecord {
    Dispatch,
    Ignore,
    Reject,
}

pub(crate) fn peer_record(phase: Phase, message: &Message) -> PeerRecord {
    use message::Union::*;
    use PeerRecord::*;

    if compatibility_broadcast(message) {
        return Ignore;
    }
    match message.union.as_ref() {
        Some(Hash(_)) if phase == Phase::Login => Dispatch,
        Some(LoginResponse(response))
            if phase == Phase::Login
                && matches!(
                    response.union,
                    Some(login_response::Union::PeerInfo(_) | login_response::Union::Error(_))
                ) =>
        {
            Dispatch
        }
        Some(TestDelay(_)) => Dispatch,
        Some(Misc(m)) => match m.union.as_ref() {
            Some(misc::Union::CloseReason(_)) => Dispatch,
            Some(misc::Union::PermissionInfo(info)) => match info.permission.enum_value() {
                Ok(permission_info::Permission::File) => Dispatch,
                Ok(_) => Ignore,
                Err(_) => Reject,
            },
            _ => Reject,
        },
        Some(FileResponse(response)) if phase == Phase::Authorized => match response.union {
            Some(
                file_response::Union::Dir(_)
                | file_response::Union::EmptyDirs(_)
                | file_response::Union::Block(_)
                | file_response::Union::Digest(_)
                | file_response::Union::Done(_)
                | file_response::Union::Error(_),
            ) => Dispatch,
            Some(file_response::Union::WindowedReadSupported(_)) => Ignore,
            _ => Reject,
        },
        Some(FileAction(action))
            if phase == Phase::Authorized
                && matches!(action.union.as_ref(), Some(file_action::Union::SendConfirm(c))
                    if matches!(c.union, Some(file_transfer_send_confirm_request::Union::Skip(_) | file_transfer_send_confirm_request::Union::OffsetBlk(_)))) =>
        {
            Dispatch
        }
        _ => Reject,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LocalCommand {
    Close,
    Login,
    File,
    Cancel(i32),
    Ignore,
    Reject,
}

pub(crate) fn local_command(phase: Phase, command: &Data) -> LocalCommand {
    use LocalCommand::*;
    match command {
        Data::Close => Close,
        Data::Login(_) => {
            if phase == Phase::Login {
                Login
            } else {
                Ignore
            }
        }
        Data::CancelJob(id) => Cancel(*id),
        Data::SendFiles((_, kind, ..)) | Data::AddJob((_, kind, ..))
            if *kind == FileType::Generic as i32 =>
        {
            File
        }
        Data::ResumeJob(_)
        | Data::SetConfirmOverrideFile(_)
        | Data::ConfirmDeleteFiles(_)
        | Data::SetNoConfirm(_)
        | Data::RemoveDirAll(_)
        | Data::RemoveDir(_)
        | Data::RemoveFile(_)
        | Data::CreateDir(_)
        | Data::RenameFile(_) => File,
        Data::Message(message) if compatibility_broadcast(message) => Ignore,
        Data::Message(message) => match message.union.as_ref() {
            Some(message::Union::Auth2fa(_)) => {
                if phase == Phase::Login {
                    Login
                } else {
                    Ignore
                }
            }
            Some(message::Union::FileAction(action))
                if matches!(
                    action.union,
                    Some(file_action::Union::ReadDir(_) | file_action::Union::ReadEmptyDirs(_))
                ) =>
            {
                File
            }
            Some(message::Union::Misc(m))
                if matches!(m.union, Some(misc::Union::SelectedSid(_))) =>
            {
                File
            }
            _ => Reject,
        },
        _ => Reject,
    }
}

fn compatibility_broadcast(message: &Message) -> bool {
    match message.union.as_ref() {
        Some(message::Union::Clipboard(_) | message::Union::MultiClipboards(_)) => true,
        Some(message::Union::Misc(m)) => match m.union.as_ref() {
            Some(misc::Union::RefreshVideo(_) | misc::Union::RefreshVideoDisplay(_)) => true,
            Some(misc::Union::Option(option)) => {
                option.supported_decoding.as_ref().is_some_and(|decoding| {
                    // Only field 10 may be present, including when a newer peer adds other options.
                    let size = decoding.compute_size();
                    option.compute_size()
                        == rt::tag_size(10) + rt::compute_raw_varint64_size(size) + size
                })
            }
            _ => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{
        option_message::BoolOption, Hash, Misc, OptionMessage, SupportedDecoding,
    };

    #[test]
    fn file_round_rejects_postlogin_authentication_and_mixed_desktop_options() {
        let mut peer = Message::new();
        peer.set_hash(Hash::new());
        assert_eq!(peer_record(Phase::Login, &peer), PeerRecord::Dispatch);
        assert_eq!(peer_record(Phase::Authorized, &peer), PeerRecord::Reject);

        let mut option = OptionMessage::new();
        option.supported_decoding = Some(SupportedDecoding::new()).into();
        let mut misc = Misc::new();
        misc.set_option(option.clone());
        peer.set_misc(misc);
        assert_eq!(peer_record(Phase::Authorized, &peer), PeerRecord::Ignore);
        assert_eq!(
            local_command(Phase::Authorized, &Data::Message(peer.clone())),
            LocalCommand::Ignore
        );

        option.disable_clipboard = BoolOption::Yes.into();
        let mut misc = Misc::new();
        misc.set_option(option);
        peer.set_misc(misc);
        assert_eq!(peer_record(Phase::Authorized, &peer), PeerRecord::Reject);
        assert_eq!(
            local_command(Phase::Authorized, &Data::Message(peer)),
            LocalCommand::Reject
        );
        assert_eq!(
            local_command(
                Phase::Authorized,
                &Data::AddJob((1, 99, String::new(), String::new(), 0, false, false))
            ),
            LocalCommand::Reject
        );
    }
}
