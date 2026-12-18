#![allow(dead_code)]

use super::{
    config::Profile,
    policy::{Purpose, RoutePolicy},
    valid_identity,
};
use base::config::{keys, transport::WireSet};
use hbb_common::{
    base64::{engine::general_purpose::STANDARD, Engine as _},
    config::{
        authority::{self as settings, Change, Snapshot},
        option2bool,
    },
    thiserror,
    tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore},
    transport_v1::control::Trust,
};
use sha2::{Digest, Sha256};
use std::{
    net::SocketAddr,
    num::NonZeroU64,
    sync::{Arc, Mutex, OnceLock, Weak},
};

#[cfg(target_os = "macos")]
mod desktop;
#[cfg(target_os = "macos")]
mod macos_sources;

const SUBSCRIPTION_LIMIT: usize = 32;
const BASELINE_ATTEMPTS: usize = 3;

fn field(hash: &mut Sha256, tag: u8, bytes: &[u8]) {
    hash.update([tag]);
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProfileFingerprint(pub(crate) [u8; 32]);

impl ProfileFingerprint {
    pub(crate) fn of(profile: &Profile) -> Self {
        let ca = match &profile.trust {
            Trust::Platform => None,
            Trust::ProvisionedPem(pem) => Some(pem.as_slice()),
        };
        Self::from_parts(
            profile.control_url.as_str(),
            &profile.authority_id,
            &profile.issuer_key.0,
            ca,
        )
    }

    fn read(snapshot: &Snapshot) -> Option<Self> {
        let control_url = value(snapshot, keys::OPTION_TRANSPORT_V1_CONTROL_URL).ok()??;
        let authority = value(snapshot, keys::OPTION_TRANSPORT_V1_AUTHORITY_ID).ok()??;
        let key = value(snapshot, keys::OPTION_KEY).ok()??;
        let ca = value(snapshot, keys::OPTION_TRANSPORT_V1_CA_PEM).ok()?;
        if !valid_identity(authority)
            || control_url.len() + authority.len() + key.len() + ca.map_or(0, str::len)
                > settings::MAX_PUBLIC_VALUE_BYTES
        {
            return None;
        }
        let url = settings::public_control_url(control_url)?;
        let key: [u8; 32] = STANDARD.decode(key).ok()?.try_into().ok()?;
        Some(Self::from_parts(
            url.as_str(),
            authority,
            &key,
            ca.map(str::as_bytes),
        ))
    }

    fn from_parts(url: &str, authority_id: &str, issuer_key: &[u8; 32], ca: Option<&[u8]>) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"RustDesk Transport V1 recovery profile\0");
        field(&mut hash, 1, url.as_bytes());
        field(&mut hash, 2, authority_id.as_bytes());
        field(&mut hash, 3, issuer_key);
        match ca {
            None => field(&mut hash, 4, &[]),
            Some(pem) => field(&mut hash, 5, pem),
        }
        Self(hash.finalize().into())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum HostPermission {
    Keyboard,
    Clipboard,
    Files,
    Audio,
    Camera,
    Terminal,
    Tunnel,
    Printer,
    Restart,
    Record,
    BlockInput,
    Privacy,
}

impl HostPermission {
    pub(super) const ALL: [Self; 12] = [
        Self::Keyboard,
        Self::Clipboard,
        Self::Files,
        Self::Audio,
        Self::Camera,
        Self::Terminal,
        Self::Tunnel,
        Self::Printer,
        Self::Restart,
        Self::Record,
        Self::BlockInput,
        Self::Privacy,
    ];

    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Keyboard => keys::OPTION_ENABLE_KEYBOARD,
            Self::Clipboard => keys::OPTION_ENABLE_CLIPBOARD,
            Self::Files => keys::OPTION_ENABLE_FILE_TRANSFER,
            Self::Audio => keys::OPTION_ENABLE_AUDIO,
            Self::Camera => keys::OPTION_ENABLE_CAMERA,
            Self::Terminal => keys::OPTION_ENABLE_TERMINAL,
            Self::Tunnel => keys::OPTION_ENABLE_TUNNEL,
            Self::Printer => keys::OPTION_ENABLE_REMOTE_PRINTER,
            Self::Restart => keys::OPTION_ENABLE_REMOTE_RESTART,
            Self::Record => keys::OPTION_ENABLE_RECORD_SESSION,
            Self::BlockInput => keys::OPTION_ENABLE_BLOCK_INPUT,
            Self::Privacy => keys::OPTION_ENABLE_PRIVACY_MODE,
        }
    }

    fn bit(self) -> u16 {
        1 << self as u16
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HostRequirements {
    device_key: [u8; 32],
    login_id: Option<String>,
    permissions: u16,
    host_to_viewer_clipboard: bool,
    host_to_viewer_files: bool,
}

impl HostRequirements {
    pub(crate) fn new(
        device_key: [u8; 32],
        login_id: Option<String>,
        permissions: &[HostPermission],
        host_to_viewer_clipboard: bool,
        host_to_viewer_files: bool,
    ) -> Result<Self, AuthorityError> {
        if login_id
            .as_deref()
            .is_some_and(|id| id.len() > 256 || !valid_identity(id.trim()))
        {
            return Err(AuthorityError::InvalidScope);
        }
        Ok(Self {
            device_key,
            login_id: login_id.map(|id| id.trim().to_owned()),
            permissions: permissions.iter().fold(0, |mask, req| mask | req.bit()),
            host_to_viewer_clipboard,
            host_to_viewer_files,
        })
    }

    pub(crate) fn permits(&self, permission: HostPermission) -> bool {
        self.permissions & permission.bit() != 0
    }

    pub(crate) fn host_to_viewer_clipboard(&self) -> bool {
        self.host_to_viewer_clipboard
    }

    pub(crate) fn host_to_viewer_files(&self) -> bool {
        self.host_to_viewer_files
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AuthorityScope {
    target: String,
    purpose: Purpose,
    relay: SocketAddr,
    profile: ProfileFingerprint,
    host: Option<HostRequirements>,
    desktop_incoming_recording_veto: Option<bool>,
}

impl AuthorityScope {
    pub(crate) fn purpose(&self) -> Purpose {
        self.purpose
    }

    #[cfg(target_os = "macos")]
    pub(super) fn desktop_host_profile(&self) -> Option<super::host::DesktopHostProfile> {
        Some(super::host::DesktopHostProfile::from_authority(
            self.host.as_ref()?.clone(),
            self.desktop_incoming_recording_veto?,
        ))
    }

    pub(crate) fn viewer(
        target: String,
        purpose: Purpose,
        relay: SocketAddr,
        profile: ProfileFingerprint,
    ) -> Result<Self, AuthorityError> {
        Self::new(target, purpose, relay, profile, None)
    }

    pub(crate) fn host(
        target: String,
        purpose: Purpose,
        relay: SocketAddr,
        profile: ProfileFingerprint,
        requirements: HostRequirements,
    ) -> Result<Self, AuthorityError> {
        if purpose != Purpose::Files {
            return Err(AuthorityError::InvalidScope);
        }
        Self::new(target, purpose, relay, profile, Some(requirements))
    }

    pub(crate) fn desktop_host(
        target: String,
        relay: SocketAddr,
        profile: ProfileFingerprint,
        requirements: HostRequirements,
        incoming_recording_veto: bool,
    ) -> Result<Self, AuthorityError> {
        let mut scope = Self::new(target, Purpose::Desktop, relay, profile, Some(requirements))?;
        scope.desktop_incoming_recording_veto = Some(incoming_recording_veto);
        Ok(scope)
    }

    fn new(
        target: String,
        purpose: Purpose,
        relay: SocketAddr,
        profile: ProfileFingerprint,
        host: Option<HostRequirements>,
    ) -> Result<Self, AuthorityError> {
        if !valid_identity(&target)
            || relay.port() == 0
            || relay.ip().is_unspecified()
            || relay.ip().is_multicast()
        {
            return Err(AuthorityError::InvalidScope);
        }
        Ok(Self {
            target,
            purpose,
            relay,
            profile,
            host,
            desktop_incoming_recording_veto: None,
        })
    }

    pub(crate) fn fingerprint(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(b"RustDesk Transport V1 recovery scope\0");
        field(&mut hash, 1, &[u8::from(self.host.is_some())]);
        field(&mut hash, 2, self.target.as_bytes());
        field(
            &mut hash,
            3,
            &[match self.purpose {
                Purpose::Desktop => 1,
                Purpose::Files => 2,
            }],
        );
        match self.relay {
            SocketAddr::V4(addr) => field(&mut hash, 4, &addr.ip().octets()),
            SocketAddr::V6(addr) => {
                field(&mut hash, 5, &addr.ip().octets());
                field(&mut hash, 6, &addr.scope_id().to_be_bytes());
                field(&mut hash, 7, &addr.flowinfo().to_be_bytes());
            }
        }
        field(&mut hash, 8, &self.relay.port().to_be_bytes());
        field(&mut hash, 9, &self.profile.0);
        if let Some(host) = &self.host {
            field(&mut hash, 10, &host.device_key);
            if let Some(id) = &host.login_id {
                field(&mut hash, 11, id.as_bytes());
            }
            field(&mut hash, 12, &host.permissions.to_be_bytes());
            field(
                &mut hash,
                13,
                &[
                    u8::from(host.host_to_viewer_clipboard),
                    u8::from(host.host_to_viewer_files),
                ],
            );
        }
        if let Some(veto) = self.desktop_incoming_recording_veto {
            field(&mut hash, 14, &[u8::from(veto)]);
        }
        hash.finalize().into()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MissingPublisher {
    SystemRouteAndTrust,
    ManagedPolicy,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AuthorityError {
    #[error("Invalid QUIC authority scope")]
    InvalidScope,
    #[error("QUIC authority settings are unavailable")]
    Unavailable,
    #[error("QUIC authority source is unqualified ({0:?})")]
    Unqualified(MissingPublisher),
    #[error("QUIC authority denied this scope")]
    Denied,
    #[error("QUIC authority subscriber limit reached")]
    Busy,
    #[error("QUIC authority generation exhausted")]
    Exhausted,
}

struct Effective<'a> {
    profile: Option<ProfileFingerprint>,
    proxy_required: bool,
    websocket_required: bool,
    viewer_allowed: bool,
    host: Option<HostEffective<'a>>,
}

struct HostEffective<'a> {
    id: &'a str,
    key: [u8; 32],
    ip_restricted: bool,
    id_whitelist: &'a str,
    permissions: u16,
    one_way_clipboard: bool,
    one_way_file: bool,
}

fn value<'a>(snapshot: &'a Snapshot, key: &str) -> Result<Option<&'a str>, ()> {
    let chosen = [
        &snapshot.custom.overwrites,
        &snapshot.stored,
        &snapshot.custom.defaults,
    ]
    .into_iter()
    .find_map(|options| options.get(key));
    match chosen {
        Some(None) => Err(()),
        Some(Some(value)) => Ok(Some(value)),
        None => Ok(None),
    }
}

impl<'a> Effective<'a> {
    fn read(snapshot: &'a Snapshot) -> Self {
        Self {
            profile: ProfileFingerprint::read(snapshot),
            proxy_required: snapshot.stored.proxy_required
                || snapshot.custom.defaults.proxy_required
                || snapshot.custom.overwrites.proxy_required,
            websocket_required: value(snapshot, keys::OPTION_ALLOW_WEBSOCKET)
                .map_or(true, |value| {
                    option2bool(keys::OPTION_ALLOW_WEBSOCKET, value.unwrap_or_default())
                }),
            viewer_allowed: !snapshot.custom.incoming_only,
            host: HostEffective::read(snapshot),
        }
    }

    fn allows(&self, scope: &AuthorityScope) -> bool {
        if self.profile != Some(scope.profile) {
            return false;
        }
        let host = match &scope.host {
            None if self.viewer_allowed => None,
            Some(requirements) => match &self.host {
                Some(host) if host.allows(scope, requirements) => Some(host),
                _ => return false,
            },
            None => return false,
        };
        RoutePolicy {
            deployment_wires: WireSet::Both,
            local_wires: WireSet::Udp,
            relay_only: true,
            proxy_required: self.proxy_required,
            websocket_only: self.websocket_required,
            masking_required: false,
            data_origin_required: host.is_some_and(|host| host.ip_restricted),
            unimplemented_mandatory_rule: false,
            ipv4: true,
            ipv6: true,
        }
        .quic_eligible(scope.purpose, None, Some(scope.relay))
    }
}

impl<'a> HostEffective<'a> {
    fn read(snapshot: &'a Snapshot) -> Option<Self> {
        let option = |key| value(snapshot, key).ok().map(Option::unwrap_or_default);
        if snapshot.custom.outgoing_only
            || option2bool("stop-service", option("stop-service")?)
            || option(keys::OPTION_ALLOW_ONLY_CONN_WINDOW_OPEN)? == "Y"
        {
            return None;
        }
        let key = snapshot.host.key?;
        if snapshot.cached_key != Some(key) {
            return None;
        }
        let access = if cfg!(all(
            feature = "flutter",
            not(any(target_os = "android", target_os = "ios"))
        )) {
            option(keys::OPTION_ACCESS_MODE)?
        } else {
            ""
        };
        let mut permissions = 0;
        for permission in HostPermission::ALL {
            let name = permission.key();
            let enabled = match access {
                "full" => true,
                "view" => false,
                _ => option(name).is_some_and(|value| option2bool(name, value)),
            };
            if enabled {
                permissions |= permission.bit();
            }
        }
        Some(Self {
            id: snapshot.host.id.as_deref()?,
            key,
            ip_restricted: option(keys::OPTION_WHITELIST)?
                .split(',')
                .any(|entry| !entry.trim().is_empty()),
            id_whitelist: option(keys::OPTION_ID_WHITELIST)?,
            permissions,
            one_way_clipboard: snapshot.custom.one_way_clipboard == Some(true),
            one_way_file: snapshot.custom.one_way_file == Some(true),
        })
    }

    fn allows(&self, scope: &AuthorityScope, required: &HostRequirements) -> bool {
        let mut permissions = required.permissions;
        if scope.purpose == Purpose::Files || required.host_to_viewer_files {
            permissions |= HostPermission::Files.bit();
        }
        if required.host_to_viewer_clipboard {
            permissions |= HostPermission::Clipboard.bit();
        }
        self.id == scope.target
            && self.key == required.device_key
            && self.permissions & permissions == permissions
            && !(self.one_way_clipboard && required.host_to_viewer_clipboard)
            && !(self.one_way_file && required.host_to_viewer_files)
            && permits_login(self.id_whitelist, required.login_id.as_deref())
    }
}

fn permits_login(whitelist: &str, login: Option<&str>) -> bool {
    let entries = whitelist
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut entries = entries.peekable();
    if entries.peek().is_none() {
        return true;
    }
    let Some(login) = login else {
        return false;
    };
    let bare = login.split('@').next().unwrap_or(login);
    entries.any(|entry| wildcard_match(entry, login) || wildcard_match(entry, bare))
}

// The login whitelist matches the original ID and its bare cross-server form.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.trim().to_lowercase().chars().collect();
    let t: Vec<char> = text.trim().to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi + 1, ti));
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|ch| *ch == '*')
}

