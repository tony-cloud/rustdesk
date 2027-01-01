use crate::broker::Broker;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    future::{poll_fn, Future},
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};
use tokio::{sync::mpsc, time::timeout};
use usb_tunnel_platform::{Approval, Backend, DeviceInfo};
use usb_tunnel_policy::{classify, PolicyContext, PolicyDecision, WarningKind};
use usb_tunnel_proto::{Device, Platform};
use usb_tunnel_proxy::{
    session::{Command, Event, Export, Session, BLUETOOTH, ISOCHRONOUS, MASS_STORAGE},
    PumpOptions,
};

const APPROVAL_LIMIT: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub(super) enum Request {
    Status,
    List,
    Share {
        id: u64,
        generation: u32,
        warnings: u32,
        #[serde(default)]
        confirmed: bool,
        squelch: Option<bool>,
    },
    Confirm {
        id: u64,
        generation: u32,
        warnings: u32,
        #[serde(default)]
        confirmed: bool,
        squelch: Option<bool>,
    },
    Reject {
        id: u64,
        generation: u32,
    },
    Detach {
        id: u64,
        generation: u32,
    },
}

#[derive(Serialize, Default)]
pub(super) struct Status {
    eligible: bool,
    pub available: bool,
    pub session: String,
    export: bool,
    import: bool,
    peer: String,
    pub error: String,
    devices: Vec<Row>,
    #[serde(skip)]
    remote_macos: bool,
}

#[derive(Serialize)]
struct Row {
    id: u64,
    generation: u32,
    label: String,
    port: String,
    vid: u16,
    pid: u16,
    warnings: u32,
    local: bool,
    state: &'static str,
    blocked: String,
    composite_msc: bool,
    advanced_msc: bool,
    squelch: bool,
    #[serde(skip)]
    source: Source,
}

enum Source {
    Local(DeviceInfo, Approval),
    Remote(u64, Device),
}

fn debugger(vid: u16, pid: u16) -> bool {
    matches!(
        (vid, pid),
        (0x0d28, 0x0204) | (0x0483, 0x374b | 0x374e | 0x374f)
    )
}

impl Row {
    fn local(id: u64, device: DeviceInfo, context: PolicyContext) -> Self {
        let mut approval = Approval {
            context,
            ..Approval::default()
        };
        let blocked = match classify(&device.facts, &approval.config, &approval.context) {
            PolicyDecision::Allow => String::new(),
            PolicyDecision::AllowWithWarning(warnings) => {
                approval.warnings = warnings;
                String::new()
            }
            PolicyDecision::ProtectedInput(kind) => format!("Protected input ({kind:?})"),
            PolicyDecision::HardBlocked(reason) => format!("Blocked ({reason:?})"),
        };
        let warnings = approval.warnings.iter().fold(0, |mask, warning| {
            mask | match warning {
                WarningKind::MassStorage => MASS_STORAGE,
                WarningKind::Bluetooth => BLUETOOTH,
                WarningKind::Isochronous => ISOCHRONOUS,
            }
        });
        // The classifier warns if any disk lacks a companion in its configuration.
        let composite_msc = blocked.is_empty()
            && warnings == 0
            && device
                .facts
                .interfaces
                .iter()
                .any(|i| (i.class, i.subclass, i.protocol) == (8, 6, 0x50));
        let debugger = debugger(device.facts.vid, device.facts.pid);
        Self {
            id,
            generation: 1,
            label: device.label.clone(),
            port: device.port.clone(),
            vid: device.facts.vid,
            pid: device.facts.pid,
            warnings,
            local: true,
            state: "local",
            blocked,
            composite_msc,
            advanced_msc: composite_msc && !debugger,
            squelch: composite_msc && debugger,
            source: Source::Local(device, approval),
        }
    }

    fn offered(request: u64, device: Device) -> Self {
        // Offers lack descriptors. The importer verifies companion disk endpoints on attach.
        let composite_msc = device.warnings & MASS_STORAGE == 0;
        let debugger = debugger(device.vid, device.pid);
        Self {
            id: device.device_id,
            generation: device.generation,
            label: device.label.clone(),
            port: String::new(),
            vid: device.vid,
            pid: device.pid,
            warnings: device.warnings,
            local: false,
            state: "offered",
            blocked: String::new(),
            composite_msc,
            advanced_msc: composite_msc && !debugger,
            squelch: composite_msc && debugger,
            source: Source::Remote(request, device),
        }
    }

