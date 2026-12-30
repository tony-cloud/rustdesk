use super::{ConnClient, Connection, ConnectionTmpl};

impl ConnectionTmpl<ConnClient> {
    pub(crate) async fn is_trusted_usb_cm(&self) -> bool {
        #[cfg(windows)]
        {
            crate::platform::get_current_process_session_id().is_some_and(|session| {
                super::ipc_windows::verify_file_cm(self.inner.get_ref(), session).is_ok()
            })
        }
        #[cfg(unix)]
        {
            if !trusted_process(self.peer_pid()) {
                return false;
            }
            let uid = unsafe { hbb_common::libc::geteuid() };
            let expected = if uid == 0 {
                // Resolving the active seat can invoke loginctl.
                hbb_common::tokio::task::spawn_blocking(super::active_uid)
                    .await
                    .ok()
                    .flatten()
            } else {
                Some(uid)
            };
            expected.is_some_and(|user| user != 0 && self.peer_uid() == Some(user))
        }
    }
}

impl Connection {
    pub(crate) fn is_trusted_usb_host(&self) -> bool {
        #[cfg(windows)]
        {
            super::ipc_windows::verify_file_host(self.inner.get_ref()).is_ok()
        }
        #[cfg(unix)]
        {
            let uid = unsafe { hbb_common::libc::geteuid() };
            match self.peer_uid() {
                // As in into_file_server, an unprivileged CM cannot inspect /proc/<root pid>/exe.
                #[cfg(target_os = "linux")]
                Some(0) => self.peer_pid().is_some_and(|pid| pid != std::process::id()),
                Some(peer) if peer == 0 || peer == uid => trusted_process(self.peer_pid()),
                _ => false,
            }
        }
    }
}

#[cfg(unix)]
fn trusted_process(pid: Option<u32>) -> bool {
    pid != Some(std::process::id())
        && super::ipc_auth::ensure_peer_executable_matches_current_by_pid_opt(
            pid,
            crate::POSTFIX_SERVICE,
        )
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::{tokio, ResultType};
    use parity_tokio_ipc::{dummy_endpoint, Endpoint};

    #[tokio::test]
    async fn usb_cm_rejects_a_pipe_to_itself() -> ResultType<()> {
        let endpoint = dummy_endpoint();
        let mut listener = Endpoint::new(endpoint.clone()).incoming()?;
        let host = ConnectionTmpl::new(Endpoint::connect(&endpoint).await?);
        let cm = Connection::new(listener.next().await.unwrap()?);
        #[cfg(unix)]
        std::fs::remove_file(endpoint)?;
        assert!(!host.is_trusted_usb_cm().await);
        assert!(!cm.is_trusted_usb_host());
        Ok(())
    }
}
