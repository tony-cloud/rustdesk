use super::*;
use crate::{
    client::{
        desktop_decode::DesktopMailbox,
        desktop_peer_commit,
        desktop_publication::{DesktopNotice, DesktopPublication},
    },
    transport_v1::{
        admission::RecoveryHandoff,
        desktop_ingress::{self, DesktopPhase, DesktopRole, MAX_CONTROL_PLAINTEXT, MAX_DISPLAYS},
        desktop_io::{
            DesktopEgress, DesktopError, DesktopEvent, DesktopIo, DesktopReceipt, DisplayEpoch,
            FetchPolicy,
        },
        desktop_sender::{DesktopCommand, DesktopSender},
        recovery::{FileStop, Recovery, Terminal},
        session::ReserveError,
        vp8::MediaRecord,
    },
};
use hbb_common::{
    anyhow::{bail, ensure, Context},
    sodiumoxide::crypto::secretbox::MACBYTES,
    tokio::sync::watch,
    ResultType,
};
use std::mem::size_of;

const WIDTH: i32 = 1280;
const HEIGHT: i32 = 720;
const CURSOR_SLOTS: usize = 32;
const CURSOR_BYTES: usize = 8 * 1024 * 1024;

struct ViewerDisplays {
    displays: Vec<DisplayInfo>,
    mailboxes: HashMap<i32, Arc<DesktopMailbox>>,
    #[cfg(all(feature = "flutter", target_os = "macos"))]
    render: crate::flutter::desktop_render::Round,
}

impl Drop for ViewerDisplays {
    fn drop(&mut self) {
        for mailbox in self.mailboxes.values() {
            mailbox.retire();
        }
    }
}

fn round_open(close: &watch::Receiver<bool>) -> bool {
    close.has_changed().is_ok() && !*close.borrow()
}

fn validate_displays(displays: &[DisplayInfo]) -> ResultType<()> {
    ensure!(
        !displays.is_empty()
            && displays.len() <= MAX_DISPLAYS
            && displays.iter().all(|display| {
                display.width == WIDTH
                    && display.height == HEIGHT
                    && display.scale.is_finite()
                    && display.scale >= 0.0
            }),
        "Unsupported selected desktop display configuration"
    );
    Ok(())
}

fn same_display(previous: &DisplayInfo, current: &DisplayInfo) -> bool {
    previous.x == current.x
        && previous.y == current.y
        && previous.width == current.width
        && previous.height == current.height
        && previous.name == current.name
        && previous.online == current.online
        && previous.scale == current.scale
}

async fn next_command(sender: &DesktopSender) -> ResultType<DesktopCommand> {
    loop {
        if let Some(command) = sender.pop()? {
            return Ok(command);
        }
        sender.wake().await;
    }
}

#[derive(Default)]
struct ViewerCursors {
    definitions: HashSet<(u64, u64)>,
    bytes: usize,
}

impl ViewerCursors {
    fn admit(&mut self, cursor: &CursorData) -> ResultType<u64> {
        let id = CursorDedupe::name(cursor);
        let entry = (cursor.id, id);
        if self.definitions.contains(&entry) {
            return Ok(id);
        }
        let bytes = self.bytes
            + cursor.colors.len()
            + (cursor.width as usize) * (cursor.height as usize) * 4;
        ensure!(
            self.definitions.len() < CURSOR_SLOTS && bytes <= CURSOR_BYTES,
            "Selected desktop cursor cache is full"
        );
        self.definitions.insert(entry);
        self.bytes = bytes;
        Ok(id)
    }
}

impl<T: InvokeUiSession> Remote<T> {
    pub(super) fn select_desktop_path(
        &self,
        peer: &Stream,
        close: &watch::Receiver<bool>,
    ) -> ResultType<Option<RecoveryHandoff>> {
        if !self.handler.is_default() {
            return Ok(None);
        }
        let recovery = self
            .handler
            .connection_round_state
            .lock()
            .unwrap()
            .take_transport_v1_desktop_recovery(self.round, close, peer)?;
        let sender = self.sender.desktop_gate();
        if recovery.is_some() {
            ensure!(
                crate::transport_v1::viewer::may_offer_desktop_recovery()
                    && self.handler.ui_handler.desktop_renderer_ready()
                    && sender.is_some(),
                "QUIC Desktop viewer has no qualified renderer or round sender"
            );
        } else {
            if let Some(sender) = sender {
                sender.select_base()?;
            }
            #[cfg(all(feature = "flutter", target_os = "macos"))]
            if let Some(owner) = self.handler.ui_handler.desktop_render_owner() {
                let state = self.handler.connection_round_state.lock().unwrap();
                if state
                    .transport_v1_close_for(self.round)
                    .is_some_and(|original| close.same_channel(&original) && !*original.borrow())
                {
                    owner.select_base();
                }
            }
        }
        Ok(recovery)
    }