struct Latch {
    generation: NonZeroU64,
    denied: NonZeroU64,
    current: Mutex<LatchState>,
    revoked: Notify,
}

type TerminalAction = Box<dyn FnOnce(NonZeroU64) + Send>;

struct LatchState {
    current: bool,
    terminal: Option<TerminalAction>,
}

impl Latch {
    fn retire(&self) -> Option<Option<TerminalAction>> {
        let mut state = self.current.lock().unwrap();
        std::mem::replace(&mut state.current, false).then(|| state.terminal.take())
    }

    fn finish_retirement(&self, action: Option<TerminalAction>) {
        if let Some(action) = action {
            action(self.denied);
        }
        self.revoked.notify_waiters();
    }

    fn attach(&self, action: TerminalAction) -> Result<(), AuthorityError> {
        {
            let mut state = self.current.lock().unwrap();
            if state.current {
                if state.terminal.is_some() {
                    return Err(AuthorityError::Busy);
                }
                state.terminal = Some(action);
                return Ok(());
            }
        }
        action(self.denied);
        Err(AuthorityError::Denied)
    }
}

#[derive(Clone)]
pub(crate) struct AuthorityCheck(Arc<Latch>);

impl AuthorityCheck {
    fn retire(&self) {
        if let Some(action) = self.0.retire() {
            self.0.finish_retirement(action);
        }
    }

