use super::*;
use crate::server::{
    input_service::desktop_v1::InputOwner, video_service::desktop_v1::SelectedFetch,
};
use crate::transport_v1::{
    admission::RecoveryHandoff,
    authority::HostPermission,
    desktop_cm::{self, DesktopBinding, HostDesktopCm},
    desktop_ingress::{self, DesktopPhase, DesktopRole, MAX_DESKTOP_CONTROL},
    desktop_io::{DesktopEgress, DesktopEvent, DesktopIo, DesktopReceipt, FetchPolicy},
    host::{DesktopHostProfile, HostAdmission},
    policy::Purpose,
    recovery::{FileStop, HostStop, Recovery, Terminal},
    session::RecordPermit,
};
use hbb_common::{
    anyhow::{bail, ensure, Context},
    bytes::BytesMut,
    futures_util::FutureExt,
    protobuf::Message as _,
};
use std::{future::pending, mem::size_of};

const HOST_DESKTOP_IO_ENABLED: bool = false;

#[derive(Clone, Copy, Eq, PartialEq)]
enum CmContinuation {
    None,
    Present,
    Authorize,
}

pub(super) struct HostDesktop {
    pending: Option<RecoveryHandoff>,
    profile: DesktopHostProfile,
    #[cfg(target_os = "macos")]
    source_facts: crate::transport_v1::authority::DesktopHostFacts,
    egress: DesktopEgress,
    stop: FileStop,
    _host_stop: HostStop,
    deadline: Instant,
    login_permit: Option<RecordPermit>,
    cm: Option<HostDesktopCm>,
    cm_start: Option<tokio::task::JoinHandle<ResultType<HostDesktopCm>>>,
    continuation: CmContinuation,
    cm_login: Option<([u8; 32], u32)>,
    io: Option<DesktopIo>,
    active: bool,
    fetch: SelectedFetch,
    early_fetch: Option<DesktopReceipt>,
    input: Option<InputOwner>,
}