    pub(super) async fn end_desktop_path(
        &mut self,
        peer: &Stream,
        close: &watch::Receiver<bool>,
        result: ResultType<()>,
    ) {
        let sender = self.sender.desktop_gate();
        let quiet = !round_open(close) || sender.is_some_and(|s| s.explicitly_closed());
        if let Some(sender) = sender {
            sender.retire();
        }
        if let Some(leg) = peer.quic_control() {
            leg.close();
        }
        self.video_threads.clear();
        self.is_connected = false;
        if let Err(error) = result {
            if !quiet {
                self.handler
                    .show_transport_v1_start_error(self.round, &error.to_string());
            }
        }
        self.handle_disconnected(self.round);
        Self::drain_file_leg(peer).await;
    }

    pub(super) async fn run_desktop_loop(
        &mut self,
        peer: &mut Stream,
        mut close: watch::Receiver<bool>,
        mut handoff: RecoveryHandoff,
        direct: bool,
    ) -> ResultType<()> {
        let sender = self
            .sender
            .desktop_gate()
            .context("Missing desktop round sender")?
            .clone();
        let stop = FileStop::new(&handoff.setup.authority)?;
        let authority = handoff.setup.authority.check();
        let publication = Arc::new(DesktopPublication::new(
            self.round,
            self.handler.connection_round_state.clone(),
            close.clone(),
            authority.clone(),
        ));
        let egress =
            DesktopEgress::new(peer, DesktopRole::Viewer, authority.clone(), stop.clone())?;
        #[cfg(all(feature = "flutter", target_os = "macos"))]
        let render = self
            .handler
            .ui_handler
            .start_desktop_render(publication.clone(), egress.clone())
            .context("Selected desktop texture is unavailable")?;
        sender.select_recovery(&egress)?;
        peer.set_send_timeout(SEC30.as_millis() as u64);
        peer.set_max_packet_length(MAX_CONTROL_PLAINTEXT + MACBYTES);
        ensure!(round_open(&close), "Desktop round ended");
        let Some((pi, installed)) = (tokio::select! {
            biased;
            _ = close.changed() => return Ok(()),
            _ = authority.revoked() => return Err(Terminal::Revoked.into()),
            _ = sender.closed() => { sender.check_open()?; return Err(Terminal::StreamClosed.into()) },
            result = async {
                let Some(pi) = self.desktop_login(peer, &sender, &publication).await? else { return Ok(None) };
                #[cfg(all(feature = "flutter", target_os = "macos"))]
                render.check()?;
                self.validate_desktop_login(&pi)?;
                ensure!(handoff.matches_leg(peer), "Desktop login leg changed");
                handoff.setup.authority.confirm_current().await?;
                let installed = handoff.setup.inspect().await?;
                Ok::<_, hbb_common::anyhow::Error>(Some((pi, installed)))
            } => result?,
        }) else {
            return Ok(());
        };
        let recovery = Recovery::start(
            handoff.verified,
            handoff.setup,
            u64::from(self.round),
            true,
            stop,
        )?;
        let mut io = DesktopIo::start(peer, egress.clone(), recovery)?;
        installed.submit(|| {
            ensure!(round_open(&close), "Desktop round ended");
            sender.authorize()?;
            Ok::<_, hbb_common::anyhow::Error>(())
        })??;
        let mut displays = ViewerDisplays {
            displays: pi.displays.clone(),
            mailboxes: HashMap::new(),
            #[cfg(all(feature = "flutter", target_os = "macos"))]
            render,
        };
        egress.apply_capture_set(&[pi.current_display], FetchPolicy::OnFlush)?;
        io.arm()?;
        io.check_current()?;
        ensure!(round_open(&close), "Desktop round ended");
        let recent = tokio::select! {
            biased;
            _ = close.changed() => return Ok(()),
            _ = authority.revoked() => return Err(Terminal::Revoked.into()),
            _ = sender.closed() => { sender.check_open()?; return Err(Terminal::StreamClosed.into()) },
            saved = desktop_peer_commit::save_recent(self.handler.lc.clone(), pi.clone(), authority.clone()) => saved?,
        };
        let Some(()) = recent else {
            return Ok(());
        };
        self.publish_desktop_login(pi, &publication);
        let mut cursors = ViewerCursors::default();
        let mut status = crate::rustdesk_interval(time::interval(Duration::from_secs(1)));
        let mut status_at = Instant::now();
        loop {
            if !round_open(&close) || sender.explicitly_closed() {
                return Ok(());
            }
            #[cfg(all(feature = "flutter", target_os = "macos"))]
            displays.render.check()?;
            sender.check_open()?;
            io.advance(peer)?;
            tokio::select! {
                _ = close.changed() => return Ok(()),
                event = io.next_event(peer) => {
                    #[cfg(all(feature = "flutter", target_os = "macos"))]
                    displays.render.check()?;
                    match event? {
                        DesktopEvent::Inbound(message) => {
                            self.data_count.fetch_add(message.compute_size() as usize, Ordering::Relaxed);
                            if !self.handle_desktop_peer(
                                message, peer, &egress, &close, &publication, &mut displays, &mut cursors,
                            ).await? { return Ok(()) }
                        }
                        DesktopEvent::Video { epoch, record } => {
                            self.data_count.fetch_add(record.plaintext_bytes(), Ordering::Relaxed);
                            self.stage_desktop_picture(&mut displays, &egress, &close, &publication, epoch, record)?;
                        }
                        DesktopEvent::Wake | DesktopEvent::Flushed(_) => {}
                    }
                },
                command = next_command(&sender) => {
                    egress.check_current()?;
                    if !round_open(&close) { return Ok(()) }
                    self.handle_desktop_command(command?, &egress, &displays)?;
                }
                _ = status.tick() => {
                    egress.check_current()?;
                    if !round_open(&close) { return Ok(()) }
                    self.desktop_quality_status(&egress, direct, &mut status_at)?;
                }
            }
        }
    }