    fn accept(
        &mut self,
        broker: Arc<Broker>,
        rtt: Duration,
        squelch: Option<bool>,
    ) -> io::Result<Work> {
        let Source::Remote(request_id, device) = &self.source else {
            return Err(invalid());
        };
        let squelch = if self.composite_msc {
            squelch
        } else {
            Some(false)
        };
        self.squelch = squelch.unwrap_or(self.squelch);
        self.state = "pending";
        let command = Command::Accept {
            request_id: *request_id,
            options: PumpOptions {
                squelch_composite_msc: squelch,
                ..Default::default()
            },
        };
        let device = device.clone();
        let context = PolicyContext {
            rtt,
            importer_macos: cfg!(target_os = "macos"),
        };
        Ok(Work {
            id: Some(self.id),
            result: Box::pin(async move {
                timeout(APPROVAL_LIMIT, broker.approve_import(&device, context)).await??;
                Ok(Completed::Approved(command))
            }),
        })
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "USB selection changed. Check the device list and try again.",
    )
}

enum Completed {
    Devices(Vec<DeviceInfo>),
    Approved(Command),
}

struct Work {
    id: Option<u64>,
    result: Pin<Box<dyn Future<Output = io::Result<Completed>> + Send>>,
}

// An incoming offer can arrive during a refresh or another device's approval.
async fn finish(work: &mut Vec<Work>) -> (Option<u64>, io::Result<Completed>) {
    poll_fn(|cx| {
        for (index, job) in work.iter_mut().enumerate() {
            if let Poll::Ready(result) = job.result.as_mut().poll(cx) {
                return Poll::Ready((work.swap_remove(index).id, result));
            }
        }
        Poll::Pending
    })
    .await
}

impl Status {
    pub fn new(peer: String, key: &str) -> Self {
        Self {
            eligible: true,
            session: format!("{:x}", Sha256::digest(key.as_bytes())),
            peer,
            ..Default::default()
        }
    }

    fn row(&mut self, id: u64, generation: u32) -> io::Result<&mut Row> {
        self.devices
            .iter_mut()
            .find(|row| row.id == id && row.generation == generation)
            .ok_or_else(invalid)
    }

    fn remove(&mut self, id: u64, broker: &Broker, work: &mut Vec<Work>) {
        work.retain(|job| job.id != Some(id));
        if let Some(index) = self.devices.iter().position(|row| row.id == id) {
            let row = self.devices.remove(index);
            if row.local {
                broker.revoke_export(&row.port);
            } else {
                broker.revoke_import(id);
            }
        }
    }