impl HostDesktop {
    pub(super) fn prepare(
        stream: &mut Stream,
        admission: Option<&HostAdmission>,
        id: i32,
    ) -> ResultType<Option<Self>> {
        let Some(admission) = admission.filter(|a| a.is_selected_desktop()) else {
            return Ok(None);
        };
        let pending = admission
            .take_verified_recovery(Purpose::Desktop, stream)?
            .context("Missing selected desktop handoff")?;
        ensure!(
            HOST_DESKTOP_IO_ENABLED,
            "QUIC Desktop host has no qualified desktop backend"
        );
        let profile = pending
            .setup
            .authority
            .desktop_host_profile()
            .context("Missing desktop host ceiling")?
            .clone();
        ensure!(
            !profile.requirements().permits(HostPermission::Keyboard)
                || input_service::desktop_v1::native_input_supported(),
            "Selected desktop keyboard backend unavailable"
        );
        let stop = FileStop::new(&pending.setup.authority)?;
        #[cfg(target_os = "macos")]
        let source_facts = pending
            .setup
            .authority
            .desktop_host_facts()
            .context("Missing watched Desktop host authority")?;
        let egress = DesktopEgress::new(
            stream,
            DesktopRole::Host,
            pending.setup.authority.check(),
            stop.clone(),
        )?;
        let host_stop = HostStop::register(id, &stop);
        stream.set_max_packet_length(MAX_DESKTOP_CONTROL - 4);
        Ok(Some(Self {
            pending: Some(pending),
            profile,
            #[cfg(target_os = "macos")]
            source_facts,
            egress,
            stop,
            _host_stop: host_stop,
            deadline: Instant::now(),
            login_permit: None,
            cm: None,
            cm_start: None,
            continuation: CmContinuation::None,
            cm_login: None,
            io: None,
            active: false,
            fetch: SelectedFetch::new(id),
            early_fetch: None,
            input: None,
        }))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn session_restrictions(
        &self,
    ) -> (crate::managed_policy::Denials, crate::managed_policy::host::SessionRestrictions) {
        self.profile.session_restrictions()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn authority_current(&self) -> bool {
        self.egress.authority().current().is_some()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn idle_timer(&self) -> Option<(Instant, u64)> {
        self.source_facts.idle_minutes.map(|minutes| (Instant::now(), minutes))
    }

    pub(super) async fn send_prelogin(&mut self, stream: &mut Stream, message: Message) {
        let encoded = (|| -> ResultType<Vec<u8>> {
            ensure!(self.io.is_none(), "QUIC desktop writer already promoted");
            self.egress.check_current()?;
            ensure!(
                message.compute_size() <= desktop_ingress::MAX_CONTROL_PLAINTEXT as u64,
                "Desktop login message is too large"
            );
            let bytes = message.write_to_bytes()?;
            desktop_ingress::preflight(DesktopRole::Viewer, DesktopPhase::Login, &bytes)?;
            Ok(bytes)
        })();
        let result = match encoded {
            Ok(bytes) => stream.send_raw(bytes).await,
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            log::trace!("Desktop prelogin send failed: {error}");
            self.egress.retire();
        }
    }

    pub(super) fn set_login_deadline(&mut self, deadline: Instant) {
        self.deadline = deadline;
    }

    pub(super) fn awaiting_flush(&self) -> bool {
        self.io.is_some() && !self.active
    }

    pub(super) fn permits_qos(&self) -> bool {
        self.io.is_none() || (self.active && self.egress.permits_qos_request())
    }

    pub(super) fn send_ui(&self, data: &ipc::Data) {
        if let Err(error) = self
            .cm
            .as_ref()
            .context("Missing desktop CM")
            .and_then(|cm| cm.send_ui(data))
        {
            log::trace!("Desktop CM send failed: {error}");
            self.egress.retire();
        }
    }

    pub(super) fn defer_authorization(&mut self) -> bool {
        if self.cm_start.is_some() {
            self.continuation = CmContinuation::Authorize;
            return true;
        }
        false
    }

    pub(super) fn awaiting_authorization(&self) -> bool {
        self.continuation == CmContinuation::Authorize
    }

    pub(super) fn defer_presentation(&mut self) -> bool {
        if self.cm_start.is_some() && self.continuation == CmContinuation::None {
            self.continuation = CmContinuation::Present;
        }
        self.cm_start.is_some()
    }

    pub(super) fn reserve_login(&mut self) -> ResultType<()> {
        self.egress.check_current()?;
        ensure!(
            self.cm.as_ref().is_some_and(HostDesktopCm::ready),
            "Desktop CM unavailable"
        );
        ensure!(
            self.login_permit.is_none(),
            "Desktop login already reserved"
        );
        let plaintext = desktop_ingress::MAX_CONTROL_PLAINTEXT;
        self.login_permit = Some(
            self.egress
                .try_reserve_control(size_of::<Message>() + MAX_DESKTOP_CONTROL * 2, plaintext)?,
        );
        Ok(())
    }

    pub(super) fn stop_handle(&self) -> FileStop {
        self.stop.clone()
    }

    pub(super) fn close(&mut self, chat_unanswered: bool) {
        if let Some(cm) = &self.cm {
            cm.control.abort(if chat_unanswered {
                desktop_cm::CloseReason::Disconnected
            } else {
                desktop_cm::CloseReason::Peer
            });
        }
        self.stop();
    }

    fn stop(&mut self) {
        self.stop.retire();
        if let Some(io) = self.io.as_mut() {
            io.stop(Terminal::Stopped);
        }
        self.input.take();
        if let Some(start) = self.cm_start.take() {
            start.abort();
        }
        self.cm.take();
    }
}

impl Drop for HostDesktop {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone)]
pub(super) struct DesktopSubscriber {
    egress: DesktopEgress,
    view: Arc<Mutex<View>>,
}

#[derive(Default)]
struct View {
    #[cfg(target_os = "macos")]
    retina: Retina,
    #[cfg(not(target_os = "macos"))]
    displays: Vec<DisplayInfo>,
    current: usize,
    follow_cursor: bool,
    multi: bool,
    refresh: bool,
}

impl View {
    fn displays(&self) -> &[DisplayInfo] {
        #[cfg(target_os = "macos")]
        return &self.retina.displays;
        #[cfg(not(target_os = "macos"))]
        return &self.displays;
    }

    fn update(&mut self, displays: &[DisplayInfo]) {
        // Keep the native source identity and geometry of the checked monitor list.
        let geometry = displays
            .iter()
            .map(|d| DisplayInfo {
                name: d.name.clone(),
                x: d.x,
                y: d.y,
                width: d.width,
                height: d.height,
                scale: d.scale,
                ..Default::default()
            })
            .collect();
        #[cfg(target_os = "macos")]
        {
            self.retina.displays = geometry;
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.displays = geometry;
        }
    }

    fn follow(&self, pos: &CursorPosition) -> Option<Message> {
        if !self.follow_cursor || self.multi {
            return None;
        }
        let index = self.displays().iter().position(|d| {
            pos.x >= d.x
                && pos.y >= d.y
                && (f64::from(pos.x) - f64::from(d.x)) * d.scale < f64::from(d.width)
                && (f64::from(pos.y) - f64::from(d.y)) * d.scale < f64::from(d.height)
        })?;
        if index == self.current {
            return None;
        }
        let mut misc = Misc::new();
        misc.set_follow_current_display(index as i32);
        let mut msg = Message::new();
        msg.set_misc(misc);
        Some(msg)
    }
}

impl ConnInner {
    pub(in crate::server) fn desktop_egress(&self) -> Option<&DesktopEgress> {
        self.desktop_egress
            .as_ref()
            .map(|subscriber| &subscriber.egress)
    }

    pub(in crate::server) fn desktop_source_matches(
        &self,
        display: usize,
        name: &str,
        origin: (i32, i32),
        size: (usize, usize),
    ) -> bool {
        self.desktop_egress.as_ref().is_some_and(|subscriber| {
            let view = subscriber.view.lock().unwrap();
            view.displays().get(display).is_some_and(|d| {
                cfg!(target_os = "macos")
                    && d.name == name
                    && d.name.parse::<u32>().is_ok_and(|id| id != 0)
                    && (d.x, d.y) == origin
                    && (d.width as usize, d.height as usize) == size
            })
        })
    }
}

impl DesktopSubscriber {
    fn new(egress: DesktopEgress, info: &PeerInfo) -> Self {
        let mut view = View {
            current: info.current_display as usize,
            ..Default::default()
        };
        view.update(&info.displays);
        Self {
            egress,
            view: Arc::new(Mutex::new(view)),
        }
    }

    pub(super) fn send(&self, message: Arc<Message>) {
        if matches!(message.union.as_ref(), Some(message::Union::Misc(m))
            if matches!(m.union, Some(misc::Union::StopService(_))))
        {
            self.egress.retire();
            return;
        }
        if let Err(error) = self.try_send(message) {
            log::trace!("Desktop service send failed: {error}");
            self.egress.retire();
        }
    }

    fn try_send(&self, message: Arc<Message>) -> ResultType<()> {
        match message.union.as_ref() {
            Some(message::Union::PeerInfo(info)) => {
                let mut view = self.view.lock().unwrap();
                for (index, old) in view.displays().iter().enumerate() {
                    if self.egress.current_display(index as i32).is_some() {
                        ensure!(
                            info.displays
                                .get(index)
                                .is_some_and(|new| new.name == old.name
                                    && new.x == old.x
                                    && new.y == old.y
                                    && new.width == old.width
                                    && new.height == old.height
                                    && new.scale == old.scale
                                    && new.online),
                            "Selected desktop source identity or geometry changed"
                        );
                    }
                }
                self.queue(message.clone())?;
                view.update(&info.displays);
                view.refresh = true;
            }
            Some(message::Union::CursorPosition(pos)) => {
                #[allow(unused_mut)]
                let mut view = self.view.lock().unwrap();
                if let Some(follow) = view.follow(pos) {
                    self.queue(Arc::new(follow))?;
                }
                #[cfg(target_os = "macos")]
                {
                    let current = view.current;
                    if let Some(retina) = view.retina.on_cursor_pos(pos, current) {
                        return self.queue(Arc::new(retina));
                    }
                }
                self.queue(message)?;
            }
            _ => self.queue(message)?,
        }
        Ok(())
    }

    fn queue(&self, message: Arc<Message>) -> ResultType<()> {
        let bytes = usize::try_from(message.compute_size())?;
        let retained = bytes
            .checked_mul(2)
            .and_then(|n| n.checked_add(size_of::<Message>()))
            .context("Desktop message size overflow")?;
        let permit = if message.has_test_delay() {
            self.egress.try_reserve_control(retained, bytes)?
        } else {
            self.egress.try_reserve(retained, bytes)?
        };
        self.egress
            .try_reliable(permit, message, DesktopReceipt::Reliable)?;
        Ok(())
    }
}

fn flushed_video(
    fetch: &mut SelectedFetch,
    early: &mut Option<DesktopReceipt>,
    receipt: DesktopReceipt,
) {
    if let DesktopReceipt::Video {
        epoch,
        sequence,
        fetched,
    } = receipt
    {
        fetch.flushed(epoch, sequence, fetched);
        if *early == Some(receipt) {
            *early = None;
            fetch.peer_received();
        }
    }
}

pub(super) fn validate_desktop_login(message: &Message, may_issue_token: bool) -> ResultType<()> {
    let info = message.login_response().peer_info();
    ensure!(!info.displays.is_empty(), "No displays");
    let token_space = if may_issue_token {
        // Token, its length and tag, the supported flag and outer length growth.
        crate::trusted_devices::TOKEN_BYTES + 5
    } else {
        0
    };
    ensure!(
        message.compute_size() + token_space as u64
            <= desktop_ingress::MAX_CONTROL_PLAINTEXT as u64,
        "Desktop login response exceeds its envelope"
    );
    desktop_ingress::preflight(
        DesktopRole::Viewer,
        DesktopPhase::Login,
        &message.write_to_bytes()?,
    )?;
    ensure!(
        cfg!(target_os = "macos")
            && info.displays.iter().all(
                |monitor| monitor.online && monitor.name.parse::<u32>().is_ok_and(|id| id != 0)
            ),
        "Selected desktop has no qualified capture source identity"
    );
    Ok(())
}

pub(super) fn check_prelogin(bytes: &[u8]) -> ResultType<()> {
    desktop_ingress::preflight(DesktopRole::Host, DesktopPhase::Login, bytes)?;
    Ok(())
}

fn selected_desktop_seat() -> ResultType<u32> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;

        let seat = std::fs::metadata("/dev/console")
            .context("Missing desktop console seat")?
            .uid();
        let uid = unsafe { hbb_common::libc::geteuid() };
        ensure!(
            seat != 0 && (uid == 0 || uid == seat),
            "Desktop console seat changed"
        );
        Ok(seat)
    }
    #[cfg(not(target_os = "macos"))]
    file_v1::selected_user_session()
}