    pub(crate) fn current(&self) -> Option<NonZeroU64> {
        self.with_current(|current| current)
    }

    pub(super) fn same_lease(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// The synchronous handoff must not acquire authority source locks or await completion.
    pub(crate) fn with_current<T>(&self, submit: impl FnOnce(NonZeroU64) -> T) -> Option<T> {
        let current = self.0.current.lock().unwrap();
        current.current.then(|| submit(self.0.generation))
    }

    pub(crate) async fn revoked(&self) -> NonZeroU64 {
        let notified = self.0.revoked.notified();
        if self.current().is_some() {
            notified.await;
        }
        self.0.denied
    }
}

pub(crate) struct AuthorityLease {
    scope: Arc<AuthorityScope>,
    check: AuthorityCheck,
    _slot: Arc<OwnedSemaphorePermit>,
    desktop: Option<DesktopLease>,
}

#[derive(Clone, Copy)]
enum DesktopLease {
    Viewer,
    Host(DesktopHostFacts),
    FilesHost,
    BorrowedMain,
}

#[derive(Clone, Copy)]
pub(crate) struct DesktopHostFacts {
    pub(crate) seat: u32,
    pub(crate) idle_minutes: Option<u64>,
}

pub(crate) struct AuthorityTerminalGuard(AuthorityCheck);

impl AuthorityTerminalGuard {
    pub(crate) fn terminal_guard(&self) -> Self {
        Self(self.0.clone())
    }