    async fn desktop_login(
        &mut self,
        peer: &mut Stream,
        sender: &DesktopSender,
        publication: &DesktopPublication,
    ) -> ResultType<Option<PeerInfo>> {
        let mut status = crate::rustdesk_interval(time::interval(SEC30));
        let mut last_receive = Instant::now();
        let mut received = false;
        loop {
            tokio::select! {
                response = peer.next() => {
                    let bytes = response.context("Desktop login closed")??;
                    let (_, mut message) = desktop_ingress::decode(DesktopRole::Viewer, DesktopPhase::Login, &bytes)?;
                    last_receive = Instant::now();
                    if !received {
                        received = true;
                        self.handler.update_received(true);
                    }
                    self.data_count.fetch_add(bytes.len(), Ordering::Relaxed);
                    if message.has_login_response() {
                        let response = message.take_login_response();
                        let Some(trust) = self.trusted_device.respond_selected(
                            &response, self.handler.lc.clone(), publication.authority(),
                        ).await? else { return Ok(None) };
                        if let Some(warning) = trust.warning {
                            self.handler.ui_handler.post_desktop_notice(
                                DesktopNotice::TrustedDeviceError(&warning), publication,
                            );
                        }
                        let remembered = self.trusted_device.remembered
                            .response(&response, &self.handler.lc).await;
                        if publication.authority().current().is_none() { return Ok(None) }
                        match remembered {
                            Ok(Some(warning)) => crate::remembered::controller::warning(&self.handler, &warning),
                            Ok(None) => {}
                            Err(error) => {
                                self.handler.handle_login_error(&error.to_string());
                                return Ok(None);
                            }
                        }
                        match response.union {
                            Some(login_response::Union::PeerInfo(pi)) => return Ok(Some(pi)),
                            Some(login_response::Union::Error(error)) => {
                                if !self.handler.handle_login_error(&error) { return Ok(None); }
                            }
                            Some(_) => bail!("Unsupported desktop login result"),
                            None => bail!("Missing desktop login result"),
                        }
                    } else if let Some(message::Union::Misc(misc)) = message.union.as_ref() {
                        match misc.union.as_ref() {
                            Some(misc::Union::CloseReason(reason)) => bail!("{reason}"),
                            Some(misc::Union::PermissionInfo(permission)) => {
                                self.publish_desktop_permission(permission, publication)?;
                                continue;
                            }
                            _ => {}
                        }
                        if !self.handle_peer_message(message, peer).await { return Ok(None); }
                    } else if message.has_test_delay() && message.test_delay().time < 0 {
                        bail!("Desktop recovery proof arrived before login");
                    } else if !self.handle_peer_message(message, peer).await {
                        return Ok(None);
                    }
                }
                work = next_command(sender) => {
                    let DesktopCommand { data, permit: _permit } = work?;
                    if !self.handle_msg_from_ui(data, peer).await { return Ok(None) }
                }
                _ = status.tick() => ensure!(last_receive.elapsed() < SEC30, "Desktop login timed out"),
            }
        }
    }