pub(super) enum Event {
    Raw(Option<std::io::Result<BytesMut>>),
    Io(ResultType<DesktopEvent>),
    Cm(Option<desktop_cm::Event>),
    CmStarted(ResultType<HostDesktopCm>),
    Ended,
}

pub(super) async fn next_event(desktop: &mut Option<HostDesktop>, stream: &mut Stream) -> Event {
    let Some(desktop) = desktop else {
        return Event::Raw(stream.next().await);
    };
    let control = desktop.cm.as_ref().map(|cm| cm.control.clone());
    let check = desktop.egress.authority();
    let receive_cm = desktop.io.is_none() || desktop.active;
    tokio::select! {
        biased;
        _ = check.revoked() => Event::Ended,
        _ = time::sleep_until(desktop.deadline), if desktop.awaiting_flush() =>
            Event::Io(Err(hbb_common::anyhow::anyhow!("Desktop login timed out"))),
        _ = async { match control {
            Some(c) => { c.terminal().await; },
            None => pending().await,
        } } => Event::Ended,
        ready = async { match desktop.cm_start.as_mut() {
            Some(start) => start.await.context("Desktop CM startup interrupted")?,
            None => pending().await,
        } } => Event::CmStarted(ready),
        event = async { match desktop.cm.as_mut() {
            Some(cm) => cm.events.recv().await,
            None => pending().await,
        } }, if receive_cm => Event::Cm(event),
        event = async { match desktop.io.as_mut() {
            Some(io) => Event::Io(io.next_event(stream).await),
            None => Event::Raw(stream.next().await),
        } } => event,
    }
}