    pub(crate) fn attach_terminal(
        &self,
        action: impl FnOnce(NonZeroU64) + Send + 'static,
    ) -> Result<(), AuthorityError> {
        self.0 .0.attach(Box::new(action))
    }
}

impl Drop for AuthorityTerminalGuard {
    fn drop(&mut self) {
        self.0.retire();
    }
}

impl AuthorityLease {
    fn new(
        scope: AuthorityScope,
        generation: NonZeroU64,
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Result<Self, AuthorityError> {
        let denied = generation.checked_add(1).ok_or(AuthorityError::Exhausted)?;
        Ok(Self {
            scope: Arc::new(scope),
            check: AuthorityCheck(Arc::new(Latch {
                generation,
                denied,
                current: Mutex::new(LatchState {
                    current: true,
                    terminal: None,
                }),
                revoked: Notify::new(),
            })),
            _slot: slot,
            desktop: None,
        })
    }

    pub(crate) fn terminal_guard(&self) -> AuthorityTerminalGuard {
        AuthorityTerminalGuard(self.check())
    }

    pub(crate) fn attach_terminal(
        &self,
        action: impl FnOnce(NonZeroU64) + Send + 'static,
    ) -> Result<(), AuthorityError> {
        self.check.0.attach(Box::new(action))
    }

    pub(crate) fn scope(&self) -> &AuthorityScope {
        &self.scope
    }

    pub(crate) fn check(&self) -> AuthorityCheck {
        self.check.clone()
    }

    pub(crate) fn desktop_host_facts(&self) -> Option<DesktopHostFacts> {
        match self.desktop {
            Some(DesktopLease::Host(facts)) => Some(facts),
            _ => None,
        }
    }

    pub(crate) fn retire(&self) {
        self.check.retire();
    }
}

impl Drop for AuthorityLease {
    fn drop(&mut self) {
        self.retire();
    }
}

struct Subscriber {
    scope: Arc<AuthorityScope>,
    latch: Weak<Latch>,
    desktop: Option<DesktopLease>,
}

struct Issuer {
    baseline: Option<Snapshot>,
    subscriptions: Vec<Subscriber>,
    next: u64,
    #[cfg(target_os = "macos")]
    desktop: desktop::Sources,
}

impl Issuer {
    fn publish(&mut self, change: Change) -> Option<Box<dyn FnOnce() + Send>> {
        let snapshot = self.baseline.as_mut()?;
        #[cfg(target_os = "macos")]
        let masking = desktop::Masking::changed(snapshot, &change);
        match change {
            Change::Stored(stored) => snapshot.stored = stored,
            Change::Custom(custom) => snapshot.custom = custom,
            Change::Host(host) => snapshot.host = host,
            Change::CachedKey(cached_key) => snapshot.cached_key = cached_key,
            Change::Gap => self.baseline = None,
        }
        let effective = self.baseline.as_ref().map(Effective::read);
        Self::latch_ineligible_where(&mut self.subscriptions, |sub| {
            if matches!(sub.desktop, Some(DesktopLease::BorrowedMain)) {
                return true;
            }
            if !effective.as_ref().is_some_and(|policy| policy.allows(&sub.scope)) {
                return false;
            }
            #[cfg(target_os = "macos")]
            if sub.desktop.is_some() {
                return self.desktop.settings_current(sub, self.baseline.as_ref(), &masking);
            }
            true
        })
    }

    fn latch_ineligible(
        subscriptions: &mut Vec<Subscriber>,
        effective: Option<&Effective<'_>>,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        Self::latch_ineligible_where(subscriptions, |sub| {
            effective.is_some_and(|effective| effective.allows(&sub.scope))
        })
    }

    fn latch_ineligible_where(
        subscriptions: &mut Vec<Subscriber>,
        current: impl Fn(&Subscriber) -> bool,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        let mut wake = Vec::new();
        subscriptions.retain(|sub| {
            let Some(latch) = sub.latch.upgrade() else {
                return false;
            };
            if current(sub) {
                return latch.current.lock().unwrap().current;
            }
            if let Some(action) = latch.retire() {
                wake.push((latch, action));
            }
            false
        });
        if wake.is_empty() {
            None
        } else {
            Some(Box::new(move || {
                for (latch, action) in wake {
                    latch.finish_retirement(action);
                }
            }))
        }
    }

