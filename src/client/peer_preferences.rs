use super::LoginConfigHandler;
use hbb_common::config::{PeerConfig, PeerDisplayOption};
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use {
    crate::managed_policy::display::{self, Rules as DisplayRules},
    base::message_proto::{option_message::BoolOption, OptionMessage},
    hbb_common::rendezvous_proto::ConnType,
};

impl LoginConfigHandler {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(crate) fn capture_peer_display(&mut self) {
        self.capture_peer_display_with_rules(&DisplayRules::current());
        self.capture_outgoing_recording();
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    fn capture_outgoing_recording(&mut self) {
        self.auto_record_outgoing = crate::managed_policy::local_ui::current_value(
            base::config::keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING,
        );
        if self.auto_record_outgoing == Some(false) {
            self.record_state = false;
        }
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(crate) fn recapture_peer_display(&mut self) -> bool {
        let rules = DisplayRules::current();
        let had_restrictions = self.peer_display.has_session_restrictions();
        if had_restrictions || rules.has_session_restrictions() {
            let raw = self.load_config();
            self.config.view_only = raw.view_only;
            self.config.disable_audio = raw.disable_audio;
            self.config.disable_clipboard = raw.disable_clipboard;
            self.config.enable_file_copy_paste = raw.enable_file_copy_paste;
            self.config.sync_init_clipboard = raw.sync_init_clipboard;
            self.config.lock_after_session_end = raw.lock_after_session_end;
            self.config.privacy_mode = raw.privacy_mode;
            self.config.terminal_persistent = raw.terminal_persistent;
            let key = "privacy-mode-impl-key";
            if let Some(implementation) = raw.options.get(key) {
                self.config
                    .options
                    .insert(key.to_owned(), implementation.clone());
            } else {
                self.config.options.remove(key);
            }
        }
        self.capture_peer_display_with_rules(&rules);
        self.capture_outgoing_recording();
        had_restrictions || self.peer_display.has_session_restrictions()
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(super) fn capture_peer_display_with_rules(&mut self, rules: &DisplayRules) {
        let had_managed_video = self.has_managed_custom_video();
        let conn_type = self.conn_type;
        let hardware_kvm = self.request_kvm_input().is_some();
        self.peer_display.capture(rules, &self.id, |option| {
            restriction_applies(option, conn_type, hardware_kvm)
        });
        if had_managed_video || self.has_managed_custom_video() {
            *self.custom_fps.lock().unwrap() = None;
        }
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(crate) fn peer_display_value(&self, option: PeerDisplayOption) -> Option<&str> {
        self.peer_display.get(option)
    }

    #[cfg(all(
        feature = "flutter",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    pub(crate) fn peer_display_locked(&self, key: &str) -> bool {
        if key == "privacy-mode" {
            return self.privacy_entry_denied();
        }
        display::option_for_key(key)
            .is_some_and(|option| self.peer_display_edit_locked(option, &DisplayRules::current()))
    }

    #[cfg(all(
        feature = "flutter",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    pub(crate) fn refresh_peer_display_ui(&self) -> bool {
        self.peer_display.refresh_ui()
    }

    #[cfg(all(
        feature = "flutter",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    pub(crate) fn peer_display_managed(&self, key: &str) -> bool {
        display::option_for_key(key).is_some_and(|option| {
            self.peer_display.get(option).is_some()
                && (!is_follow_preference(option) || self.conn_type == ConnType::DEFAULT_CONN)
        })
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(crate) fn managed_follow_options(
        &mut self,
        eligible: bool,
        rules: &DisplayRules,
    ) -> Option<OptionMessage> {
        let mut options = OptionMessage::default();
        self.update_managed_follow_options(eligible, rules, &mut options)
            .then_some(options)
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    fn update_managed_follow_options(
        &mut self,
        eligible: bool,
        rules: &DisplayRules,
        options: &mut OptionMessage,
    ) -> bool {
        if self.conn_type != ConnType::DEFAULT_CONN {
            return false;
        }
        self.peer_display.follow_eligible = eligible;
        let mut changed = false;
        if let Some(requested) = self.peer_display.get(PeerDisplayOption::FollowRemoteCursor) {
            let view_only = self.is_view_only();
            let follow =
                eligible && requested == "Y" && (view_only || rules.cursor_can_follow(&self.id));
            if follow != self.peer_display.follow_cursor_applied {
                self.peer_display.follow_cursor_applied = follow;
                let shown = view_only
                    || follow
                    || rules
                        .resolve(PeerDisplayOption::ShowRemoteCursor, Some(&self.id))
                        .map_or(self.config.show_remote_cursor.v, |value| value == "Y");
                options.follow_remote_cursor = follow_flag(follow).into();
                options.show_remote_cursor = follow_flag(shown).into();
                changed = true;
            }
        }
        if let Some(requested) = self.peer_display.get(PeerDisplayOption::FollowRemoteWindow) {
            let follow = eligible && requested == "Y";
            if follow != self.peer_display.follow_window_applied {
                self.peer_display.follow_window_applied = follow;
                options.follow_remote_window = follow_flag(follow).into();
                changed = true;
            }
        }
        changed
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(super) fn managed_follow_state(&self, option: PeerDisplayOption) -> Option<bool> {
        self.peer_display.get(option)?;
        let applied = match option {
            PeerDisplayOption::FollowRemoteCursor => self.peer_display.follow_cursor_applied,
            PeerDisplayOption::FollowRemoteWindow => self.peer_display.follow_window_applied,
            _ => return None,
        };
        Some(self.conn_type == ConnType::DEFAULT_CONN && applied)
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(super) fn managed_initial_follow_options(&self, options: &mut OptionMessage) {
        let initial = if self.conn_type == ConnType::DEFAULT_CONN {
            BoolOption::No
        } else {
            BoolOption::NotSet
        };
        if self
            .managed_follow_state(PeerDisplayOption::FollowRemoteCursor)
            .is_some()
        {
            options.follow_remote_cursor = initial.into();
        }
        if self
            .managed_follow_state(PeerDisplayOption::FollowRemoteWindow)
            .is_some()
        {
            options.follow_remote_window = initial.into();
        }
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(super) fn peer_display_edit_locked(
        &self,
        option: PeerDisplayOption,
        rules: &DisplayRules,
    ) -> bool {
        self.peer_display.locked(option)
            || (restriction_applies(option, self.conn_type, self.request_kvm_input().is_some())
                && rules.locked(option))
            || (is_follow_preference(option)
                && self.peer_display.get(option).is_some()
                && (self.conn_type != ConnType::DEFAULT_CONN
                    || !self.peer_display.follow_eligible
                    || (option == PeerDisplayOption::FollowRemoteCursor
                        && !self.is_view_only()
                        && !rules.cursor_can_follow(&self.id))))
            || (option == PeerDisplayOption::ShowRemoteCursor
                && self.peer_display.follow_cursor_applied
                && !rules.applies_to(PeerDisplayOption::ShowRemoteCursor))
    }

    pub(crate) fn is_view_only(&self) -> bool {
        self.get_toggle_option("view-only")
    }

    pub(crate) fn initial_clipboard_enabled(&self) -> bool {
        self.get_toggle_option(base::config::keys::OPTION_SYNC_INIT_CLIPBOARD)
    }

    pub(super) fn privacy_requested(&self) -> bool {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if let Some(value) = self.peer_display.get(PeerDisplayOption::PrivacyMode) {
            return value == "Y";
        }
        self.config.privacy_mode.v
    }

    pub(crate) fn privacy_entry_denied(&self) -> bool {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if restriction_applies(
            PeerDisplayOption::PrivacyMode,
            self.conn_type,
            self.request_kvm_input().is_some(),
        ) {
            return self.peer_display.get(PeerDisplayOption::PrivacyMode) == Some("N")
                || DisplayRules::current()
                    .resolve(PeerDisplayOption::PrivacyMode, None)
                    .as_deref()
                    == Some("N");
        }
        false
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(super) fn privacy_protected(&self, rules: &DisplayRules) -> bool {
        self.peer_display_edit_locked(PeerDisplayOption::PrivacyMode, rules)
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(crate) fn protected_privacy_implementation(&self) -> Option<&str> {
        self.privacy_protected(&DisplayRules::current()).then(|| {
            self.peer_display
                .privacy_implementation
                .as_deref()
                .unwrap_or_default()
        })
    }

    pub(super) fn save_peer_display_preference<T: ToString>(
        &mut self,
        #[cfg_attr(
            not(any(windows, target_os = "linux", target_os = "macos")),
            allow(unused_variables)
        )]
        option: PeerDisplayOption,
        value: T,
        edit: impl FnOnce(&mut PeerConfig, T),
    ) {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        {
            let rules = DisplayRules::current();
            if self.peer_display_edit_locked(option, &rules) {
                return;
            }
            let managed = self.peer_display.get(option).is_some() || rules.applies_to(option);
            let effective = managed.then(|| value.to_string());
            if effective
                .as_deref()
                .is_some_and(|value| !display::valid_peer_value(option, value))
            {
                return;
            }
            let mut config = self.load_config();
            edit(&mut config, value);
            if self.save_display_config(config, &rules, Some(option)) {
                if let Some(effective) = effective {
                    self.peer_display.edit(option, effective);
                }
            }
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            let mut config = self.load_config();
            edit(&mut config, value);
            self.save_config(config);
        }
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(super) fn save_nested_display_option(
        &mut self,
        option: PeerDisplayOption,
        value: &str,
        rules: &DisplayRules,
    ) -> bool {
        let managed = self.peer_display.get(option).is_some() || rules.applies_to(option);
        if !managed && (!rules.preserves_peer_preferences() || !matches!(value, "Y" | "N" | "")) {
            return false;
        }
        if self.peer_display_edit_locked(option, rules) || !matches!(value, "Y" | "N" | "") {
            return true;
        }
        let enabled = value == "Y";
        let mut config = self.load_config();
        config.options.insert(
            option.key().to_owned(),
            if enabled { "Y" } else { "" }.to_owned(),
        );
        if self.save_display_config(config, rules, Some(option)) {
            self.peer_display
                .edit(option, if enabled { "Y" } else { "N" }.to_owned());
        }
        true
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(super) fn update_peer_display_toggle(
        &mut self,
        changed: Option<PeerDisplayOption>,
        name: &str,
        rules: &DisplayRules,
        option: &mut OptionMessage,
    ) {
        if let Some(changed) = changed {
            if let Some(was_enabled) = self.peer_display.get(changed).map(|value| value == "Y") {
                let value = if was_enabled { "N" } else { "Y" };
                self.peer_display.edit(changed, value.to_owned());
            }
        }
        if !matches!(
            name,
            "follow-remote-cursor" | "follow-remote-window" | "show-remote-cursor" | "view-only"
        ) {
            return;
        }
        match changed.and_then(|changed| self.managed_follow_state(changed)) {
            Some(enabled) if name == "follow-remote-cursor" => {
                option.follow_remote_cursor = follow_flag(enabled).into();
            }
            Some(enabled) if name == "follow-remote-window" => {
                option.follow_remote_window = follow_flag(enabled).into();
            }
            _ => {}
        }
        self.update_managed_follow_options(self.peer_display.follow_eligible, rules, option);
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn restriction_applies(option: PeerDisplayOption, conn_type: ConnType, hardware_kvm: bool) -> bool {
    if !option.is_session_restriction() {
        return true;
    }
    if hardware_kvm {
        return false;
    }
    match option {
        PeerDisplayOption::DisableAudio => {
            matches!(conn_type, ConnType::DEFAULT_CONN | ConnType::VIEW_CAMERA)
        }
        PeerDisplayOption::TerminalPersistent => conn_type == ConnType::TERMINAL,
        _ => conn_type == ConnType::DEFAULT_CONN,
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn is_follow_preference(option: PeerDisplayOption) -> bool {
    matches!(
        option,
        PeerDisplayOption::FollowRemoteCursor | PeerDisplayOption::FollowRemoteWindow
    )
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn follow_flag(enabled: bool) -> BoolOption {
    if enabled {
        BoolOption::Yes
    } else {
        BoolOption::No
    }
}