impl Connection<'_> {
    fn desktop_grants_current(&self, profile: &DesktopHostProfile) -> bool {
        use HostPermission::*;
        let caps = profile.requirements();
        let grants = [
            (Keyboard, self.keyboard),
            (Clipboard, self.clipboard),
            (Audio, self.audio),
            (Files, self.file),
            (Restart, self.restart),
            (Record, self.recording),
            (BlockInput, self.block_input),
            (Privacy, self.privacy_mode),
            (
                Printer,
                Self::permission(
                    keys::OPTION_ENABLE_REMOTE_PRINTER,
                    &self.control_permissions,
                ),
            ),
        ];
        grants
            .into_iter()
            .all(|(permission, granted)| !granted || caps.permits(permission))
            && (!self.clipboard || self.one_way_clipboard() || caps.host_to_viewer_clipboard())
            && (!self.file || self.one_way_file_transfer() || caps.host_to_viewer_files())
            && profile.incoming_recording_veto() == self.inner.vetoes_incoming_recording()
            && self.transport_v1_permissions_current()
    }

    pub(super) async fn open_desktop_cm(&mut self) -> ResultType<()> {
        let desktop = self.desktop_v1.as_mut().context("Missing desktop")?;
        let admission = self
            .transport_v1
            .as_ref()
            .context("Missing desktop admission")?;
        let login = self.login_scope.context("Missing desktop login")?;
        if desktop.cm_start.is_some() || desktop.cm.is_some() {
            ensure!(
                desktop.cm_login.is_some_and(|(scope, _)| scope == login)
                    && desktop.cm.as_ref().map_or(true, HostDesktopCm::ready),
                "Desktop CM login changed"
            );
            return Ok(());
        }
        let deadline = desktop.deadline;
        let handoff = desktop
            .pending
            .as_ref()
            .context("Missing desktop authority")?;
        let check = desktop.egress.authority();
        let seat = tokio::select! {
            biased;
            _ = check.revoked() => bail!("Desktop authority ended"),
            _ = unauthorized_evicted(&self.unauthorized_id) => bail!("Desktop login evicted"),
            _ = time::sleep_until(deadline) => bail!("Desktop login timed out"),
            _ = admission.registration_closed() => bail!("Desktop registration ended"),
            seat = tokio::task::spawn_blocking(selected_desktop_seat) => seat??,
        };
        #[cfg(target_os = "macos")]
        ensure!(seat == desktop.source_facts.seat, "Desktop console seat changed");
        let binding = DesktopBinding::new(
            self.inner.id,
            seat,
            &self.stream,
            desktop.egress.budget(),
            admission,
            &self.lr,
            handoff,
            desktop.stop.clone(),
        )?;
        desktop.cm_start = Some(tokio::spawn(async move {
            let pipe = time::timeout_at(deadline, file_v1::connect_cm(seat))
                .await
                .context("Desktop CM connection timed out")??;
            desktop_cm::begin(pipe, binding, deadline).await
        }));
        desktop.cm_login = Some((login, seat));
        Ok(())
    }

    pub(super) async fn promote_desktop_v1(
        &mut self,
        response: LoginResponse,
        wait_seat: bool,
    ) -> ResultType<()> {
        let mut message = Message::new();
        message.set_login_response(response);
        if let Err(error) = validate_desktop_login(&message, self.trusted_device.is_some()) {
            self.send_login_error(&error).await;
            return Err(error);
        }
        if let Some(option) = self.options_in_login.as_mut() {
            check_desktop_options(option)?;
        }
        ensure!(!wait_seat, "Desktop selected seat requires confirmation");
        let desktop = self.desktop_v1.as_ref().context("Missing desktop")?;
        ensure!(
            self.desktop_grants_current(&desktop.profile) && self.transport_v1_login_ready(),
            "Desktop grants changed"
        );
        let cm = desktop.cm.as_ref().context("Missing desktop CM")?;
        let generation = cm.generation();
        let (login, seat) = desktop.cm_login.context("Missing bound desktop login")?;
        #[cfg(target_os = "macos")]
        ensure!(seat == desktop.source_facts.seat, "Desktop original console seat changed");
        ensure!(
            Some(login) == self.login_scope && cm.matches_owner(self.inner.id, seat, generation),
            "Desktop login or CM changed"
        );
        let deadline = desktop.deadline;
        let control = cm.control.clone();
        let admission = self
            .transport_v1
            .as_ref()
            .context("Missing desktop admission")?
            .clone();
        let desktop = self.desktop_v1.as_mut().context("Missing desktop")?;
        let mut handoff = desktop.pending.take().context("Desktop handoff consumed")?;
        ensure!(handoff.matches_leg(&self.stream), "Desktop leg changed");
        let check = desktop.egress.authority();
        let installed = tokio::select! {
            biased;
            _ = check.revoked() => bail!("Desktop authority ended"),
            _ = control.terminal() => bail!("Desktop CM ended"),
            _ = unauthorized_evicted(&self.unauthorized_id) => bail!("Desktop login evicted"),
            _ = time::sleep_until(deadline) => bail!("Desktop login timed out"),
            _ = admission.registration_closed() => bail!("Desktop registration ended"),
            result = async {
                ensure!(tokio::task::spawn_blocking(selected_desktop_seat).await?? == seat,
                    "Desktop selected seat changed");
                handoff.setup.authority.confirm_current().await?;
                handoff.setup.inspect().await
            } => result?,
        };
        ensure!(
            self.transport_v1_login_ready()
                && self.desktop_grants_current(
                    &self.desktop_v1.as_ref().context("Missing desktop")?.profile
                ),
            "Desktop grants changed"
        );
        let desktop = self.desktop_v1.as_mut().context("Missing desktop")?;
        let permit = desktop
            .login_permit
            .take()
            .context("Desktop login has no credit")?;
        let info = message.login_response().peer_info();
        let fetched = if self.video_ack_required {
            FetchPolicy::PeerAck
        } else {
            FetchPolicy::OnFlush
        };
        desktop
            .egress
            .admit_display(info.current_display, fetched)?;
        let subscriber = DesktopSubscriber::new(desktop.egress.clone(), info);
        let recovery = Recovery::start(
            handoff.verified,
            handoff.setup,
            generation,
            false,
            desktop.stop.clone(),
        )?;
        let start_keyboard = self.options_in_login.as_ref().map_or(true, |option| {
            option.disable_keyboard.enum_value() != Ok(BoolOption::Yes)
        });
        let mut input = if start_keyboard
            && desktop
                .profile
                .requirements()
                .permits(HostPermission::Keyboard)
        {
            Some(InputOwner::prepare(
                desktop.egress.clone(),
                control.clone(),
                self.inner.id,
                seat,
                generation,
            )?)
        } else {
            None
        };
        if !self
            .enroll_trusted_device(message.mut_login_response())
            .await
        {
            bail!("Trusted-device enrollment failed");
        }
        ensure!(
            self.transport_v1_login_ready()
                && self.desktop_grants_current(
                    &self.desktop_v1.as_ref().context("Missing desktop")?.profile
                ),
            "Desktop grants changed"
        );
        let desktop = self.desktop_v1.as_mut().context("Missing desktop")?;
        desktop
            .egress
            .try_reliable(permit, message, DesktopReceipt::LoginSuccess)?;
        let mut io = Some(DesktopIo::start(
            &mut self.stream,
            desktop.egress.clone(),
            recovery,
        )?);
        installed.submit(|| {
            ensure!(
                control.matches_owner_at_submission(self.inner.id, seat, generation)
                    && Instant::now() < deadline
                    && !self
                        .unauthorized_id
                        .as_ref()
                        .is_some_and(UnauthorizedID::is_evicted)
                    && admission.registration_closed().now_or_never().is_none(),
                "Desktop login expired"
            );
            self.authorized = true;
            self.last_test_delay = None;
            self.inner.desktop_egress = Some(subscriber);
            desktop.input = input.take();
            desktop.io = io.take();
            Ok::<_, hbb_common::anyhow::Error>(())
        })??;
        self.inner.tx.take();
        self.inner.tx_video.take();
        Ok(())
    }

    pub(super) fn advance_desktop_v1(&mut self) -> ResultType<()> {
        if let Some(desktop) = &mut self.desktop_v1 {
            desktop.egress.check_current()?;
            if let Some(io) = &mut desktop.io {
                ensure!(
                    desktop.active || Instant::now() < desktop.deadline,
                    "Desktop login timed out"
                );
                io.advance(&mut self.stream)?;
            }
        }
        if let Some(subscriber) = self.inner.desktop_egress.as_ref() {
            let refresh = std::mem::take(&mut subscriber.view.lock().unwrap().refresh);
            if refresh {
                self.refresh_video_display(None);
            }
        }
        Ok(())
    }

    pub(super) fn sync_desktop_view(&self) {
        if let Some(subscriber) = &self.inner.desktop_egress {
            let mut view = subscriber.view.lock().unwrap();
            view.current = self.display_idx;
            view.follow_cursor = self.follow_remote_cursor;
            view.multi = self.multi_ui_session;
        }
    }

    pub(super) async fn handle_desktop_event(&mut self, event: Event) -> ResultType<bool> {
        match event {
            Event::Raw(_) => bail!("Unexpected raw desktop event"),
            Event::Ended | Event::Cm(None) => bail!("Desktop attachment ended"),
            Event::CmStarted(result) => {
                let desktop = self.desktop_v1.as_mut().context("Missing desktop")?;
                desktop.cm_start.take();
                let cm = match result {
                    Ok(cm) => cm,
                    Err(error) => {
                        self.send_login_error(format!(
                            "Desktop connection manager unavailable: {error}"
                        ))
                        .await;
                        return Err(error);
                    }
                };
                ensure!(cm.ready(), "Desktop CM closed during readiness");
                desktop.cm = Some(cm);
                let resume = std::mem::replace(&mut desktop.continuation, CmContinuation::None);
                if resume == CmContinuation::Authorize
                    && !self.send_logon_response_and_keep_alive().await
                {
                    return Ok(false);
                }
                if resume != CmContinuation::None {
                    self.try_start_cm(
                        self.lr.my_id.clone(),
                        self.lr.my_name.clone(),
                        self.authorized,
                    );
                }
            }
            Event::Cm(Some(mut event)) => {
                let data = event
                    .take_data()
                    .context("Desktop CM event already consumed")?;
                self.handle_desktop_cm(data).await?;
            }
            Event::Io(result) => {
                match result? {
                    DesktopEvent::Inbound(mut message) => {
                        if let Some(time) = &self.session_last_recv_time {
                            *time.lock().unwrap() = Instant::now();
                        }
                        if matches!(
                            message.union,
                            Some(
                                message::Union::KeyEvent(_)
                                    | message::Union::MouseEvent(_)
                                    | message::Union::PointerDeviceEvent(_)
                            )
                        ) {
                            self.submit_desktop_input(message)?;
                            return Ok(true);
                        }
                        if let Some(message::Union::Misc(misc)) = message.union.as_mut() {
                            match misc.union.as_mut() {
                                Some(misc::Union::VideoReceived(_)) => {
                                    let desktop =
                                        self.desktop_v1.as_mut().context("Missing desktop")?;
                                    if !desktop.fetch.peer_received()
                                        && desktop.early_fetch.is_none()
                                    {
                                        desktop.early_fetch = desktop
                                            .io
                                            .as_ref()
                                            .and_then(DesktopIo::in_flight_receipt)
                                            .filter(|r| {
                                                matches!(
                                                    r,
                                                    DesktopReceipt::Video {
                                                        fetched: FetchPolicy::PeerAck,
                                                        ..
                                                    }
                                                )
                                            });
                                    }
                                    return Ok(true);
                                }
                                Some(misc::Union::Option(option)) => {
                                    check_desktop_options(option)?;
                                    self.check_desktop_input_option(option).await?;
                                }
                                Some(misc::Union::SwitchDisplay(s))
                                    if s.width != 0 || s.height != 0 =>
                                {
                                    let display = display_service::get_display_info(
                                        usize::try_from(s.display)?,
                                    )
                                    .context("Missing desktop monitor")?;
                                    let scale = display.scale;
                                    ensure!(scale.is_finite() && scale > 0.
                                    && (f64::from(display.width) / scale).round() == f64::from(s.width)
                                    && (f64::from(display.height) / scale).round() == f64::from(s.height),
                                    "Desktop resolution change requires a qualified native backend");
                                    s.width = 0;
                                    s.height = 0;
                                }
                                _ => {}
                            }
                        }
                        let keep_alive = self.on_message(message).await;
                        self.sync_desktop_view();
                        return Ok(keep_alive);
                    }
                    DesktopEvent::Video { .. } => bail!("Invalid desktop video direction"),
                    DesktopEvent::Flushed(DesktopReceipt::LoginSuccess) => {
                        let desktop = self.desktop_v1.as_mut().context("Missing desktop")?;
                        desktop
                            .io
                            .as_mut()
                            .context("Missing desktop writer")?
                            .arm()?;
                        desktop.active = true;
                        self.on_remote_authorized();
                        self.update_scoped_login_options().await;
                        self.sync_desktop_view();
                        self.try_sub_monitor_services();
                    }
                    DesktopEvent::Flushed(receipt) => {
                        let desktop = self.desktop_v1.as_mut().context("Missing desktop")?;
                        flushed_video(&mut desktop.fetch, &mut desktop.early_fetch, receipt);
                    }
                    DesktopEvent::Wake => {}
                }
            }
        }
        Ok(true)
    }

    async fn check_desktop_input_option(&mut self, option: &OptionMessage) -> ResultType<()> {
        let desktop = self.desktop_v1.as_mut().context("Missing desktop")?;
        if !desktop
            .profile
            .requirements()
            .permits(HostPermission::Keyboard)
        {
            return Ok(());
        }
        match option.disable_keyboard.enum_value() {
            Ok(BoolOption::Yes) => {
                if let Some(input) = desktop.input.take() {
                    let io = desktop.io.as_mut().context("Missing desktop writer")?;
                    let finish = input.finish();
                    tokio::pin!(finish);
                    let inactivity =
                        self.auto_disconnect_timer
                            .as_ref()
                            .and_then(|(last, minutes)| {
                                last.checked_add(Duration::from_secs(minutes.saturating_mul(60)))
                            });
                    loop {
                        io.advance(&mut self.stream)?;
                        tokio::select! {
                            biased;
                            _ = async {match inactivity {
                                Some(deadline) => time::sleep_until(deadline).await,
                                None => pending().await,
                            }} => bail!("Connection failed due to inactivity"),
                            result = &mut finish => { result?; break; },
                            event = io.next_event_while(&mut self.stream, false) => match event? {
                                DesktopEvent::Flushed(receipt) => flushed_video(&mut desktop.fetch, &mut desktop.early_fetch, receipt),
                                DesktopEvent::Wake => {},
                                _ => bail!("Unexpected input while retiring desktop keyboard"),
                            }
                        }
                    }
                }
            }
            Ok(BoolOption::No) if desktop.input.is_none() && self.keyboard => {
                self.enable_desktop_input()?;
            }
            _ => {}
        }
        Ok(())
    }

    fn desktop_keyboard_allowed(&self) -> bool {
        let captured = self.desktop_v1.as_ref().is_some_and(|desktop| {
            desktop
                .profile
                .requirements()
                .permits(HostPermission::Keyboard)
                && desktop
                    .cm_login
                    .is_some_and(|(login, _)| self.login_scope == Some(login))
        }) && !self.managed_denials.blocks_switch("keyboard");
        #[cfg(target_os = "macos")]
        {
            captured && self.keyboard && self.desktop_v1.as_ref().is_some_and(HostDesktop::authority_current)
        }
        #[cfg(not(target_os = "macos"))]
        {
            captured && !crate::managed_policy::host::SessionRestrictions::admit()
                .0
                .blocks_switch("keyboard")
                && Self::is_permission_enabled_locally(keys::OPTION_ENABLE_KEYBOARD)
                && Self::permission(keys::OPTION_ENABLE_KEYBOARD, &self.control_permissions)
        }
    }

    fn enable_desktop_input(&mut self) -> ResultType<()> {
        ensure!(
            self.desktop_keyboard_allowed(),
            "Desktop keyboard authorization changed"
        );
        let desktop = self.desktop_v1.as_mut().context("Missing desktop")?;
        if desktop.input.is_none() {
            let cm = desktop.cm.as_ref().context("Missing desktop CM")?;
            let (_, seat) = desktop.cm_login.context("Missing bound desktop login")?;
            desktop.input = Some(InputOwner::prepare(
                desktop.egress.clone(),
                cm.control.clone(),
                self.inner.id,
                seat,
                cm.generation(),
            )?);
        }
        Ok(())
    }

    pub(super) fn publish_desktop_switch(&self, display: usize, snapshot: Option<Message>) -> bool {
        let Some(subscriber) = &self.inner.desktop_egress else {
            return true;
        };
        let result = (|| -> ResultType<()> {
            let snapshot = snapshot.context("Selected desktop switch has no monitor snapshot")?;
            subscriber.queue(Arc::new(snapshot))?;
            let current = self.desktop_capture_set();
            let mut next = current.clone();
            if !crate::common::is_support_multi_ui_session(&self.lr.version) {
                next.retain(|&index| index != self.display_idx as i32);
            }
            let display = i32::try_from(display)?;
            if !next.contains(&display) {
                next.push(display);
                next.sort_unstable();
            }
            if next != current {
                self.publish_desktop_capture_set(&next)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            log::trace!("Desktop switch failed: {error}");
            subscriber.egress.retire();
            return false;
        }
        true
    }

    fn desktop_capture_set(&self) -> Vec<i32> {
        let Some(egress) = self.inner.desktop_egress() else {
            return Vec::new();
        };
        (0..desktop_ingress::MAX_DISPLAYS as i32)
            .filter(|&i| egress.current_display(i).is_some())
            .collect()
    }

    fn publish_desktop_capture_set(&self, set: &[i32]) -> ResultType<()> {
        let egress = self
            .inner
            .desktop_egress()
            .context("Missing desktop egress")?;
        let fetched = if self.video_ack_required {
            FetchPolicy::PeerAck
        } else {
            FetchPolicy::OnFlush
        };
        let permit = egress.try_reserve(size_of::<Message>() + 128, 64)?;
        egress.try_capture_set(permit, set, fetched)?;
        Ok(())
    }

    pub(super) fn set_desktop_display_subscriptions(
        &self,
        include: &[usize],
        keep: Option<&[usize]>,
    ) -> bool {
        let Some(egress) = self.inner.desktop_egress() else {
            return true;
        };
        let current = self.desktop_capture_set();
        let next = updated_desktop_displays(&current, include, keep);
        if let Err(error) = self.publish_desktop_capture_set(&next) {
            log::trace!("Desktop capture set failed: {error}");
            egress.retire();
            return false;
        }
        true
    }

    fn submit_desktop_input(&mut self, message: Message) -> ResultType<()> {
        if !self.peer_keyboard_enabled() {
            self.update_auto_disconnect_timer();
            return Ok(());
        }
        let desktop = self.desktop_v1.as_ref().context("Missing desktop")?;
        let input = desktop
            .input
            .as_ref()
            .context("Missing selected desktop input owner")?;
        let permit = input.reserve(&message)?;
        match message.union {
            Some(message::Union::KeyEvent(key)) => {
                let mapped_modifier = match key.mode.enum_value() {
                    Ok(KeyboardMode::Map) => Some(crate::keyboard::keycode_to_rdev_key(key.chr())),
                    Ok(KeyboardMode::Translate) if key.has_chr() => {
                        Some(crate::keyboard::keycode_to_rdev_key(key.chr() & 0xffff))
                    }
                    _ => None,
                }
                .filter(crate::keyboard::is_modifier)
                .is_some();
                let press = if cfg!(target_os = "linux") {
                    (key.press || key.down) && !(crate::is_modifier(&key) || mapped_modifier)
                } else {
                    key.press
                };
                let press = press
                    && !matches!(
                        key.union,
                        Some(key_event::Union::Unicode(_) | key_event::Union::Seq(_))
                    );
                input.key(permit, key, press)?;
                MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
            }
            Some(message::Union::MouseEvent(mut mouse)) => {
                #[cfg(target_os = "macos")]
                if let Some(subscriber) = &self.inner.desktop_egress {
                    let mut view = subscriber.view.lock().unwrap();
                    let current = view.current;
                    view.retina.on_mouse_event(&mut mouse, current);
                }
                let left_up = is_left_up(&mouse);
                input.mouse(permit, mouse, true, self.show_my_cursor)?;
                if left_up {
                    CLICK_TIME.store(get_time(), Ordering::SeqCst);
                } else {
                    MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
                }
            }
            Some(message::Union::PointerDeviceEvent(pointer)) => {
                input.pointer(permit, pointer)?;
                MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
            }
            _ => bail!("Unexpected desktop input"),
        }
        self.update_auto_disconnect_timer();
        Ok(())
    }

    async fn handle_desktop_cm(&mut self, data: ipc::Data) -> ResultType<()> {
        match data {
            ipc::Data::Authorize if !self.authorized => {
                ensure!(
                    self.login_scope.is_some() && self.transport_v1_login_ready(),
                    "Desktop approval expired"
                );
                self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::Click);
                self.trusted_device = None;
                self.require_2fa.take();
                ensure!(
                    self.send_logon_response_and_keep_alive().await,
                    "Desktop approval failed"
                );
                self.try_start_cm(
                    self.lr.my_id.clone(),
                    self.lr.my_name.clone(),
                    self.authorized,
                );
            }
            ipc::Data::ClickTime(_) => {
                self.send_to_cm(ipc::Data::ClickTime(CLICK_TIME.load(Ordering::SeqCst)))
            }
            ipc::Data::SwitchPermission { name, enabled } => {
                ensure!(
                    name == "keyboard" && enabled,
                    "Unsupported desktop CM permission"
                );
                ensure!(
                    self.desktop_keyboard_allowed(),
                    "Desktop keyboard permission denied"
                );
                if self.authorized && !self.disable_keyboard {
                    self.enable_desktop_input()?;
                }
                self.keyboard = true;
                self.send_to_cm(ipc::Data::SwitchPermission { name, enabled });
                self.send_permission(Permission::Keyboard, true).await;
                if self.services_subed {
                    if let Some(server) = self.server.upgrade() {
                        server
                            .write()
                            .unwrap()
                            .subscribe(NAME_CURSOR, self.inner.clone(), true);
                    }
                }
            }
            ipc::Data::ChatMessage { text } if self.authorized => {
                let mut misc = Misc::new();
                misc.set_chat_message(ChatMessage {
                    text,
                    ..Default::default()
                });
                let mut reply = Message::new();
                reply.set_misc(misc);
                self.send(reply).await;
                self.chat_unanswered = false;
            }
            _ => bail!("Unsupported desktop CM event"),
        }
        Ok(())
    }
}