    fn grant(
        &mut self,
        scope: AuthorityScope,
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Result<AuthorityLease, AuthorityError> {
        let effective = self
            .baseline
            .as_ref()
            .map(Effective::read)
            .ok_or(AuthorityError::Unavailable)?;
        if !effective.allows(&scope) {
            return Err(AuthorityError::Denied);
        }
        self.issue(scope, slot)
    }

    fn issue(
        &mut self,
        scope: AuthorityScope,
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Result<AuthorityLease, AuthorityError> {
        self.issue_with_desktop(scope, slot, None)
    }

    fn issue_with_desktop(
        &mut self,
        scope: AuthorityScope,
        slot: Arc<OwnedSemaphorePermit>,
        desktop: Option<DesktopLease>,
    ) -> Result<AuthorityLease, AuthorityError> {
        let generation = NonZeroU64::new(self.next).ok_or(AuthorityError::Exhausted)?;
        let mut lease = AuthorityLease::new(scope, generation, slot)?;
        lease.desktop = desktop;
        self.next = generation.get().checked_add(2).unwrap_or(0);
        self.track(&lease);
        Ok(lease)
    }

    fn track(&mut self, lease: &AuthorityLease) {
        self.subscriptions.retain(|sub| {
            sub.latch
                .upgrade()
                .is_some_and(|latch| latch.current.lock().unwrap().current)
        });
        self.subscriptions.push(Subscriber {
            scope: lease.scope.clone(),
            latch: Arc::downgrade(&lease.check.0),
            desktop: lease.desktop,
        });
    }
}

struct LocalPublisher {
    issuer: Mutex<Issuer>,
    slots: Arc<Semaphore>,
}

static LOCAL: OnceLock<LocalPublisher> = OnceLock::new();
static REGISTERED: OnceLock<bool> = OnceLock::new();

fn local_publisher() -> &'static LocalPublisher {
    LOCAL.get_or_init(|| LocalPublisher {
        issuer: Mutex::new(Issuer {
            baseline: None,
            subscriptions: Vec::new(),
            next: 1,
            #[cfg(target_os = "macos")]
            desktop: desktop::Sources::default(),
        }),
        slots: Arc::new(Semaphore::new(SUBSCRIPTION_LIMIT)),
    })
}

fn settings_issuer() -> Result<&'static Mutex<Issuer>, AuthorityError> {
    let issuer = &local_publisher().issuer;
    if !*REGISTERED.get_or_init(|| settings::register(on_source)) {
        return Err(AuthorityError::Unavailable);
    }
    let needs_baseline = issuer.lock().unwrap().baseline.is_none();
    if needs_baseline {
        (0..BASELINE_ATTEMPTS)
            .find_map(|_| {
                settings::capture().and_then(|baseline| {
                    baseline.install(|snapshot| issuer.lock().unwrap().baseline = Some(snapshot))
                })
            })
            .ok_or(AuthorityError::Unavailable)?;
    }
    Ok(issuer)
}

fn on_source(change: Change) -> Option<Box<dyn FnOnce() + Send>> {
    LOCAL.get()?.issuer.lock().unwrap().publish(change)
}

pub(crate) struct AuthorityReservation(Arc<OwnedSemaphorePermit>);

