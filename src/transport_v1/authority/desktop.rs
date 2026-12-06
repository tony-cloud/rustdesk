use super::*;
use crate::managed_policy::{
    desktop_source::VerifiedPolicy,
    host::{desktop_idle_minutes, SessionRestrictions},
};
use hbb_common::config::authority::PublicOptions;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Source {
    InstallationAndSeat,
    Store,
}

#[derive(Clone, Copy)]
pub(super) enum Request<'a> {
    Scoped(&'a AuthorityScope),
    Host(&'a DesktopHostCandidate),
}

impl Request<'_> {
    pub(super) fn is_host(self) -> bool {
        match self {
            Self::Scoped(scope) => scope.host.is_some(),
            Self::Host(_) => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Receipt {
    watch: NonZeroU64,
    sequence: u64,
}

struct Seen<T> {
    receipt: Receipt,
    baseline: Option<T>,
    dirty: bool,
}

impl<T> Seen<T> {
    fn new(receipt: Receipt) -> Self {
        Self {
            receipt,
            baseline: None,
            dirty: true,
        }
    }

    fn clean(&self, receipt: Receipt) -> Option<&T> {
        (self.receipt == receipt && !self.dirty)
            .then_some(self.baseline.as_ref())
            .flatten()
    }
}

#[derive(Default)]
pub(super) struct Sources {
    next_watch: u64,
    seat: Option<Seen<u32>>,
    store: Option<Seen<VerifiedPolicy>>,
    stopped: bool,
}

#[derive(Default)]
pub(super) struct Masking {
    recording: bool,
    clipboard: bool,
    files: bool,
    idle: bool,
}

fn contribution<'a>(
    options: &'a PublicOptions,
    key: &str,
) -> Result<Option<&'a str>, AuthorityError> {
    options
        .get(key)
        .map(|entry| entry.ok_or(AuthorityError::Denied))
        .transpose()
}

impl Masking {
    pub(super) fn changed(snapshot: &Snapshot, change: &Change) -> Self {
        let (stored, custom) = match change {
            Change::Stored(stored) => (stored, &snapshot.custom),
            Change::Custom(custom) => (&snapshot.stored, custom),
            _ => return Self::default(),
        };
        let old = &snapshot.custom;
        let option = keys::OPTION_ALLOW_AUTO_RECORD_INCOMING;
        let idle = |settings: &settings::CustomSettings| {
            settings
                .overwrites
                .get(keys::OPTION_ALLOW_AUTO_DISCONNECT)
                .flatten()
                .is_some_and(|value| value != "Y")
        };
        let explicit_timeout = |stored: &PublicOptions, custom: &settings::CustomSettings| {
            let timeout = keys::OPTION_AUTO_DISCONNECT_TIMEOUT;
            custom.overwrites.get(timeout).is_some() || stored.get(timeout).is_some()
        };
        Self {
            recording: old.overwrites.get(option).is_none()
                && custom.overwrites.get(option).is_some(),
            clipboard: old.one_way_clipboard != Some(false)
                && custom.one_way_clipboard == Some(false),
            files: old.one_way_file != Some(false) && custom.one_way_file == Some(false),
            idle: (!idle(old) && idle(custom))
                || (!explicit_timeout(&snapshot.stored, old) && explicit_timeout(stored, custom)),
        }
    }

    fn masks(&self, scope: &AuthorityScope, facts: DesktopHostFacts) -> bool {
        let Some(host) = &scope.host else {
            return false;
        };
        (self.recording && scope.desktop_incoming_recording_veto != Some(true))
            || (self.clipboard && host.host_to_viewer_clipboard)
            || (self.files && host.host_to_viewer_files)
            || (self.idle && facts.idle_minutes != Some(1))
    }
}

struct HostProjection {
    permissions: u16,
    clipboard_export: bool,
    files_export: bool,
    recording_veto: bool,
    idle_minutes: Option<u64>,
}

impl HostProjection {
    fn read(config: &Snapshot, policy: &VerifiedPolicy) -> Result<Self, AuthorityError> {
        const RECORD: &str = keys::OPTION_ALLOW_AUTO_RECORD_INCOMING;
        if !value(config, RECORD)
            .map(|option| !option2bool(RECORD, option.unwrap_or_default()))
            .unwrap_or(false)
        {
            return Err(AuthorityError::Denied);
        }

        let local = HostEffective::read(config).ok_or(AuthorityError::Denied)?;
        let has = |permission: HostPermission| {
            local.permissions & permission.bit() != 0
                && !policy.denials().blocks_option(permission.key())
        };
        let permissions = HostPermission::ALL
            .into_iter()
            .filter(|p| {
                !matches!(
                    p,
                    HostPermission::Camera | HostPermission::Terminal | HostPermission::Tunnel
                ) && has(*p)
            })
            .fold(0, |permissions, p| permissions | p.bit());
        let fixed_record = contribution(&config.custom.overwrites, RECORD)?;
        let restrictions = SessionRestrictions::resolve(
            policy.snapshot(),
            false,
            |key| match key {
                keys::OPTION_ONE_WAY_CLIPBOARD_REDIRECTION => config.custom.one_way_clipboard,
                keys::OPTION_ONE_WAY_FILE_TRANSFER => config.custom.one_way_file,
                _ => None,
            },
            |_| fixed_record.map(str::to_owned),
        );

        for key in [
            keys::OPTION_ALLOW_AUTO_DISCONNECT,
            keys::OPTION_AUTO_DISCONNECT_TIMEOUT,
        ] {
            for options in [
                &config.stored,
                &config.custom.overwrites,
                &config.custom.defaults,
            ] {
                contribution(options, key)?;
            }
        }
        let read =
            |options: &PublicOptions, key: &str| options.get(key).flatten().map(str::to_owned);
        let idle_minutes = desktop_idle_minutes(
            policy.snapshot(),
            |key| read(&config.stored, key),
            |key| read(&config.custom.overwrites, key),
            |key| read(&config.custom.defaults, key).unwrap_or_default(),
        );
        if idle_minutes.is_some_and(|minutes| minutes.checked_mul(60).is_none()) {
            return Err(AuthorityError::Denied);
        }
        Ok(Self {
            permissions,
            clipboard_export: !restrictions.one_way_clipboard && has(HostPermission::Clipboard),
            files_export: !restrictions.one_way_file_transfer && has(HostPermission::Files),
            recording_veto: restrictions.incoming_recording_veto,
            idle_minutes,
        })
    }

    fn matches(&self, scope: &AuthorityScope) -> bool {
        scope.host.as_ref().is_some_and(|host| {
            self.permissions == host.permissions
                && self.permissions & !HostPermission::Keyboard.bit() == 0
                && self.clipboard_export == host.host_to_viewer_clipboard
                && self.files_export == host.host_to_viewer_files
                && scope.desktop_incoming_recording_veto == Some(self.recording_veto)
        })
    }

    fn capture(&self, host: &DesktopHostCandidate) -> Result<AuthorityScope, AuthorityError> {
        let requirements = HostRequirements {
            device_key: host.device_key,
            login_id: None,
            permissions: self.permissions,
            host_to_viewer_clipboard: self.clipboard_export,
            host_to_viewer_files: self.files_export,
        };
        let profile = crate::transport_v1::host::DesktopHostProfile::from_authority(
            requirements.clone(),
            self.recording_veto,
        );
        crate::transport_v1::desktop_cm::DesktopCmCeilings::from_profile(&profile)
            .map_err(|_| AuthorityError::Denied)?;
        AuthorityScope::desktop_host(
            host.target.clone(),
            host.relay,
            host.profile,
            requirements,
            self.recording_veto,
        )
    }

    fn preserves(&self, scope: &AuthorityScope, original: DesktopHostFacts) -> bool {
        scope.host.as_ref().is_some_and(|host| {
            self.permissions & host.permissions == host.permissions
                && (!host.host_to_viewer_clipboard || self.clipboard_export)
                && (!host.host_to_viewer_files || self.files_export)
                && (!self.recording_veto || scope.desktop_incoming_recording_veto == Some(true))
                && self
                    .idle_minutes
                    .is_none_or(|new| original.idle_minutes.is_some_and(|old| old <= new))
        })
    }
}

struct FilesHostProjection {
    files_enabled: bool,
    files_export: bool,
}

impl FilesHostProjection {
    fn read(config: &Snapshot, policy: &VerifiedPolicy) -> Result<Self, AuthorityError> {
        let local = HostEffective::read(config).ok_or(AuthorityError::Denied)?;
        let files_enabled = local.permissions & HostPermission::Files.bit() != 0
            && !policy
                .denials()
                .blocks_option(keys::OPTION_ENABLE_FILE_TRANSFER);
        let restrictions = SessionRestrictions::resolve(
            policy.snapshot(),
            false,
            |key| match key {
                keys::OPTION_ONE_WAY_FILE_TRANSFER => config.custom.one_way_file,
                _ => None,
            },
            |_| None,
        );
        Ok(Self {
            files_enabled,
            files_export: !restrictions.one_way_file_transfer && files_enabled,
        })
    }

    fn allows(&self, scope: &AuthorityScope) -> bool {
        scope.purpose == Purpose::Files
            && scope.host.as_ref().is_some_and(|host| {
                self.files_enabled && (!host.host_to_viewer_files || self.files_export)
            })
    }
}

fn qualified_trust(config: &Snapshot) -> bool {
    value(config, keys::OPTION_TRANSPORT_V1_CA_PEM).is_ok_and(|pem| pem.is_some())
}

impl Sources {
    pub(super) fn stopped(&self) -> bool {
        self.stopped
    }

    pub(super) fn settings_current(
        &self,
        sub: &Subscriber,
        config: Option<&Snapshot>,
        masking: &Masking,
    ) -> bool {
        let Some(config) = config.filter(|config| qualified_trust(config)) else {
            return false;
        };
        match sub.desktop {
            Some(DesktopLease::Host(facts)) => {
                !masking.masks(&sub.scope, facts)
                    && self
                        .store
                        .as_ref()
                        .and_then(|watch| watch.baseline.as_ref())
                        .and_then(|policy| HostProjection::read(config, policy).ok())
                        .is_some_and(|projection| projection.preserves(&sub.scope, facts))
            }
            Some(DesktopLease::FilesHost) => {
                let masked = masking.files
                    && sub
                        .scope
                        .host
                        .as_ref()
                        .is_some_and(|host| host.host_to_viewer_files);
                !masked
                    && self
                        .store
                        .as_ref()
                        .and_then(|watch| watch.baseline.as_ref())
                        .and_then(|policy| FilesHostProjection::read(config, policy).ok())
                        .is_some_and(|projection| projection.allows(&sub.scope))
            }
            _ => true,
        }
    }
}

impl Issuer {
    pub(super) fn desktop_config(&self, request: Request<'_>) -> Result<&Snapshot, AuthorityError> {
        if self.desktop.stopped {
            return Err(AuthorityError::Denied);
        }
        let config = self.baseline.as_ref().ok_or(AuthorityError::Unavailable)?;
        if !qualified_trust(config) {
            return Err(AuthorityError::Unqualified(
                MissingPublisher::SystemRouteAndTrust,
            ));
        }
        let effective = Effective::read(config);
        let allows = match request {
            Request::Scoped(scope) => effective.allows(scope),
            Request::Host(host) => {
                effective.profile == Some(host.profile)
                    && effective.host.as_ref().is_some_and(|identity| {
                        identity.id == host.target && identity.key == host.device_key
                    })
            }
        };
        if !allows {
            return Err(AuthorityError::Denied);
        }
        Ok(config)
    }

    pub(super) fn start_desktop_source(
        &mut self,
        source: Source,
    ) -> Result<Receipt, AuthorityError> {
        if self.desktop.stopped {
            return Err(AuthorityError::Denied);
        }
        if match source {
            Source::InstallationAndSeat => self.desktop.seat.is_some(),
            Source::Store => self.desktop.store.is_some(),
        } {
            return Err(AuthorityError::Busy);
        }
        let id = self
            .desktop
            .next_watch
            .checked_add(1)
            .ok_or(AuthorityError::Exhausted)?;
        self.desktop.next_watch = id;
        let receipt = Receipt {
            watch: NonZeroU64::new(id).ok_or(AuthorityError::Exhausted)?,
            sequence: 0,
        };
        match source {
            Source::InstallationAndSeat => self.desktop.seat = Some(Seen::new(receipt)),
            Source::Store => self.desktop.store = Some(Seen::new(receipt)),
        }
        Ok(receipt)
    }

    pub(super) fn publish_seat(&mut self, receipt: Receipt, uid: u32) -> bool {
        let Some(seat) = self
            .desktop
            .seat
            .as_mut()
            .filter(|seat| seat.receipt == receipt)
        else {
            return false;
        };
        if uid == 0 || seat.baseline.is_some() {
            return false;
        }
        seat.baseline = Some(uid);
        seat.dirty = false;
        true
    }

    pub(super) fn begin_verification(
        &mut self,
        receipt: Receipt,
    ) -> (Option<Receipt>, Option<Wake>) {
        let Some(store) = self
            .desktop
            .store
            .as_mut()
            .filter(|store| store.receipt == receipt)
        else {
            return (None, None);
        };
        if matches!(store.baseline, Some(VerifiedPolicy::Absent)) {
            return (None, self.publish_gap(Source::Store, receipt));
        }
        let Some(sequence) = receipt.sequence.checked_add(1) else {
            return (None, self.publish_gap(Source::Store, receipt));
        };
        store.receipt.sequence = sequence;
        store.dirty = true;
        (Some(store.receipt), None)
    }

    pub(super) fn publish_verified(
        &mut self,
        receipt: Receipt,
        policy: VerifiedPolicy,
        drained: bool,
    ) -> (bool, Option<Wake>) {
        let Some(store) = self.desktop.store.as_mut().filter(|store| {
            store.receipt.watch == receipt.watch
                && store.receipt.sequence >= receipt.sequence
                && store.dirty
        }) else {
            return (false, None);
        };
        if store
            .baseline
            .as_ref()
            .is_some_and(|previous| !previous.continuous(&policy))
        {
            return (false, self.publish_gap(Source::Store, receipt));
        }
        let clean = drained && store.receipt == receipt;
        if clean || store.baseline.is_some() {
            store.baseline = Some(policy);
        }
        store.dirty = !clean;
        let mut projected = None;
        let mut files_projected = None;
        if let (Some(config), Some(policy)) = (self.baseline.as_ref(), store.baseline.as_ref()) {
            projected = HostProjection::read(config, policy).ok();
            files_projected = FilesHostProjection::read(config, policy).ok();
        }
        let wake = Self::latch_ineligible_where(&mut self.subscriptions, |sub| match sub.desktop {
            Some(DesktopLease::Host(facts)) => projected
                .as_ref()
                .is_some_and(|value| value.preserves(&sub.scope, facts)),
            Some(DesktopLease::FilesHost) => files_projected
                .as_ref()
                .is_some_and(|value| value.allows(&sub.scope)),
            _ => true,
        });
        (true, wake)
    }

    pub(super) fn publish_gap(&mut self, source: Source, receipt: Receipt) -> Option<Wake> {
        match source {
            Source::InstallationAndSeat => {
                self.desktop
                    .seat
                    .as_ref()
                    .filter(|seat| seat.receipt.watch == receipt.watch)?;
                self.desktop.seat = None;
            }
            Source::Store => {
                self.desktop
                    .store
                    .as_ref()
                    .filter(|store| store.receipt.watch == receipt.watch)?;
                self.desktop.store = None;
            }
        }
        Self::latch_ineligible_where(&mut self.subscriptions, |sub| match (source, sub.desktop) {
            (
                Source::InstallationAndSeat,
                Some(DesktopLease::Host(_) | DesktopLease::FilesHost | DesktopLease::Viewer),
            )
            | (Source::Store, Some(DesktopLease::Host(_) | DesktopLease::FilesHost)) => false,
            _ => true,
        })
    }

    pub(super) fn shutdown_desktop(&mut self) -> Option<Wake> {
        self.desktop.stopped = true;
        self.desktop.seat = None;
        self.desktop.store = None;
        Self::latch_ineligible_where(&mut self.subscriptions, |sub| sub.desktop.is_none())
    }

    pub(super) fn desktop_grant(
        &mut self,
        request: Request<'_>,
        reservation: &AuthorityReservation,
        seat: Receipt,
        store: Option<Receipt>,
        own_uid: u32,
    ) -> Result<Option<AuthorityLease>, AuthorityError> {
        let config = self.desktop_config(request)?;
        let Some(&seat) = self
            .desktop
            .seat
            .as_ref()
            .and_then(|watch| watch.clean(seat))
        else {
            return Ok(None);
        };
        let (scope, desktop) = if request.is_host() {
            let Some(policy) =
                store.and_then(|receipt| self.desktop.store.as_ref()?.clean(receipt))
            else {
                return Ok(None);
            };
            if own_uid != 0 && own_uid != seat {
                return Err(AuthorityError::Denied);
            }
            if let Request::Scoped(scope) = request {
                if scope.purpose == Purpose::Files {
                    let projected = FilesHostProjection::read(config, policy)?;
                    if !projected.allows(scope) || !Effective::read(config).allows(scope) {
                        return Err(AuthorityError::Denied);
                    }
                    return self
                        .issue_with_desktop(
                            scope.clone(),
                            reservation.0.clone(),
                            Some(DesktopLease::FilesHost),
                        )
                        .map(Some);
                }
            }
            let projected = HostProjection::read(config, policy)?;
            let scope = match request {
                Request::Scoped(scope) if projected.matches(scope) => scope.clone(),
                Request::Scoped(_) => return Err(AuthorityError::Denied),
                Request::Host(host) => projected.capture(host)?,
            };
            if !Effective::read(config).allows(&scope) {
                return Err(AuthorityError::Denied);
            }
            (
                scope,
                DesktopLease::Host(DesktopHostFacts {
                    seat,
                    idle_minutes: projected.idle_minutes,
                }),
            )
        } else {
            if own_uid != seat {
                return Err(AuthorityError::Denied);
            }
            let Request::Scoped(scope) = request else {
                return Err(AuthorityError::InvalidScope);
            };
            (scope.clone(), DesktopLease::Viewer)
        };
        self.issue_with_desktop(scope, reservation.0.clone(), Some(desktop))
            .map(Some)
    }
}

pub(super) type Wake = Box<dyn FnOnce() + Send>;

pub(super) fn finish<T>((result, wake): (T, Option<Wake>)) -> T {
    if let Some(wake) = wake {
        wake();
    }
    result
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::transport_v1::policy::{PeerProfile, PRODUCTION_RECOVERY};
    use base::managed_policy::{Disposition, Scope, Setting};
    use hbb_common::config::{self, Config};
    use std::{
        fs,
        path::PathBuf,
        process::Command,
        time::{Duration, Instant},
    };

    const CA: &str = include_str!("../../../libs/hbb_common/tests/data/websocket-cert.pem");

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(error) = fs::remove_dir_all(&self.0) {
                eprintln!("Could not remove Desktop authority test directory: {error}");
            }
        }
    }

    fn with_private_config(test: &str, run: impl FnOnce()) {
        const CHILD: &str = "TCDESK_TEST_DESKTOP_SOURCE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use std::os::unix::fs::DirBuilderExt;
        let root =
            std::env::temp_dir().join(format!("tcdesk-desktop-source-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let root = TempDir(root);
        config::ORG.write().unwrap().clear();
        *config::APP_NAME.write().unwrap() = root.0.join("profile").to_str().unwrap().to_owned();
        assert!(Config::file().starts_with(&root.0));
        run();
    }

    fn policy(revision: u64, payload: u8, enforced: Option<(&str, bool)>) -> VerifiedPolicy {
        let key_binding = Setting {
            value: enforced.map_or(false, |(_, value)| value).into(),
            scope: Scope {
                kind: "machine".into(),
                id: "test".into(),
            },
        };
        let rules = base::managed_policy::Snapshot {
            schema_version: 1,
            authority: "test".into(),
            device_guid: "machine".into(),
            enrollment_id: "test-enrollment".into(),
            revision: revision.to_string(),
            disposition: Disposition::Active,
            catalog_sha256: "test-catalog".into(),
            unsupported: Vec::new(),
            defaults: Default::default(),
            enforced: enforced
                .into_iter()
                .map(|(key, _)| (key.to_owned(), key_binding.clone()))
                .collect(),
        };
        VerifiedPolicy::active_for_test(rules, revision, payload)
    }

    fn grant(
        issuer: &Mutex<Issuer>,
        scope: &AuthorityScope,
        slot: &AuthorityReservation,
        seat: Receipt,
        store: Option<Receipt>,
    ) -> Result<Option<AuthorityLease>, AuthorityError> {
        settings::with_source_order(|| {
            issuer
                .lock()
                .unwrap()
                .desktop_grant(Request::Scoped(scope), slot, seat, store, 501)
        })
        .unwrap()
    }

    #[test]
    fn watched_desktop_status_preserves_then_restriction_and_config_fence() {
        with_private_config(
            "transport_v1::authority::desktop::tests::watched_desktop_status_preserves_then_restriction_and_config_fence",
            || {
                hbb_common::sodiumoxide::init().unwrap();
                let (_, public) = Config::get_key_pair();
                Config::set_id("target");
                Config::set_option(keys::OPTION_TRANSPORT_V1_CONTROL_URL.into(), "wss://localhost/ws/transport-v1".into());
                Config::set_option(keys::OPTION_TRANSPORT_V1_AUTHORITY_ID.into(), "test".into());
                Config::set_option(keys::OPTION_KEY.into(), STANDARD.encode(&public));
                for permission in HostPermission::ALL {
                    let value = if matches!(permission, HostPermission::Keyboard) { "Y" } else { "N" };
                    Config::set_option(permission.key().into(), value.into());
                }
                Config::set_option(keys::OPTION_ALLOW_AUTO_DISCONNECT.into(), "Y".into());
                Config::set_option(keys::OPTION_AUTO_DISCONNECT_TIMEOUT.into(), "7".into());
                let issuer = settings_issuer().unwrap();
                let limit = Arc::new(Semaphore::new(5));
                let (seat, mut store) = {
                    let mut issuer = issuer.lock().unwrap();
                    let seat = issuer.start_desktop_source(Source::InstallationAndSeat).unwrap();
                    let store = issuer.start_desktop_source(Source::Store).unwrap();
                    assert!(issuer.publish_seat(seat, 501));
                    (seat, store)
                };
                let fingerprint = || ProfileFingerprint::read(issuer.lock().unwrap().baseline.as_ref().unwrap()).unwrap();
                let relay = "127.0.0.1:21117".parse().unwrap();
                let viewer = || AuthorityScope::viewer("target".into(), Purpose::Desktop, relay, fingerprint()).unwrap();
                assert!(matches!(
                    grant(issuer, &viewer(), &isolated_reservation(&limit), seat, None),
                    Err(AuthorityError::Unqualified(MissingPublisher::SystemRouteAndTrust))
                ));

                Config::set_option(keys::OPTION_TRANSPORT_V1_CA_PEM.into(), CA.into());
                let expected_key: [u8; 32] = public.try_into().unwrap();
                let start = Instant::now();
                while issuer.lock().unwrap().baseline.as_ref().unwrap().host.key != Some(expected_key) {
                    assert!(start.elapsed() < Duration::from_secs(1), "HostConfig key publication timed out");
                    std::thread::yield_now();
                }
                let host = AuthorityScope::desktop_host(
                    "target".into(), relay, fingerprint(),
                    HostRequirements::new(expected_key, None, &[HostPermission::Keyboard], false, false).unwrap(),
                    false,
                ).unwrap();
                let publish = |receipt, policy, drained| {
                    let decision = issuer.lock().unwrap().publish_verified(receipt, policy, drained);
                    finish(decision)
                };
                let dirty = |receipt| {
                    let result = issuer.lock().unwrap().begin_verification(receipt);
                    finish(result).unwrap()
                };
                assert!(publish(store, policy(4, 4, None), true));
                let viewer = viewer();
                let original_viewer = grant(issuer, &viewer, &isolated_reservation(&limit), seat, None).unwrap().unwrap();
                let original_host = settings::with_source_order(|| issuer.lock().unwrap()
                    .desktop_grant(
                        Request::Host(&DesktopHostCandidate {
                            target: "target".into(), relay, profile: host.profile, device_key: expected_key,
                        }),
                        &isolated_reservation(&limit), seat, Some(store), 501,
                    )
                ).unwrap().unwrap().unwrap();
                assert_eq!(original_host.scope(), &host);
                let check = original_host.check();
                let generation = check.current().unwrap();
                assert_eq!(original_host.desktop_host_facts().unwrap().idle_minutes, Some(7));

                let old = store;
                store = dirty(store);
                let pending = isolated_reservation(&limit);
                assert!(grant(issuer, &host, &pending, seat, Some(old)).unwrap().is_none());
                drop(pending);
                assert_eq!(limit.available_permits(), 3);
                assert_eq!(check.with_current(|generation| generation), Some(generation));
                assert!(publish(store, policy(4, 4, None), true));
                assert_eq!(check.with_current(|generation| generation), Some(generation));
                assert!(grant(issuer, &host, &isolated_reservation(&limit), seat, Some(old)).unwrap().is_none());

                let (woke, terminal) = std::sync::mpsc::channel();
                original_host.attach_terminal(move |_| {
                    assert!(settings::with_source_order(|| local_publisher().issuer.try_lock().is_ok()).unwrap());
                    woke.send(()).unwrap();
                }).unwrap();
                store = dirty(store);
                assert!(publish(store, policy(5, 5, Some((keys::OPTION_ENABLE_KEYBOARD, false))), true));
                terminal.try_recv().unwrap();
                assert!(check.with_current(|_| panic!("Retired Desktop submitted after policy publication")).is_none());
                assert!(original_viewer.check().current().is_some());

                store = dirty(store);
                assert!(publish(store, policy(6, 6, Some((keys::OPTION_ONE_WAY_FILE_TRANSFER, true))), true));
                assert!(check.current().is_none());
                let second = grant(issuer, &host, &isolated_reservation(&limit), seat, Some(store)).unwrap().unwrap();
                store = dirty(store);
                assert!(!publish(store, policy(8, 8, None), true));
                assert!(second.check().current().is_none());
                assert!(original_viewer.check().current().is_some());

                let new_store = issuer.lock().unwrap().start_desktop_source(Source::Store).unwrap();
                assert!(publish(new_store, policy(8, 8, None), true));
                let third = grant(issuer, &host, &isolated_reservation(&limit), seat, Some(new_store)).unwrap().unwrap();
                let late = dirty(new_store);
                let wake = issuer.lock().unwrap().publish_gap(Source::Store, late);
                finish(((), wake));
                assert!(!publish(late, policy(8, 8, None), true));
                assert!(third.check().current().is_none());
                assert!(original_viewer.check().current().is_some());
                drop(second);
                drop(third);

                Config::set_option(keys::OPTION_AUTO_DISCONNECT_TIMEOUT.into(), String::new());
                let new_store = issuer.lock().unwrap().start_desktop_source(Source::Store).unwrap();
                assert!(publish(new_store, policy(8, 8, None), true));
                let idle = grant(issuer, &host, &isolated_reservation(&limit), seat, Some(new_store))
                    .unwrap().unwrap();
                assert_eq!(idle.desktop_host_facts().unwrap().idle_minutes, Some(10));
                Config::set_option(keys::OPTION_AUTO_DISCONNECT_TIMEOUT.into(), "10".into());
                assert!(idle.check().current().is_none());
                let mut default = policy(9, 9, None);
                if let VerifiedPolicy::Active { rules, .. } = &mut default {
                    rules.defaults.insert(keys::OPTION_AUTO_DISCONNECT_TIMEOUT.into(), Setting {
                        value: 1.into(), scope: Scope { kind: "machine".into(), id: "test".into() },
                    });
                }
                assert!(publish(dirty(new_store), default, true));
                assert!(idle.check().current().is_none());

                let replacement = format!("{CA}\n");
                Config::set_option(keys::OPTION_TRANSPORT_V1_CA_PEM.into(), replacement);
                assert!(original_viewer.check().with_current(|_| ()).is_none());
                Config::set_option(keys::OPTION_TRANSPORT_V1_CA_PEM.into(), CA.into());
                assert!(original_viewer.check().current().is_none());
                assert_eq!(PRODUCTION_RECOVERY.offer(true, &[Purpose::Desktop]), PeerProfile::Base);
            },
        );
    }

    #[test]
    fn console_transition_same_uid_return_and_shutdown_retire_original_desktop() {
        use crate::platform::transport_v1::macos_sources::console_transition_for_test as console_transition;
        let limit = Arc::new(Semaphore::new(2));
        let mut issuer = Issuer {
            baseline: None,
            subscriptions: Vec::new(),
            next: 1,
            desktop: Sources::default(),
        };
        let scope = AuthorityScope::viewer(
            "test".into(),
            Purpose::Desktop,
            "127.0.0.1:21117".parse().unwrap(),
            ProfileFingerprint([7; 32]),
        )
        .unwrap();
        let first = issuer
            .start_desktop_source(Source::InstallationAndSeat)
            .unwrap();
        assert!(issuer.publish_seat(first, 501));
        let original = issuer
            .issue_with_desktop(
                scope.clone(),
                isolated_reservation(&limit).0,
                Some(DesktopLease::Viewer),
            )
            .unwrap();
        let generation = original.check().current();
        assert!(!console_transition(true, false));
        assert_eq!(original.check().current(), generation);
        for (has_keys, console_key) in [(true, true), (false, false)] {
            assert!(console_transition(has_keys, console_key));
        }
        finish(((), issuer.publish_gap(Source::InstallationAndSeat, first)));
        let next = issuer
            .start_desktop_source(Source::InstallationAndSeat)
            .unwrap();
        assert!(issuer.publish_seat(next, 501));
        assert!(!issuer.publish_seat(first, 501));
        assert!(original.check().current().is_none());
        let borrowed = issuer
            .issue_with_desktop(
                scope,
                isolated_reservation(&limit).0,
                Some(DesktopLease::BorrowedMain),
            )
            .unwrap();
        finish(((), issuer.shutdown_desktop()));
        assert!(borrowed.check().current().is_none());
        assert!(matches!(
            issuer.start_desktop_source(Source::InstallationAndSeat),
            Err(AuthorityError::Denied)
        ));
    }

    #[test]
    fn watched_files_policy_status_restriction_builtin_and_gap() {
        with_private_config(
            "transport_v1::authority::desktop::tests::watched_files_policy_status_restriction_builtin_and_gap",
            || {
                hbb_common::sodiumoxide::init().unwrap();
                let (_, public) = Config::get_key_pair();
                Config::set_id("target");
                Config::set_option(
                    keys::OPTION_TRANSPORT_V1_CONTROL_URL.into(),
                    "wss://localhost/ws/transport-v1".into(),
                );
                Config::set_option(keys::OPTION_TRANSPORT_V1_AUTHORITY_ID.into(), "test".into());
                Config::set_option(keys::OPTION_KEY.into(), STANDARD.encode(&public));
                Config::set_option(keys::OPTION_TRANSPORT_V1_CA_PEM.into(), CA.into());
                Config::set_option(keys::OPTION_ENABLE_FILE_TRANSFER.into(), "Y".into());
                // Files must not depend on Desktop's incoming recording restriction.
                Config::set_option(keys::OPTION_ALLOW_AUTO_RECORD_INCOMING.into(), "Y".into());

                let issuer = settings_issuer().unwrap();
                let expected_key: [u8; 32] = public.try_into().unwrap();
                let start = Instant::now();
                while issuer.lock().unwrap().baseline.as_ref().unwrap().host.key
                    != Some(expected_key)
                {
                    assert!(
                        start.elapsed() < Duration::from_secs(1),
                        "HostConfig key publication timed out"
                    );
                    std::thread::yield_now();
                }

                let limit = Arc::new(Semaphore::new(6));
                let (seat, mut store) = {
                    let mut issuer = issuer.lock().unwrap();
                    let seat = issuer
                        .start_desktop_source(Source::InstallationAndSeat)
                        .unwrap();
                    let store = issuer.start_desktop_source(Source::Store).unwrap();
                    assert!(issuer.publish_seat(seat, 501));
                    (seat, store)
                };
                let fingerprint =
                    ProfileFingerprint::read(issuer.lock().unwrap().baseline.as_ref().unwrap())
                        .unwrap();
                let relay = "127.0.0.1:21117".parse().unwrap();
                let viewer_scope =
                    AuthorityScope::viewer("target".into(), Purpose::Files, relay, fingerprint)
                        .unwrap();
                let host_scope = AuthorityScope::host(
                    "target".into(),
                    Purpose::Files,
                    relay,
                    fingerprint,
                    HostRequirements::new(expected_key, None, &[HostPermission::Files], false, true)
                        .unwrap(),
                )
                .unwrap();

                let publish = |receipt, policy, drained| {
                    let decision = issuer
                        .lock()
                        .unwrap()
                        .publish_verified(receipt, policy, drained);
                    finish(decision)
                };
                let dirty = |receipt| {
                    let result = issuer.lock().unwrap().begin_verification(receipt);
                    finish(result).unwrap()
                };

                assert!(publish(store, policy(1, 1, None), true));
                let viewer = grant(
                    issuer,
                    &viewer_scope,
                    &isolated_reservation(&limit),
                    seat,
                    None,
                )
                .unwrap()
                .unwrap();
                let host = grant(
                    issuer,
                    &host_scope,
                    &isolated_reservation(&limit),
                    seat,
                    Some(store),
                )
                .unwrap()
                .unwrap();
                let host_check = host.check();
                let generation = host_check.current().unwrap();

                // Status-only sync and unrelated revision preserve the Files host lease.
                store = dirty(store);
                assert!(publish(store, policy(1, 1, None), true));
                assert_eq!(host_check.current(), Some(generation));
                store = dirty(store);
                assert!(publish(
                    store,
                    policy(2, 2, Some((keys::OPTION_ENABLE_KEYBOARD, false))),
                    true
                ));
                assert_eq!(host_check.current(), Some(generation));

                // Signed one-way-file-transfer retires when builtin override is absent.
                let (woke, terminal) = std::sync::mpsc::channel();
                host.attach_terminal(move |_| {
                    assert!(settings::with_source_order(|| {
                        local_publisher().issuer.try_lock().is_ok()
                    })
                    .unwrap());
                    woke.send(()).unwrap();
                })
                .unwrap();
                store = dirty(store);
                assert!(publish(
                    store,
                    policy(3, 3, Some((keys::OPTION_ONE_WAY_FILE_TRANSFER, true))),
                    true
                ));
                terminal.try_recv().unwrap();
                assert!(host_check.current().is_none());
                assert!(viewer.check().current().is_some());
                assert!(matches!(
                    grant(
                        issuer,
                        &host_scope,
                        &isolated_reservation(&limit),
                        seat,
                        Some(store),
                    ),
                    Err(AuthorityError::Denied)
                ));

                // Explicit builtin false overrides signed one-way-file-transfer.
                let mutation = settings::Mutation::custom();
                config::BUILTIN_SETTINGS
                    .write()
                    .unwrap()
                    .insert(keys::OPTION_ONE_WAY_FILE_TRANSFER.to_owned(), "N".to_owned());
                drop(mutation.finish_custom());
                let host_builtin = grant(
                    issuer,
                    &host_scope,
                    &isolated_reservation(&limit),
                    seat,
                    Some(store),
                )
                .unwrap()
                .unwrap();
                assert!(host_builtin.check().current().is_some());

                // File permission denial still retires even with builtin direction override.
                store = dirty(store);
                assert!(publish(
                    store,
                    policy(4, 4, Some((keys::OPTION_ENABLE_FILE_TRANSFER, false))),
                    true
                ));
                assert!(host_builtin.check().current().is_none());
                assert!(viewer.check().current().is_some());

                // Skipped revision and store gap retire Files host lease, leaving viewer active.
                store = dirty(store);
                assert!(publish(store, policy(5, 5, None), true));
                let host_skip = grant(
                    issuer,
                    &host_scope,
                    &isolated_reservation(&limit),
                    seat,
                    Some(store),
                )
                .unwrap()
                .unwrap();
                store = dirty(store);
                assert!(!publish(store, policy(7, 7, None), true));
                assert!(host_skip.check().current().is_none());
                assert!(viewer.check().current().is_some());

                let new_store = issuer.lock().unwrap().start_desktop_source(Source::Store).unwrap();
                assert!(publish(new_store, policy(7, 7, None), true));
                let host_gap = grant(
                    issuer,
                    &host_scope,
                    &isolated_reservation(&limit),
                    seat,
                    Some(new_store),
                )
                .unwrap()
                .unwrap();
                let wake = issuer.lock().unwrap().publish_gap(Source::Store, new_store);
                finish(((), wake));
                assert!(host_gap.check().current().is_none());
                assert!(viewer.check().current().is_some());
                assert_eq!(
                    PRODUCTION_RECOVERY.offer(true, &[Purpose::Files]),
                    PeerProfile::Base
                );
            },
        );
    }
}