    fn validate_desktop_login(&self, pi: &PeerInfo) -> ResultType<()> {
        ensure!(
            self.handler.is_default() && !self.kvm.requested(),
            "Unexpected desktop login"
        );
        ensure!(
            !pi.username.is_empty() || !pi.windows_sessions.sessions.is_empty(),
            "No active console user logged on"
        );
        validate_displays(&pi.displays)?;
        ensure!(
            (0..pi.displays.len() as i32).contains(&pi.current_display),
            "Missing selected desktop display"
        );
        let lc = self.handler.lc.read().unwrap();
        ensure!(
            lc.get_custom_resolution(pi.current_display)
                .is_none_or(|size| size == (WIDTH, HEIGHT)),
            "Saved resolution is outside the selected desktop profile"
        );
        ensure!(
            !lc.record_permission
                && !lc.record_state
                && !lc.privacy_requested()
                && lc.should_auto_login().is_empty()
                && lc.get_option("virtual-display").is_empty()
                && !*self.handler.server_file_transfer_enabled.read().unwrap()
                && !*self.handler.server_clipboard_enabled.read().unwrap(),
            "Desktop login permits an operation outside the selected envelope"
        );
        Ok(())
    }

    fn publish_desktop_login(
        &mut self,
        pi: PeerInfo,
        publication: &DesktopPublication,
    ) {
        self.set_peer_info(&pi);
        self.is_connected = true;
        for audit in [&self.handler.audit_guid, &self.handler.last_audit_note] {
            let mut audit = audit.lock().unwrap();
            if publication.with_authority(|| audit.clear()).is_none() {
                return;
            }
        }
        self.handler.ui_handler.post_desktop_notice(
            DesktopNotice::InitialPeerInfo(&pi), publication,
        );
    }

