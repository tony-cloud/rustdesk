use super::{Denials, Snapshot};

pub(crate) enum VerifiedPolicy {
    Absent,
    Active {
        cursor: Cursor,
        rules: Box<Snapshot>,
        denials: Denials,
    },
}

pub(crate) struct Cursor {
    context: [u8; 32],
    revision: u64,
    payload: [u8; 32],
}

impl VerifiedPolicy {
    pub(crate) fn snapshot(&self) -> Option<&Snapshot> {
        match self {
            Self::Absent => None,
            Self::Active { rules, .. } => Some(rules),
        }
    }

    pub(crate) fn denials(&self) -> Denials {
        match self {
            Self::Absent => Denials::default(),
            Self::Active { denials, .. } => *denials,
        }
    }

    pub(crate) fn continuous(&self, next: &Self) -> bool {
        match (self, next) {
            (Self::Absent, Self::Absent) => true,
            (
                Self::Active {
                    cursor: previous, ..
                },
                Self::Active { cursor: next, .. },
            ) => {
                previous.context == next.context
                    && ((previous.revision == next.revision && previous.payload == next.payload)
                        || previous.revision.checked_add(1) == Some(next.revision))
            }
            _ => false,
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn installed() -> bool {
    super::store::installed()
}

#[cfg(target_os = "macos")]
pub(crate) fn read_watched() -> hbb_common::ResultType<(
    crate::platform::transport_v1::macos_sources::vnode::Vnodes,
    VerifiedPolicy,
    bool,
)> {
    use super::{store, Record};
    use base::managed_policy::{revision, Disposition};
    use hbb_common::{
        anyhow::{ensure, Context},
        base64::{engine::general_purpose::STANDARD, Engine as _},
    };
    use sha2::{Digest, Sha256};

    ensure!(
        installed(),
        "Managed Desktop policy requires an installed app"
    );
    let (watch, bytes) = store::watched_state()?;
    let policy = match bytes {
        None => VerifiedPolicy::Absent,
        Some(bytes) => {
            let record: Record =
                serde_json::from_slice(&bytes).context("Invalid Desktop policy record")?;
            let snapshot = record.verify()?;
            ensure!(
                snapshot.disposition == Disposition::Active,
                "Desktop policy is inactive"
            );
            let mut context = Sha256::new();
            context.update(b"TcDesk Desktop managed policy cursor\0");
            for binding in [
                &snapshot.catalog_sha256,
                &record.authority,
                &record.enrollment_id,
                &record.device_guid,
            ] {
                context.update((binding.len() as u64).to_be_bytes());
                context.update(binding.as_bytes());
            }
            for base64 in [&record.public_key, &record.device_public_key] {
                let key: [u8; 32] = STANDARD
                    .decode(base64)?
                    .try_into()
                    .ok()
                    .context("Invalid policy key binding")?;
                context.update(key);
            }
            let enrollment = uuid::Uuid::parse_str(&record.local_enrollment)?;
            context.update(enrollment.as_bytes());
            let payload = Sha256::digest(STANDARD.decode(&record.snapshot.payload)?).into();
            let cursor = Cursor {
                context: context.finalize().into(),
                revision: revision(&snapshot.revision)?,
                payload,
            };
            let denials = Denials::from_snapshot(Some(&snapshot));
            VerifiedPolicy::Active {
                cursor,
                rules: Box::new(snapshot),
                denials,
            }
        }
    };
    let named = watch.confirm_names()?;
    Ok((watch, policy, named))
}

#[cfg(test)]
impl VerifiedPolicy {
    pub(crate) fn active_for_test(rules: Snapshot, revision: u64, payload: u8) -> Self {
        let denials = Denials::from_snapshot(Some(&rules));
        Self::Active {
            cursor: Cursor {
                context: [7; 32],
                revision,
                payload: [payload; 32],
            },
            rules: Box::new(rules),
            denials,
        }
    }
}