impl AuthorityReservation {
    pub(crate) fn pipe_permit(&self) -> Arc<OwnedSemaphorePermit> {
        self.0.clone()
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(crate) fn from_main_grant(
        self,
        grant: crate::ipc::transport_authority::VerifiedMainGrant,
    ) -> Result<AuthorityLease, AuthorityError> {
        let (scope, generation) = grant.into_parts();
        #[cfg(target_os = "macos")]
        if matches!(scope.purpose, Purpose::Desktop | Purpose::Files) {
            let mut issuer = local_publisher().issuer.lock().unwrap();
            if issuer.desktop.stopped() {
                return Err(AuthorityError::Denied);
            }
            let mut lease = AuthorityLease::new(scope, generation, self.0)?;
            lease.desktop = Some(DesktopLease::BorrowedMain);
            issuer.track(&lease);
            return Ok(lease);
        }
        AuthorityLease::new(scope, generation, self.0)
    }

    /// Keep the reserved slot through the initial request and the lifetime of its lease.
    pub(crate) fn local() -> Result<Self, AuthorityError> {
        Self::reserve(&local_publisher().slots)
    }

    fn reserve(slots: &Arc<Semaphore>) -> Result<Self, AuthorityError> {
        slots
            .clone()
            .try_acquire_owned()
            .map(|permit| Self(Arc::new(permit)))
            .map_err(|_| AuthorityError::Busy)
    }

    pub(crate) fn subscribe(self, scope: AuthorityScope) -> Result<AuthorityLease, AuthorityError> {
        if let Some(missing) = missing_publisher(&scope) {
            return Err(AuthorityError::Unqualified(missing));
        }
        let issuer = settings_issuer()?;
        settings::with_source_order(|| issuer.lock().unwrap().grant(scope, self.0))
            .ok_or(AuthorityError::Unavailable)?
    }
}

pub(crate) async fn subscribe_desktop(
    reservation: AuthorityReservation,
    scope: AuthorityScope,
    deadline: hbb_common::tokio::time::Instant,
) -> Result<AuthorityLease, AuthorityError> {
    if scope.purpose != Purpose::Desktop {
        return Err(AuthorityError::InvalidScope);
    }
    #[cfg(target_os = "macos")]
    {
        macos_sources::subscribe(reservation, desktop::Request::Scoped(&scope), deadline).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = deadline;
        reservation.subscribe(scope)
    }
}

pub(crate) async fn subscribe_files(
    reservation: AuthorityReservation,
    scope: AuthorityScope,
    deadline: hbb_common::tokio::time::Instant,
) -> Result<AuthorityLease, AuthorityError> {
    if scope.purpose != Purpose::Files {
        return Err(AuthorityError::InvalidScope);
    }
    #[cfg(target_os = "macos")]
    {
        macos_sources::subscribe(reservation, desktop::Request::Scoped(&scope), deadline).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = deadline;
        reservation.subscribe(scope)
    }
}

#[cfg(target_os = "macos")]
pub(super) struct DesktopHostCandidate {
    pub(super) target: String,
    pub(super) relay: SocketAddr,
    pub(super) profile: ProfileFingerprint,
    pub(super) device_key: [u8; 32],
}

#[cfg(target_os = "macos")]
pub(super) async fn subscribe_desktop_host(
    reservation: AuthorityReservation,
    candidate: DesktopHostCandidate,
    deadline: hbb_common::tokio::time::Instant,
) -> Result<AuthorityLease, AuthorityError> {
    macos_sources::subscribe(reservation, desktop::Request::Host(&candidate), deadline).await
}

#[cfg(target_os = "macos")]
pub(crate) fn shutdown_desktop() {
    let wake = local_publisher().issuer.lock().unwrap().shutdown_desktop();
    if let Some(wake) = wake {
        wake();
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn bind_desktop_main_owner(lifetime: hbb_common::tokio::sync::watch::Receiver<()>) {
    macos_sources::bind_main_owner(lifetime);
}

pub(crate) fn missing_publisher(scope: &AuthorityScope) -> Option<MissingPublisher> {
    if scope.host.is_some() {
        Some(MissingPublisher::ManagedPolicy)
    } else {
        Some(MissingPublisher::SystemRouteAndTrust)
    }
}

#[cfg(test)]
pub(crate) fn isolated_reservation(slots: &Arc<Semaphore>) -> AuthorityReservation {
    AuthorityReservation::reserve(slots).unwrap()
}

#[cfg(test)]
pub(crate) fn isolated_lease(scope: AuthorityScope, slots: &Arc<Semaphore>) -> AuthorityLease {
    AuthorityLease::new(
        scope,
        NonZeroU64::new(1).unwrap(),
        isolated_reservation(slots).0,
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> ProfileFingerprint {
        ProfileFingerprint([7; 32])
    }

    fn viewer() -> AuthorityScope {
        AuthorityScope::viewer(
            "target".into(),
            Purpose::Desktop,
            "127.0.0.1:21117".parse().unwrap(),
            profile(),
        )
        .unwrap()
    }

    fn issuer() -> Issuer {
        Issuer {
            baseline: None,
            subscriptions: Vec::new(),
            next: 1,
            #[cfg(target_os = "macos")]
            desktop: desktop::Sources::default(),
        }
    }

    fn slot(limit: &Arc<Semaphore>) -> Arc<OwnedSemaphorePermit> {
        Arc::new(limit.clone().try_acquire_owned().unwrap())
    }

    fn effective() -> Effective<'static> {
        Effective {
            profile: Some(profile()),
            proxy_required: false,
            websocket_required: false,
            viewer_allowed: true,
            host: Some(HostEffective {
                id: "target",
                key: [1; 32],
                ip_restricted: false,
                id_whitelist: "Client-*",
                permissions: HostPermission::Keyboard.bit() | HostPermission::Files.bit(),
                one_way_clipboard: false,
                one_way_file: false,
            }),
        }
    }

    #[hbb_common::tokio::test]
    async fn denial_is_sticky_even_when_settings_relax_before_wake() {
        let limit = Arc::new(Semaphore::new(2));
        let mut issuer = issuer();
        let lease = issuer.issue(viewer(), slot(&limit)).unwrap();
        let check = lease.check();
        let permitted = check.current().unwrap();
        let wait = check.revoked();
        hbb_common::tokio::pin!(wait);
        assert!(hbb_common::futures::poll!(&mut wait).is_pending());
        let mut policy = effective();
        policy.proxy_required = true;
        let wake = Issuer::latch_ineligible(&mut issuer.subscriptions, Some(&policy)).unwrap();
        assert!(check
            .with_current(|_| panic!("retired handoff ran"))
            .is_none());

        policy.proxy_required = false;
        assert!(Issuer::latch_ineligible(&mut issuer.subscriptions, Some(&policy)).is_none());
        assert!(hbb_common::futures::poll!(&mut wait).is_pending());
        wake();
        assert_eq!(wait.await.get(), permitted.get() + 1);
        let newer = issuer.issue(viewer(), slot(&limit)).unwrap();
        assert!(newer.check().current().unwrap() > check.revoked().await);
        assert!(check.current().is_none());
    }

    #[hbb_common::tokio::test]
    async fn retired_desktop_peer_commit_cannot_replace_new_login() {
        use crate::{client::{desktop_peer_commit, LoginConfigHandler}, trusted_devices};
        use base::message_proto::{Auth2FA, LoginResponse, Message, PeerInfo};
        use hbb_common::{
            config::{self, Config, PeerConfig, PeerInfoSerde},
            rendezvous_proto::ConnType,
        };
        use std::{fs, path::PathBuf, sync::RwLock};

        const CHILD: &str = "RUSTDESK_TEST_DESKTOP_PEER_COMMIT_CHILD";
        const TEST: &str =
            "transport_v1::authority::tests::retired_desktop_peer_commit_cannot_replace_new_login";
        if std::env::var_os(CHILD).is_none() {
            let output = hbb_common::tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        struct TestDir(PathBuf);
        impl Drop for TestDir {
            fn drop(&mut self) {
                if let Err(error) = fs::remove_dir_all(&self.0) {
                    eprintln!("Could not remove test directory: {error}");
                }
            }
        }
        let root = std::env::temp_dir().join(format!("rustdesk-peer-commit-{}", uuid::Uuid::new_v4()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&root).unwrap();
        let root = TestDir(root);
        let profile_path = root.0.join("profile");
        #[cfg(target_os = "macos")]
        {
            config::ORG.write().unwrap().clear();
        }
        *config::APP_NAME.write().unwrap() = profile_path.to_str().unwrap().to_owned();
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            *config::APP_DIR.write().unwrap() = profile_path.to_str().unwrap().to_owned();
        }
        assert!(Config::file().starts_with(&root.0));

        let id = format!("Peer-{}", uuid::Uuid::new_v4().simple());
        let path = Config::path(format!("peers/{id}.toml"));
        assert!(path.starts_with(&root.0));
        let mut config = PeerConfig::default();
        config.password = vec![1; 32];
        config.options.insert("color".into(), "current".into());
        config.store(&id);
        let mut login = LoginConfigHandler::default();
        login.initialize(id.clone(), ConnType::DEFAULT_CONN, None, false, None, None, None, "");
        let mut old_trust = trusted_devices::client::Session::new(&login, true, Some(&[7; 32])).unwrap();
        let mut new_trust = trusted_devices::client::Session::new(&login, true, Some(&[7; 32])).unwrap();
        let login = Arc::new(RwLock::new(login));

        let limit = Arc::new(Semaphore::new(2));
        let mut issuer = issuer();
        let scope = AuthorityScope::viewer(
            id.clone(), Purpose::Desktop, "127.0.0.1:21117".parse().unwrap(), profile(),
        ).unwrap();
        let old = issuer.issue(scope.clone(), slot(&limit)).unwrap();
        let mut prompt = LoginResponse::new();
        prompt.set_error(crate::client::REQUIRE_2FA.into());
        prompt.trusted_device_v2_supported = true;
        old_trust.respond_selected(&prompt, login.clone(), old.check()).await.unwrap().unwrap();
        let mut auth = Message::new();
        auth.set_auth_2fa(Auth2FA { trust_this_device: true, ..Default::default() });
        assert!(old_trust.outgoing(auth.clone()).auth_2fa().trust_this_device);

        let before = fs::read(&path).unwrap();
        let old_stage = PeerConfig::prepare_trusted_device(
            &id,
            "retired".into(),
            PeerInfoSerde { username: "retired".into(), ..Default::default() },
            &[],
        ).unwrap();
        drop(old.terminal_guard());
        assert!(!desktop_peer_commit::finish_replace(&old.check(), old_stage).unwrap());
        assert_eq!(fs::read(&path).unwrap(), before);

        let new = issuer.issue(scope, slot(&limit)).unwrap();
        new_trust.respond_selected(&prompt, login.clone(), new.check()).await.unwrap().unwrap();
        assert!(new_trust.outgoing(auth).auth_2fa().trust_this_device);
        let mut success = LoginResponse::new();
        success.trusted_device_v2_supported = true;
        let info = PeerInfo { username: "current".into(), hostname: "new host".into(), platform: "Linux".into(), ..Default::default() };
        success.set_peer_info(info.clone());
        success.trusted_device_v2_token = vec![9; trusted_devices::TOKEN_BYTES].into();
        let trust = new_trust.respond_selected(&success, login.clone(), new.check()).await.unwrap().unwrap();
        assert!(trust.warning.is_none());
        let credential = PeerConfig::get_trusted_device_v2(&id).unwrap();
        assert!(!credential.is_empty());
        let current = desktop_peer_commit::save_recent(login.clone(), info.clone(), new.check()).await.unwrap().unwrap();
        #[cfg(all(feature = "flutter", any(windows, target_os = "linux", target_os = "macos")))]
        if !crate::managed_policy::local_ui::automatic_ab_sync_denied() {
            assert!(current.ab_event.is_some());
        }
        #[cfg(not(all(feature = "flutter", any(windows, target_os = "linux", target_os = "macos"))))]
        let _ = current;
        assert!(login.read().unwrap().trusted_device_v2.is_empty());

        let old_info = PeerInfo { username: "retired".into(), ..info.clone() };
        success.set_peer_info(old_info.clone());
        success.trusted_device_v2_supported = false;
        success.trusted_device_v2_token = vec![2; trusted_devices::TOKEN_BYTES].into();
        assert!(old_trust.respond_selected(&success, login.clone(), old.check()).await.unwrap().is_none());
        assert!(desktop_peer_commit::save_recent(login.clone(), old_info, old.check()).await.unwrap().is_none());
        assert!(login.read().unwrap().enable_trusted_devices);
        assert_eq!(login.read().unwrap().peer_info.as_ref(), Some(&info));
        assert_eq!(PeerConfig::load(&id).info.username, "current");
        assert_eq!(PeerConfig::load(&id).options["color"], "current");
        assert_eq!(PeerConfig::get_trusted_device_v2(&id).unwrap(), credential);
    }

    #[test]
    fn terminal_attachment_runs_after_publication_and_on_late_attachment() {
        let limit = Arc::new(Semaphore::new(1));
        let mut issuer = issuer();
        let lease = issuer.issue(viewer(), slot(&limit)).unwrap();
        let check = lease.check();
        let (sent, received) = std::sync::mpsc::channel();
        lease
            .attach_terminal(move |denied| {
                assert!(check.current().is_none());
                sent.send(denied).unwrap();
            })
            .unwrap();
        assert!(lease
            .attach_terminal(|_| panic!("duplicate attachment"))
            .is_err());
        let finish = Issuer::latch_ineligible(&mut issuer.subscriptions, None).unwrap();
        assert!(received.try_recv().is_err());
        finish();
        let denied = received.try_recv().unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        assert!(lease
            .attach_terminal(move |denied| sent.send(denied).unwrap())
            .is_err());
        assert_eq!(received.try_recv().unwrap(), denied);
        drop(lease);
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn desktop_recording_veto_binds_only_the_desktop_host_scope() {
        use hbb_common::base64::Engine as _;

        let relay = "127.0.0.1:21117".parse().unwrap();
        let desktop = |veto| {
            AuthorityScope::desktop_host(
                "target".into(),
                relay,
                profile(),
                HostRequirements::new([1; 32], None, &[HostPermission::Keyboard], false, false)
                    .unwrap(),
                veto,
            )
            .unwrap()
        };
        assert_ne!(desktop(false), desktop(true));
        assert_ne!(desktop(false).fingerprint(), desktop(true).fingerprint());
        assert_eq!(
            STANDARD.encode(viewer().fingerprint()),
            "zLaDmuYLHAJqC9mCAN77HzZu9UCiF3L/iuyYl0CEevI="
        );
        let files = AuthorityScope::host(
            "target".into(),
            Purpose::Files,
            relay,
            profile(),
            HostRequirements::new([1; 32], None, &[HostPermission::Files], false, true).unwrap(),
        )
        .unwrap();
        assert_eq!(
            STANDARD.encode(files.fingerprint()),
            "a+jmd/ETkNXcbiV581Vw5LWyqgKxyEVObw3vV8hcknw="
        );
    }

    #[test]
    fn local_file_denial_retires_only_file_scope() {
        let limit = Arc::new(Semaphore::new(3));
        let mut issuer = issuer();
        let viewer = issuer.issue(viewer(), slot(&limit)).unwrap();
        let host = |purpose, permission| {
            let relay = "[fe80::1%4]:21117".parse().unwrap();
            let requirements = HostRequirements::new(
                [1; 32],
                Some(" CLIENT-9 @example ".into()),
                &[permission],
                false,
                false,
            )
            .unwrap();
            match purpose {
                Purpose::Desktop => AuthorityScope::desktop_host(
                    "target".into(),
                    relay,
                    profile(),
                    requirements,
                    false,
                ),
                Purpose::Files => {
                    AuthorityScope::host("target".into(), purpose, relay, profile(), requirements)
                }
            }
            .unwrap()
        };
        let desktop = issuer
            .issue(
                host(Purpose::Desktop, HostPermission::Keyboard),
                slot(&limit),
            )
            .unwrap();
        let files = issuer
            .issue(host(Purpose::Files, HostPermission::Files), slot(&limit))
            .unwrap();
        let mut policy = effective();
        assert!(policy.allows(files.scope()));
        policy.host.as_mut().unwrap().permissions = HostPermission::Keyboard.bit();
        Issuer::latch_ineligible(&mut issuer.subscriptions, Some(&policy)).unwrap()();
        assert!(files.check().current().is_none());
        assert!(desktop.check().current().is_some());
        assert!(viewer.check().current().is_some());

        let mut new_scope = desktop.scope().clone();
        let mut other_relay = match new_scope.relay {
            SocketAddr::V6(addr) => addr,
            _ => unreachable!(),
        };
        other_relay.set_scope_id(5);
        new_scope.relay = other_relay.into();
        assert_ne!(new_scope.fingerprint(), desktop.scope().fingerprint());
    }

    #[hbb_common::tokio::test]
    async fn selected_round_with_missing_handoff_fails_and_replacement_retires_it() {
        let pair = crate::transport_v1::session::tests::secured_pair().await;
        let (legacy, _peer) = hbb_common::tokio::io::duplex(64);
        let legacy = hbb_common::Stream::Tcp(hbb_common::tcp::FramedStream::from(
            legacy,
            "127.0.0.1:21118".parse().unwrap(),
        ));
        let leg = pair.client.quic_control().unwrap().stable_id();
        let mut state = crate::ui_session_interface::ConnectionRoundState::default();
        let first = state.new_round();
        let close = state.transport_v1_close_for(first).unwrap();
        let lease = issuer()
            .issue(
                AuthorityScope {
                    purpose: Purpose::Files,
                    ..viewer()
                },
                slot(&Arc::new(Semaphore::new(1))),
            )
            .unwrap();
        assert!(state.select_transport_v1_recovery(
            first,
            &close,
            Purpose::Files,
            lease.terminal_guard()
        ));
        assert!(state.try_begin_transport_v1_commit(first));
        assert!(state.bind_transport_v1_files_leg(first, leg));
        state.set_connected();
        assert!(matches!(
            state.take_transport_v1_desktop_recovery(first, &close, &pair.client),
            Err(error) if error.to_string() == "Mismatched Transport V1 recovery purpose"
        ));
        assert!(state
            .take_transport_v1_recovery(first, &close, &pair.client)
            .is_err());
        assert!(state
            .take_transport_v1_recovery(first, &close, &legacy)
            .is_err());
        let next = state.new_round();
        assert!(lease.check().current().is_none());
        let fresh = state.transport_v1_close_for(next).unwrap();
        assert!(state.try_begin_transport_v1_commit(next));
        assert!(state.bind_transport_v1_files_leg(next, leg));
        state.set_connected();
        assert!(state
            .take_transport_v1_recovery(next, &close, &pair.client)
            .is_err());
        assert!(state
            .take_transport_v1_recovery(next, &fresh, &pair.client)
            .unwrap()
            .is_none());
        assert!(state
            .take_transport_v1_recovery(next, &fresh, &legacy)
            .unwrap()
            .is_none());

        let desktop = state.new_round();
        let close = state.transport_v1_close_for(desktop).unwrap();
        let lease = issuer()
            .issue(viewer(), slot(&Arc::new(Semaphore::new(1))))
            .unwrap();
        assert!(state.select_transport_v1_recovery(
            desktop,
            &close,
            Purpose::Desktop,
            lease.terminal_guard()
        ));
        assert!(state.try_begin_transport_v1_commit(desktop));
        state.set_connected();
        assert!(matches!(
            state.take_transport_v1_desktop_recovery(desktop, &close, &pair.client),
            Err(error) if error.to_string() == "Missing Transport V1 recovery handoff"
        ));
        let next = state.new_round();
        assert!(lease.check().current().is_none());
        let fresh = state.transport_v1_close_for(next).unwrap();
        state.set_connected();
        assert!(state
            .take_transport_v1_desktop_recovery(next, &close, &pair.client)
            .is_err());
        assert!(state
            .take_transport_v1_desktop_recovery(next, &fresh, &pair.client)
            .unwrap()
            .is_none());
    }

    #[test]
    fn pending_slots_share_the_limit_and_generation_never_wraps() {
        let held: Vec<_> = (0..SUBSCRIPTION_LIMIT)
            .map(|_| AuthorityReservation::local().unwrap())
            .collect();
        assert!(matches!(
            AuthorityReservation::local(),
            Err(AuthorityError::Busy)
        ));
        drop(held);
        assert!(matches!(
            AuthorityReservation::local().unwrap().subscribe(viewer()),
            Err(AuthorityError::Unqualified(
                MissingPublisher::SystemRouteAndTrust
            ))
        ));

        let mut issuer = issuer();
        issuer.next = u64::MAX - 1;
        let limit = Arc::new(Semaphore::new(2));
        let last = issuer.issue(viewer(), slot(&limit)).unwrap();
        assert_eq!(last.check().current().unwrap().get(), u64::MAX - 1);
        assert!(matches!(
            issuer.issue(viewer(), slot(&limit)),
            Err(AuthorityError::Exhausted)
        ));
    }
}