    fn request(
        &mut self,
        request: Request,
        broker: &Arc<Broker>,
        work: &mut Vec<Work>,
        rtt: Duration,
    ) -> io::Result<Option<Command>> {
        match request {
            Request::Reject { id, generation } => {
                let row = self.row(id, generation)?;
                let Source::Remote(request_id, _) = &row.source else {
                    return Err(invalid());
                };
                if row.state != "offered" {
                    return Err(invalid());
                }
                let command = Command::Reject {
                    request_id: *request_id,
                };
                self.remove(id, broker, work);
                Ok(Some(command))
            }
            Request::Detach { id, generation } => {
                let row = self.row(id, generation)?;
                if !matches!(row.state, "pending" | "active") {
                    return Err(invalid());
                }
                if work.iter().any(|job| job.id == Some(id)) {
                    let command = match row.source {
                        Source::Local(..) => None,
                        Source::Remote(request_id, _) => Some(Command::Reject { request_id }),
                    };
                    self.remove(id, broker, work);
                    return Ok(command);
                }
                Ok(Some(Command::Detach {
                    device_id: id,
                    generation,
                }))
            }
            Request::List if self.export && !work.iter().any(|job| job.id.is_none()) => {
                let broker = broker.clone();
                work.push(Work {
                    id: None,
                    result: Box::pin(async move {
                        timeout(Duration::from_secs(5), broker.enumerate())
                            .await
                            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
                            .map(Completed::Devices)
                    }),
                });
                Ok(None)
            }
            Request::List => Ok(None),
            Request::Share {
                id,
                generation,
                warnings,
                confirmed,
                squelch,
            } if self.export => {
                let row = self.row(id, generation)?;
                let Source::Local(device, approval) = &row.source else {
                    return Err(invalid());
                };
                if row.state != "local"
                    || !row.blocked.is_empty()
                    || row.warnings != warnings
                    || (warnings != 0 && !confirmed)
                    || (squelch.is_some() && !row.composite_msc)
                {
                    return Err(invalid());
                }
                let mut approval = approval.clone();
                approval.context.rtt = rtt;
                if approval.check(device).is_err() {
                    *row = Row::local(id, device.clone(), approval.context);
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "USB sharing requirements changed. Review the warnings and try again.",
                    ));
                }
                let default = row.composite_msc && !row.advanced_msc;
                row.squelch = squelch.unwrap_or(default);
                let export = Export {
                    device_id: id,
                    device: device.clone(),
                    approval,
                    options: PumpOptions {
                        squelch_composite_msc: squelch.filter(|&value| value != default),
                        ..Default::default()
                    },
                };
                let broker = broker.clone();
                work.push(Work {
                    id: Some(id),
                    result: Box::pin(async move {
                        timeout(
                            APPROVAL_LIMIT,
                            broker.approve_export(&export.device, &export.approval),
                        )
                        .await??;
                        Ok(Completed::Approved(Command::Share {
                            request_id: None,
                            export,
                        }))
                    }),
                });
                row.state = "pending";
                Ok(None)
            }
            Request::Confirm {
                id,
                generation,
                warnings,
                confirmed,
                squelch,
            } if self.import && confirmed && warnings != 0 => {
                let row = self.row(id, generation)?;
                if row.state != "offered" || row.warnings != warnings {
                    return Err(invalid());
                }
                work.push(row.accept(broker.clone(), rtt, squelch)?);
                Ok(None)
            }
            _ => Err(invalid()),
        }
    }

    fn event(
        &mut self,
        event: Event,
        broker: &Arc<Broker>,
        work: &mut Vec<Work>,
        rtt: Duration,
    ) -> Option<Command> {
        match event {
            Event::Ready {
                export,
                import,
                platform,
                ..
            } => {
                self.remote_macos = platform == Platform::MacOS;
                self.export = export;
                self.import = import;
                self.available = export || import;
                self.eligible = self.available;
            }
            // No remote catalogue. Only a locally approved Share discloses a device.
            Event::List { request_id } => {
                return Some(Command::Devices {
                    request_id,
                    devices: vec![],
                })
            }
            Event::Request { request_id, .. } => return Some(Command::Reject { request_id }),
            Event::Devices(_) => {}
            Event::Offer {
                request_id,
                device,
                squelch,
            } => {
                if !self.import
                    || device.device_id == 0
                    || device.device_id > i64::MAX as u64
                    || device.generation != 1
                    || device.warnings & !(MASS_STORAGE | BLUETOOTH | ISOCHRONOUS) != 0
                {
                    return Some(Command::Reject { request_id });
                }
                let mut row = Row::offered(request_id, device);
                if row.warnings == 0 {
                    match row.accept(broker.clone(), rtt, squelch) {
                        Ok(job) => work.push(job),
                        Err(_) => return Some(Command::Reject { request_id }),
                    }
                }
                self.devices.push(row);
            }
            Event::Active {
                device_id,
                generation,
                device,
            } => {
                if let Some(row) = self.devices.iter_mut().find(|row| row.id == device_id) {
                    row.state = "active";
                    row.generation = generation;
                    row.label = device.label;
                    row.vid = device.vid;
                    row.pid = device.pid;
                    row.warnings = device.warnings;
                }
            }
            Event::Detached { device_id, .. } => self.remove(device_id, broker, work),
            Event::Failure { device_id, error } => {
                self.error = error.to_string();
                if let Some(id) = device_id {
                    if self
                        .devices
                        .iter()
                        .any(|r| r.id == id && r.state == "pending")
                    {
                        self.remove(id, broker, work);
                    }
                }
            }
        }
        None
    }
}

