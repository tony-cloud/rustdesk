use super::*;
use sha2::{Digest, Sha256};
use usb_tunnel_platform::{descriptor_facts, Approval, Attached, Captured};
use usb_tunnel_policy::{classify, classify_incoming, PolicyDecision};

#[cfg(target_os = "linux")]
#[path = "serial.rs"]
mod serial;

fn measured(rtt: Duration) -> Duration {
    if rtt.is_zero() {
        DEADLINE
    } else {
        rtt
    }
}

fn approval(device: &DeviceInfo, allowed: u32, context: PolicyContext) -> io::Result<Approval> {
    let warnings = match classify(&device.facts, &Default::default(), &context) {
        PolicyDecision::Allow => Vec::new(),
        PolicyDecision::AllowWithWarning(warnings) if mask(&warnings) & !allowed == 0 => warnings,
        _ => return Err(denied()),
    };
    Ok(Approval {
        context,
        warnings,
        ..Approval::default()
    })
}

fn validate_peer(peer: &str) -> io::Result<()> {
    if peer.trim().is_empty() || peer.len() > 256 || peer.chars().any(char::is_control) {
        return Err(denied());
    }
    Ok(())
}

struct Port<'a> {
    key: String,
    state: &'a State,
}

impl Drop for Port<'_> {
    fn drop(&mut self) {
        self.state.ports.lock().unwrap().remove(&self.key);
    }
}

async fn active(caller: &auth::Caller) -> io::Result<()> {
    if timeout(Duration::from_secs(1), caller.active()).await? {
        Ok(())
    } else {
        Err(denied())
    }
}

impl State {
    pub(super) fn expose(&self, device: DeviceInfo) -> io::Result<Info> {
        let mut info = Info::from(device);
        let mut digest = Sha256::new();
        digest.update(self.secret);
        digest.update(serde_json::to_vec(&info)?);
        info.id = format!("{:x}", digest.finalize());
        Ok(info)
    }

    async fn acquire<T>(
        &self,
        control: &mut BoxStream,
        caller: &auth::Caller,
        start: impl std::future::Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        // Only after setup succeeds may the client begin lease heartbeats.
        tokio::select! {
            biased;
            _ = control.read_u8() => Err(denied()),
            result = self.bounded(DEADLINE, async {
                active(caller).await?;
                start.await
            }) => result,
        }
    }

    async fn selected(&self, id: &str) -> io::Result<DeviceInfo> {
        let devices = self.bounded(DEADLINE, self.backend.enumerate()).await?;
        for device in devices {
            if self.expose(device.clone())?.id == id {
                return Ok(device);
            }
        }
        Err(denied())
    }

    pub(super) async fn export(
        &self,
        control: &mut BoxStream,
        caller: &auth::Caller,
        peer: &str,
        mut id: String,
        mut allowed: u32,
        mut context: PolicyContext,
    ) -> io::Result<()> {
        validate_peer(peer)?;
        active(caller).await?;
        let mut device = self.selected(&id).await?;
        let port = device.port.clone();
        if port.is_empty() || !self.ports.lock().unwrap().insert(port.clone()) {
            return Err(denied());
        }
        let _reservation = Port {
            key: port.clone(),
            state: self,
        };
        #[cfg(target_os = "linux")]
        let mut serial_lease = None;
        context.rtt = measured(context.rtt);
        allowed = mask(&approval(&device, allowed, context)?.warnings);
        self.bounded(DEADLINE, send(control, &Reply::Ok)).await?;
        let mut first = true;
        loop {
            let limit = if first {
                Duration::from_secs(75)
            } else {
                DEADLINE
            };
            match self.bounded(limit, receive(control)).await? {
                Request::Capture(key, rtt) if key == id => {
                    context.rtt = measured(rtt);
                }
                _ => return Err(denied()),
            }
            // Linux capture rechecks the full arrival record on this port.
            if first || !cfg!(target_os = "linux") {
                device = self.selected(&id).await?;
            }
            let grant = approval(&device, allowed, context)?;
            allowed = mask(&grant.warnings);
            let data = self.data(control, caller).await?;
            #[cfg(target_os = "linux")]
            if first {
                serial_lease = serial::arm(&port);
            }
            let Captured {
                stream,
                snapshot,
                lease,
            } = self
                .acquire(control, caller, self.backend.capture(&device, &grant))
                .await?;
            self.forward(control, caller, data, stream, lease, Some(snapshot))
                .await?;
            device = self
                .bounded(STICKY, async {
                    if !matches!(receive(control).await?, Request::Arrival) {
                        return Err(denied());
                    }
                    #[cfg(target_os = "linux")]
                    if serial_lease.is_some() {
                        // The client must wait for the replacement offer before writing again.
                        return tokio::select! {
                            biased;
                            _ = control.read_u8() => Err(denied()),
                            arrival = self.backend.wait_for_arrival(&port) => arrival,
                        };
                    }
                    self.backend.wait_for_arrival(&port).await
                })
                .await?;
            if device.port != port {
                return Err(denied());
            }
            approval(&device, allowed, context)?;
            let info = self.expose(device.clone())?;
            id = info.id.clone();
            self.bounded(DEADLINE, send(control, &Reply::Devices(vec![info])))
                .await?;
            first = false;
        }
    }

