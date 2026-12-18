use base::message_proto::LoginRequest;
use hbb_common::{bail, ResultType, Stream};

#[cfg(target_os = "linux")]
mod linux;

pub async fn run(
    stream: &mut Stream,
    request: &LoginRequest,
    settings: &crate::Settings,
) -> ResultType<()> {
    if !settings.terminal || !request.has_terminal() {
        bail!("Terminal access is disabled");
    }
    #[cfg(target_os = "linux")]
    return linux::serve(stream).await;
    #[cfg(not(target_os = "linux"))]
    {
        let _ = stream;
        bail!("Terminals require Linux");
    }
}