pub(super) async fn serve(
    session: &Session,
    broker: Arc<Broker>,
    dialer: bool,
    mut requests: mpsc::Receiver<Request>,
    mut events: mpsc::Receiver<Event>,
    state: Arc<Mutex<Status>>,
) -> io::Result<()> {
    let mut work = Vec::new();
    let mut next_id: u64 = if dialer { 1 } else { 2 };
    loop {
        let command = tokio::select! {
            event = events.recv() => {
                let Some(event) = event else { return Ok(()) };
                state.lock().unwrap().event(event, &broker, &mut work, session.rtt())
            }
            request = requests.recv() => {
                let Some(request) = request else { return Ok(()) };
                let mut status = state.lock().unwrap();
                match status.request(request, &broker, &mut work, session.rtt()) {
                    Ok(command) => command,
                    Err(error) => {
                        status.error = error.to_string();
                        None
                    }
                }
            }
            (id, result) = finish(&mut work) => {
                let mut status = state.lock().unwrap();
                match result {
                    Ok(Completed::Approved(command)) => Some(command),
                    Ok(Completed::Devices(devices)) => {
                        status.devices.retain(|row| row.state != "local");
                        let context = PolicyContext { rtt: session.rtt(), importer_macos: status.remote_macos };
                        for device in devices {
                            if !status.devices.iter().any(|row| row.local && row.port == device.port) {
                                status.devices.push(Row::local(next_id, device, context));
                                next_id = next_id.checked_add(2).ok_or_else(invalid)?;
                            }
                        }
                        None
                    }
                    Err(error) => {
                        status.error = error.to_string();
                        match id.and_then(|id| status.row(id, 1).ok()) {
                            Some(row) if row.local => {
                                row.state = "local";
                                None
                            }
                            Some(row) => {
                                let Source::Remote(request_id, _) = row.source else { return Err(invalid()) };
                                let id = row.id;
                                status.remove(id, &broker, &mut work);
                                Some(Command::Reject { request_id })
                            }
                            None => None,
                        }
                    }
                }
            }
        };
        if let Some(command) = command {
            session.send(command).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};
    use usb_tunnel_policy::{DeviceFacts, InterfaceFacts, NetworkFacts};

    fn device(class: u8) -> DeviceInfo {
        DeviceInfo {
            id: "opaque".into(),
            port: "2-1".into(),
            label: "Probe".into(),
            facts: DeviceFacts {
                virtual_bus: Some(false),
                network: NetworkFacts {
                    complete: true,
                    ..Default::default()
                },
                interfaces: vec![InterfaceFacts {
                    class,
                    ..Default::default()
                }],
                ..Default::default()
            },
        }
    }

    fn local(class: u8) -> Row {
        Row::local(1, device(class), PolicyContext::default())
    }

    fn offer(warnings: u32) -> Event {
        Event::Offer {
            request_id: 7,
            squelch: None,
            device: Device {
                device_id: 2,
                generation: 1,
                label: "Debugger".into(),
                vid: 0x0d28,
                pid: 0x0204,
                warnings,
            },
        }
    }

    #[test]
    fn only_companion_disks_offer_a_one_click_storage_choice() {
        let broker = Arc::new(Broker::new("peer".into()));
        for (vid, pid, default) in [
            (0x0d28, 0x0204, true),
            (0x0483, 0x374b, true),
            (1, 2, false),
        ] {
            let mut probe = device(0xff);
            probe.facts.vid = vid;
            probe.facts.pid = pid;
            probe.facts.interfaces[0].configuration = 1;
            probe.facts.interfaces.push(InterfaceFacts {
                configuration: 1,
                number: 1,
                class: 8,
                subclass: 6,
                protocol: 0x50,
                ..Default::default()
            });
            let mut status = Status {
                export: true,
                import: true,
                devices: vec![Row::local(1, probe, PolicyContext::default())],
                ..Default::default()
            };
            let row = &to_value(&status).unwrap()["devices"][0];
            assert_eq!(row["composite_msc"], true);
            assert_eq!(row["advanced_msc"], !default);
            assert_eq!(row["squelch"], default);
            let mut work = vec![];
            let share = json!({"op":"share", "id":1, "generation":1, "warnings":0,
                               "squelch": !default});
            status
                .request(
                    from_value(share).unwrap(),
                    &broker,
                    &mut work,
                    Duration::ZERO,
                )
                .unwrap();
            let mut incoming = offer(0);
            if let Event::Offer { squelch, .. } = &mut incoming {
                *squelch = Some(!default);
            }
            status.event(incoming, &broker, &mut work, Duration::ZERO);
            let reply = to_value(status).unwrap();
            for id in [0, 1] {
                assert_eq!(reply["devices"][id]["state"], "pending");
                assert_eq!(reply["devices"][id]["squelch"], !default);
            }
        }
    }

    #[test]
    fn allow_starts_both_directions_without_a_prompt() {
        let broker = Arc::new(Broker::new("peer".into()));
        let mut status = Status {
            export: true,
            import: true,
            devices: vec![local(0xff)],
            ..Default::default()
        };
        let mut work = vec![];
        let share = json!({"op":"share", "id":1, "generation":1, "warnings":0});
        let mut invalid = share.clone();
        invalid["squelch"] = json!(false);
        assert!(status
            .request(
                from_value(invalid).unwrap(),
                &broker,
                &mut work,
                Duration::ZERO
            )
            .is_err());
        status
            .request(
                from_value(share).unwrap(),
                &broker,
                &mut work,
                Duration::ZERO,
            )
            .unwrap();
        status.event(offer(0), &broker, &mut work, Duration::ZERO);
        let reply = to_value(status).unwrap();
        assert_eq!(reply["devices"][0]["state"], "pending");
        assert_eq!(reply["devices"][1]["state"], "pending");
        assert_eq!(reply["devices"][1]["squelch"], true);
        assert!(reply.get("prompt").is_none());
    }

    #[test]
    fn higher_rtt_requires_confirmation_of_the_new_isochronous_warning() {
        let broker = Arc::new(Broker::new("peer".into()));
        let mut probe = device(0xff);
        probe.facts.interfaces[0].endpoint_attributes = vec![1];
        let mut status = Status {
            export: true,
            devices: vec![Row::local(1, probe, PolicyContext::default())],
            ..Default::default()
        };
        let mut work = vec![];
        let rtt = Duration::from_millis(26);
        let mut share = |status: &mut Status, warnings, confirmed| {
            let request = json!({"op":"share", "id":1, "generation":1,
                                 "warnings":warnings, "confirmed":confirmed});
            status.request(from_value(request).unwrap(), &broker, &mut work, rtt)
        };
        assert!(share(&mut status, 0, false).is_err());
        let row = &to_value(&status).unwrap()["devices"][0];
        assert_eq!(row["state"], "local");
        assert_eq!(row["warnings"], ISOCHRONOUS);
        assert!(share(&mut status, 0, true).is_err());
        assert!(share(&mut status, ISOCHRONOUS, false).is_err());
        share(&mut status, ISOCHRONOUS, true).unwrap();
        assert_eq!(to_value(status).unwrap()["devices"][0]["state"], "pending");
    }

    #[test]
    fn storage_needs_explicit_confirmation_of_the_exact_warning() {
        let broker = Arc::new(Broker::new("peer".into()));
        let mut status = Status {
            export: true,
            import: true,
            devices: vec![local(8)],
            ..Default::default()
        };
        let mut work = vec![];
        status.event(offer(MASS_STORAGE), &broker, &mut work, Duration::ZERO);
        assert_eq!(to_value(&status).unwrap()["devices"][1]["state"], "offered");
        for (op, id) in [("share", 1), ("confirm", 2)] {
            let mut submit = |warnings, confirmed| {
                let request = json!({"op":op, "id":id, "generation":1,
                                     "warnings":warnings, "confirmed":confirmed});
                status.request(
                    from_value(request).unwrap(),
                    &broker,
                    &mut work,
                    Duration::ZERO,
                )
            };
            assert!(submit(0, true).is_err());
            assert!(submit(MASS_STORAGE, false).is_err());
            submit(MASS_STORAGE, true).unwrap();
        }
    }

    #[test]
    fn invalid_offers_and_blocked_devices_are_rejected() {
        let broker = Arc::new(Broker::new("peer".into()));
        let mut status = Status {
            export: true,
            import: true,
            devices: vec![local(9)],
            ..Default::default()
        };
        let mut work = vec![];
        let share = json!({"op":"share", "id":1, "generation":1, "warnings":0, "confirmed":true});
        assert!(status
            .request(
                from_value(share).unwrap(),
                &broker,
                &mut work,
                Duration::ZERO
            )
            .is_err());
        assert!(matches!(
            status.event(offer(8), &broker, &mut work, Duration::ZERO),
            Some(Command::Reject { request_id: 7 })
        ));
        assert!(matches!(
            status.event(Event::List { request_id: 9 }, &broker, &mut work, Duration::ZERO),
            Some(Command::Devices { devices, .. }) if devices.is_empty()
        ));
    }
}