    pub(super) async fn import(
        &self,
        control: &mut BoxStream,
        caller: &auth::Caller,
        peer: &str,
        mut device: Offer,
        rtt: Duration,
    ) -> io::Result<()> {
        validate_peer(peer)?;
        if device.generation != 1
            || device.id == 0
            || device.warnings & !(MASS_STORAGE | BLUETOOTH | ISOCHRONOUS) != 0
        {
            return Err(denied());
        }
        active(caller).await?;
        self.bounded(DEADLINE, send(control, &Reply::Ok)).await?;
        let mut first = true;
        loop {
            let mut wait = Duration::from_secs(15);
            if !first {
                // The import worker waits for the replacement offer before dialing again.
                wait += STICKY + DEADLINE;
            }
            let Request::Attach(next) = self.bounded(wait, receive(control)).await? else {
                return Err(denied());
            };
            let snapshot = self.bounded(DEADLINE, read_snapshot(control)).await?;
            validate_import(&device, &next, &snapshot, first, rtt)?;
            let data = self.data(control, caller).await?;
            let Attached { stream, lease } = self
                .acquire(control, caller, self.backend.attach(&snapshot))
                .await?;
            self.forward(control, caller, data, stream, lease, None)
                .await?;
            device = next;
            first = false;
        }
    }
}

fn validate_import(
    approved: &Offer,
    next: &Offer,
    snapshot: &DescriptorSnapshot,
    first: bool,
    rtt: Duration,
) -> io::Result<()> {
    let context = PolicyContext {
        rtt: measured(rtt),
        importer_macos: cfg!(target_os = "macos"),
    };
    let generation = if first {
        1
    } else {
        approved.generation.checked_add(1).ok_or_else(denied)?
    };
    if next.id != approved.id
        || next.generation != generation
        || next.warnings & !approved.warnings != 0
        || (first
            && (next.vid, next.pid, &next.label) != (approved.vid, approved.pid, &approved.label))
        || snapshot.vid_pid()? != (next.vid, next.pid)
    {
        return Err(denied());
    }
    match classify_incoming(&descriptor_facts(snapshot)?, &context) {
        PolicyDecision::Allow => Ok(()),
        PolicyDecision::AllowWithWarning(warnings) if mask(&warnings) & !next.warnings == 0 => {
            Ok(())
        }
        _ => Err(denied()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use usb_tunnel_proto::Descriptor;

    fn storage() -> DescriptorSnapshot {
        DescriptorSnapshot {
            devid: 0x10002,
            speed: 3,
            descriptors: vec![
                Descriptor {
                    kind: 1,
                    index: 0,
                    w_index: 0,
                    data: vec![18, 1, 0, 2, 0, 0, 0, 64, 1, 2, 3, 4, 0, 1, 0, 0, 0, 1],
                },
                Descriptor {
                    kind: 2,
                    index: 0,
                    w_index: 0,
                    data: vec![9, 2, 18, 0, 1, 1, 0, 128, 50, 9, 4, 0, 0, 0, 8, 6, 80, 0],
                },
            ],
        }
    }

    #[test]
    fn an_offer_cannot_substitute_an_identical_device_or_hide_a_storage_warning() {
        let snapshot = storage();
        let offer = || Offer {
            id: 7,
            generation: 1,
            label: "Storage".into(),
            vid: 0x201,
            pid: 0x403,
            warnings: MASS_STORAGE,
        };
        let mut next = offer();
        validate_import(&offer(), &next, &snapshot, true, DEADLINE).unwrap();
        next.id += 2;
        assert!(validate_import(&offer(), &next, &snapshot, true, DEADLINE).is_err());
        next = offer();
        next.warnings = 0;
        assert!(validate_import(&next, &next, &snapshot, true, DEADLINE).is_err());
        next.generation += 1;
        assert!(validate_import(&offer(), &next, &snapshot, false, DEADLINE).is_err());
    }

    #[test]
    fn a_replacement_must_pass_current_export_policy() {
        let mut facts = descriptor_facts(&storage()).unwrap();
        facts.virtual_bus = Some(false);
        facts.network.complete = true;
        let mut device = DeviceInfo {
            id: "local".into(),
            port: "2-1".into(),
            label: "USB".into(),
            facts,
        };
        assert!(approval(&device, 0, PolicyContext::default()).is_err());
        approval(&device, MASS_STORAGE, PolicyContext::default()).unwrap();
        device.facts.network.has_route = true;
        assert!(approval(&device, u32::MAX, PolicyContext::default()).is_err());
    }
}