    fn stage_desktop_picture(
        &mut self,
        displays: &mut ViewerDisplays,
        egress: &DesktopEgress,
        close: &watch::Receiver<bool>,
        #[cfg_attr(not(all(feature = "flutter", target_os = "macos")), allow(unused_variables))]
        publication: &Arc<DesktopPublication>,
        epoch: DisplayEpoch,
        record: MediaRecord,
    ) -> ResultType<()> {
        ensure!(
            (0..displays.displays.len() as i32).contains(&epoch.display),
            "Unannounced desktop display"
        );
        let mailbox = match displays.mailboxes.entry(epoch.display) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                #[cfg(all(feature = "flutter", target_os = "macos"))]
                displays.render.capture(epoch);
                let display = usize::try_from(epoch.display)?;
                if !self.video_threads.contains_key(&display) {
                    self.new_desktop_video_thread(display);
                }
                let worker = self
                    .video_threads
                    .get(&display)
                    .context("Missing desktop decoder")?;
                entry.insert(DesktopMailbox::new(
                    egress.clone(),
                    epoch,
                    close.clone(),
                    worker.video_sender.clone(),
                    worker.frame_count.clone(),
                    #[cfg(all(feature = "flutter", target_os = "macos"))]
                    publication.clone(),
                )?)
            }
        };
        ensure!(mailbox.epoch() == epoch, "Selected desktop display changed");
        mailbox.offer(record)?;
        self.video_format = CodecFormat::VP8;
        Ok(())
    }

    fn new_desktop_video_thread(&mut self, display: usize) {
        let video_queue = Arc::new(RwLock::new(ArrayQueue::new(client::VIDEO_QUEUE_SIZE)));
        let (video_sender, video_receiver) = std::sync::mpsc::channel::<MediaData>();
        let decode_fps = Arc::new(RwLock::new(None));
        let frame_count = Arc::new(RwLock::new(0));
        let discard_queue = Arc::new(RwLock::new(false));
        let video_thread = VideoThread {
            video_queue: video_queue.clone(),
            video_sender,
            decode_fps: decode_fps.clone(),
            frame_count: frame_count.clone(),
            fps_control: Default::default(),
            discard_queue: discard_queue.clone(),
        };
        let handler = self.handler.ui_handler.clone();
        let kvm_native = self.kvm_native.clone();
        let mut session = self.handler.clone();
        session.sender = Arc::new(RwLock::new(Some(self.sender.clone())));
        crate::client::start_video_thread(
            session,
            self.round,
            display,
            video_receiver,
            video_queue,
            decode_fps,
            self.chroma.clone(),
            self.decode_hw.clone(),
            discard_queue,
            move |display: usize,
                  data: &mut scrap::ImageRgb,
                  _texture: *mut c_void,
                  pixelbuffer: bool| {
                *frame_count.write().unwrap() += 1;
                if let Some(round) = &kvm_native {
                    handler.publish_hardware_kvm_frame(round, display, data, _texture, pixelbuffer);
                    return;
                }
                if pixelbuffer {
                    handler.on_rgba(display, data);
                } else {
                    #[cfg(all(feature = "vram", feature = "flutter"))]
                    handler.on_texture(display, _texture);
                }
            },
        );
        self.video_threads.insert(display, video_thread);
    }

    async fn handle_desktop_peer(
        &mut self,
        mut message: Message,
        peer: &mut Stream,
        egress: &DesktopEgress,
        close: &watch::Receiver<bool>,
        publication: &DesktopPublication,
        displays: &mut ViewerDisplays,
        cursors: &mut ViewerCursors,
    ) -> ResultType<bool> {
        if !round_open(close) {
            return Ok(false);
        }
        egress.check_current()?;
        match message.union.as_ref() {
            Some(message::Union::TestDelay(delay)) => {
                ensure!(
                    !delay.from_client && delay.time >= 0,
                    "Unexpected desktop latency reply"
                );
                let status = QualityStatus {
                    delay: Some(delay.last_delay as _),
                    target_bitrate: Some(delay.target_bitrate as _),
                    codec_hw_encode: crate::client::decode_hw_encode(delay.hw_encode),
                    ..Default::default()
                };
                self.offer_desktop_control(egress, message, DesktopReceipt::Qos)?;
                self.handler.update_quality_status(status);
                return Ok(true);
            }
            Some(message::Union::PeerInfo(pi)) => {
                if !pi.displays.is_empty() {
                    validate_displays(&pi.displays)?;
                    for (display, old) in displays.displays.iter().enumerate() {
                        ensure!(
                            egress.current_display(display as i32).is_none()
                                || pi
                                    .displays
                                    .get(display)
                                    .is_some_and(|new| same_display(old, new)),
                            "Selected desktop display identity changed while captured"
                        );
                    }
                    displays.displays.clone_from(&pi.displays);
                }
                ensure!(
                    self.handler
                        .ui_handler
                        .post_desktop_notice(DesktopNotice::PeerInfoUpdate(pi), publication),
                    "Desktop display viewer ended"
                );
                return Ok(true);
            }
            Some(message::Union::Misc(misc)) => match misc.union.as_ref() {
                Some(misc::Union::CloseReason(reason)) => bail!("{reason}"),
                Some(misc::Union::CaptureDisplays(capture)) => {
                    ensure!(
                        capture
                            .set
                            .iter()
                            .all(|display| (0..displays.displays.len() as i32).contains(display)),
                        "Desktop capture set names an unannounced display"
                    );
                    egress.apply_capture_set(&capture.set, FetchPolicy::OnFlush)?;
                    #[cfg(all(feature = "flutter", target_os = "macos"))]
                    let render = &displays.render;
                    displays.mailboxes.retain(|display, mailbox| {
                        let retained = capture.set.contains(display);
                        if !retained {
                            mailbox.retire();
                            #[cfg(all(feature = "flutter", target_os = "macos"))]
                            render.retire_capture(mailbox.epoch());
                        }
                        retained
                    });
                    return Ok(true);
                }
                Some(misc::Union::PermissionInfo(permission)) => {
                    self.publish_desktop_permission(permission, publication)?;
                    return Ok(true);
                }
                Some(misc::Union::ChatMessage(chat)) => {
                    ensure!(
                        self.handler
                            .ui_handler
                            .post_desktop_notice(DesktopNotice::Chat(&chat.text), publication),
                        "Desktop chat viewer ended"
                    );
                    return Ok(true);
                }
                Some(misc::Union::SwitchDisplay(switch)) => {
                    let display = displays
                        .displays
                        .get(switch.display as usize)
                        .context("Unannounced desktop display")?;
                    ensure!(
                        display.x == switch.x
                            && display.y == switch.y
                            && display.width == switch.width
                            && display.height == switch.height,
                        "Selected desktop display geometry changed"
                    );
                    self.handler.handle_peer_switch_display(switch);
                    self.handler.set_display(
                        switch.x,
                        switch.y,
                        switch.width,
                        switch.height,
                        switch.cursor_embedded,
                        display.scale,
                    );
                    return Ok(true);
                }
                Some(
                    misc::Union::BackNotification(_)
                    | misc::Union::Uac(_)
                    | misc::Union::ForegroundWindowElevated(_)
                    | misc::Union::PortableServiceRunning(_)
                    | misc::Union::SupportedEncoding(_)
                    | misc::Union::FollowCurrentDisplay(_),
                ) => {}
                _ => bail!("Unexpected active desktop control"),
            },
            Some(message::Union::CursorData(cursor)) => {
                let id = cursors.admit(cursor)?;
                let peer_id = cursor.id;
                if self.cursor_dedupe.has_decoded(id) {
                    self.cursor_dedupe.record(peer_id, id);
                    self.handler.set_cursor_id(id.to_string());
                    return Ok(true);
                }
                #[cfg(feature = "flutter")]
                let compressed = cursor.colors.clone();
                let mut cursor = decode_cursor_data(message.take_cursor_data())?;
                egress.check_current()?;
                if !round_open(close) {
                    return Ok(false);
                }
                cursor.id = id;
                self.cursor_dedupe.record(peer_id, id);
                #[cfg(feature = "flutter")]
                self.keep_cursor_shape(cursor_shape(id, &cursor, &compressed));
                self.handler.set_cursor_data(cursor);
                return Ok(true);
            }
            Some(message::Union::CursorId(id)) => {
                ensure!(
                    cursors.definitions.iter().any(|(current, _)| current == id),
                    "Desktop cursor reference has no definition"
                );
                self.handler
                    .set_cursor_id(self.cursor_dedupe.id(*id).to_string());
                return Ok(true);
            }
            Some(message::Union::CursorPosition(_)) => {}
            _ => bail!("Unexpected active desktop record"),
        }
        // The allowed branches above complete in the local UI handlers.
        Ok(self.handle_peer_message(message, peer).await)
    }

    fn publish_desktop_permission(
        &self,
        changed: &PermissionInfo,
        publication: &DesktopPublication,
    ) -> ResultType<()> {
        let permission = changed
            .permission
            .enum_value()
            .ok()
            .context("Unknown desktop permission")?;
        ensure!(
            !changed.enabled || permission == Permission::Keyboard,
            "Desktop permission is outside the selected envelope"
        );
        let (name, state) = match permission {
            Permission::Keyboard => ("keyboard", Some(&self.handler.server_keyboard_enabled)),
            Permission::Clipboard => ("clipboard", Some(&self.handler.server_clipboard_enabled)),
            Permission::File => ("file", Some(&self.handler.server_file_transfer_enabled)),
            Permission::Audio => ("audio", None),
            Permission::Restart => ("restart", None),
            Permission::Recording => ("recording", None),
            Permission::BlockInput => ("block_input", None),
            Permission::PrivacyMode => ("privacy_mode", None),
        };
        publication
            .submit(|| -> ResultType<()> {
                if let Some(state) = state {
                    *state
                        .try_write()
                        .ok()
                        .context("Desktop permission state is busy")? = changed.enabled;
                }
                if permission == Permission::Recording {
                    let mut lc = self
                        .handler
                        .lc
                        .try_write()
                        .ok()
                        .context("Desktop record state is busy")?;
                    lc.record_permission = false;
                    lc.record_state = false;
                }
                Ok(())
            })
            .ok_or(Terminal::Revoked)??;
        ensure!(
            self.handler.ui_handler.post_desktop_notice(
                DesktopNotice::Permission(name, changed.enabled),
                publication,
            ),
            "Desktop permission viewer ended"
        );
        Ok(())
    }

    fn handle_desktop_command(
        &mut self,
        command: DesktopCommand,
        egress: &DesktopEgress,
        displays: &ViewerDisplays,
    ) -> ResultType<()> {
        match command.data {
            Data::Message(message) => {
                #[cfg(all(
                    feature = "flutter",
                    any(windows, target_os = "linux", target_os = "macos")
                ))]
                if !self.controller_allows_outgoing(&message) {
                    return Ok(());
                }
                let misc = message.misc();
                if misc.option().custom_fps > 0 {
                    self.last_auto_fps = None;
                }
                let refresh = match misc.union.as_ref() {
                    Some(misc::Union::RefreshVideo(_)) => Some(None),
                    Some(misc::Union::RefreshVideoDisplay(display)) => Some(Some(*display)),
                    _ => None,
                };
                egress.try_reliable(command.permit, message, DesktopReceipt::Reliable)?;
                if let Some(display) = refresh {
                    for (index, mailbox) in &displays.mailboxes {
                        if display.is_none() || display == Some(*index) {
                            mailbox.request_reset();
                        }
                    }
                }
            }
            Data::ResetDecoder(display) => {
                for (index, mailbox) in &displays.mailboxes {
                    if display.is_none() || display == Some(*index as usize) {
                        mailbox.request_reset();
                    }
                }
            }
            _ => bail!("Unexpected selected desktop command"),
        }
        Ok(())
    }

    fn offer_desktop_control(
        &self,
        egress: &DesktopEgress,
        message: Message,
        receipt: DesktopReceipt,
    ) -> ResultType<()> {
        let size = usize::try_from(message.compute_size())?;
        let retained = size_of::<Message>() + size * 2;
        let permit = if matches!(receipt, DesktopReceipt::Qos) {
            egress.try_reserve_control(retained, size)?
        } else {
            egress.try_reserve(retained, size)?
        };
        egress.try_reliable(permit, message, receipt)?;
        Ok(())
    }

    fn desktop_quality_status(
        &mut self,
        egress: &DesktopEgress,
        direct: bool,
        at: &mut Instant,
    ) -> ResultType<()> {
        let elapsed = at.elapsed().as_millis();
        if elapsed < 1000 {
            return Ok(());
        }
        *at = Instant::now();
        let bytes = self.data_count.swap(0, Ordering::Relaxed);
        let mut fps = HashMap::new();
        let mut min_decode_fps = None;
        for (display, thread) in &self.video_threads {
            let frames = std::mem::take(&mut *thread.frame_count.write().unwrap());
            fps.insert(*display, (frames as u128 * 1000 / elapsed) as i32);
            if frames != 0 {
                if let Some(speed) = *thread.decode_fps.read().unwrap() {
                    min_decode_fps =
                        Some(min_decode_fps.map_or(speed, |min: usize| min.min(speed)));
                }
            }
        }
        if let Some(speed) = min_decode_fps {
            let custom = *self.handler.lc.read().unwrap().custom_fps.lock().unwrap();
            let custom = custom.filter(|fps| (5..=30).contains(fps)).unwrap_or(30);
            let auto = (speed.saturating_mul(if direct { 9 } else { 8 }) / 10).clamp(1, custom);
            if self.last_auto_fps != Some(auto) {
                let mut misc = Misc::new();
                misc.set_option(OptionMessage {
                    custom_fps: auto as _,
                    ..Default::default()
                });
                let mut message = Message::new();
                message.set_misc(misc);
                match self.offer_desktop_control(egress, message, DesktopReceipt::Reliable) {
                    Ok(()) => self.last_auto_fps = Some(auto),
                    Err(error)
                        if error.downcast_ref::<DesktopError>()
                            == Some(&DesktopError::Credit(ReserveError::Full)) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        let chroma = match *self.chroma.read().unwrap() {
            Some(Chroma::I444) => "4:4:4",
            Some(Chroma::I420) => "4:2:0",
            None => "-",
        };
        self.handler.update_quality_status(QualityStatus {
            speed: Some(format!(
                "{:.2}kB/s",
                bytes as f32 * 1000.0 / elapsed as f32 / 1024.0
            )),
            fps,
            chroma: Some(chroma.to_owned()),
            codec_format: (self.video_format != CodecFormat::Unknown).then_some(self.video_format),
            codec_hw_decode: *self.decode_hw.read().unwrap(),
            ..Default::default()
        });
        Ok(())
    }
}