pub(super) fn updated_desktop_displays(
    current: &[i32],
    include: &[usize],
    keep: Option<&[usize]>,
) -> Vec<i32> {
    (0..desktop_ingress::MAX_DISPLAYS)
        .filter(|&i| {
            include.contains(&i)
                || (current.contains(&(i as i32)) && keep.map_or(true, |keep| keep.contains(&i)))
        })
        .map(|i| i as i32)
        .collect()
}

pub(super) fn check_desktop_options(option: &mut OptionMessage) -> ResultType<()> {
    ensure!(
        option.show_my_cursor.enum_value() != Ok(BoolOption::Yes)
            && option.lock_after_session_end.enum_value() != Ok(BoolOption::Yes)
            && option.privacy_mode.enum_value() != Ok(BoolOption::Yes)
            && option.block_input.enum_value() != Ok(BoolOption::Yes)
            && option.enable_file_transfer.enum_value() != Ok(BoolOption::Yes)
            && option.terminal_persistent.enum_value() != Ok(BoolOption::Yes),
        "Optional desktop operation is outside the selected profile"
    );
    // These paths never start under this ceiling. An explicit off must not invoke
    // clipboard cleanup, whiteboard IPC, or a legacy block-input worker.
    option.enable_file_transfer = BoolOption::NotSet.into();
    option.show_my_cursor = BoolOption::NotSet.into();
    option.block_input = BoolOption::NotSet.into();
    option.privacy_mode = BoolOption::NotSet.into();
    option.terminal_persistent = BoolOption::NotSet.into();
    Ok(())
}
