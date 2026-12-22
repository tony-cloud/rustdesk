use super::{api, now, Saved, Selection, ACCOUNT, CLIENT, EXPIRED};
use crate::remembered::{self, random_nonce, storage, Signed};
use hbb_common::{
    anyhow::{ensure, Context},
    base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine},
    config::Config,
    sodiumoxide::crypto::sign,
    tokio::task::spawn_blocking,
    ResultType,
};
use serde_derive::{Deserialize, Serialize};
use serde_json::{json, Value};

const DOMAIN: &[u8] = b"TcDesk/remember/v2/local-forget-reference\0";
const REPLACED: &str = "This connection has been replaced";

// Only this profile can issue a reference. It contains neither a login proof
// nor a revocation request the server accepts.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reference {
    destination: String,
    management_id: String,
    slot: String,
    peer_id: String,
    peer_guid: Option<String>,
    authority: Option<String>,
}

impl From<&Saved> for Reference {
    fn from(saved: &Saved) -> Self {
        let host = &saved.target.offer;
        Self {
            destination: saved.destination.into(),
            management_id: saved.management_id.clone(),
            slot: saved.target.slot.clone(),
            peer_id: host.peer_id.clone(),
            peer_guid: host.peer_guid.clone(),
            authority: host.authority.clone(),
        }
    }
}

impl Reference {
    fn encode(&self, key: &sign::SecretKey) -> ResultType<String> {
        let signed = remembered::sign(DOMAIN, self, key)?;
        Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&signed)?))
    }

    fn parse(text: &str, peer: &str, destination: &str, key: &sign::PublicKey) -> ResultType<Self> {
        ensure!(text.len() <= 65536, "Invalid forget reference");
        let signed = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(text)?)?;
        let reference: Self = remembered::verify(DOMAIN, &signed, key)?;
        ensure!(
            reference.peer_id == peer && reference.label() == destination,
            "The forget reference belongs to a different host or destination"
        );
        Ok(reference)
    }

    fn label(&self) -> &str {
        if self.destination == CLIENT {
            "device"
        } else {
            ACCOUNT
        }
    }

    fn remove_local(&self) -> ResultType<Option<Signed>> {
        let Some(record) = storage::load(&self.slot)? else {
            let pending = storage::pending(&self.slot)?.context("The device token is missing")?;
            let claims: Value = remembered::parse(&remembered::payload(&pending)?)?;
            ensure!(claims["management_id"] == self.management_id, REPLACED);
            return Ok(Some(pending));
        };
        ensure!(record.management_id == self.management_id, REPLACED);
        let pending = if let Some(authority) = &self.authority {
            let signed = remembered::sign(
                b"TcDesk/remember/v2/forget\0",
                &json!({
                    "authority": authority, "peer_guid": self.peer_guid,
                    "management_id": self.management_id, "nonce": random_nonce()?, "issued_at": now()?,
                }),
                &record.secret_key,
            )?;
            storage::save_pending(&self.slot, &signed)?;
            Some(signed)
        } else {
            None
        };
        storage::forget(&self.slot)?;
        Ok(pending)
    }

    pub(super) async fn revoke(self) -> ResultType<bool> {
        if self.destination == ACCOUNT {
            let token = api::current_account()?.context(EXPIRED)?;
            let authority = self.authority.as_deref().context("Missing account server")?;
            api::forget_account(authority, &token, &self.management_id).await?;
            return Ok(true);
        }
        ensure!(self.destination == CLIENT, "Unknown remember destination");
        let slot = self.slot.clone();
        let authority = self.authority.clone();
        let Some(signed) = spawn_blocking(move || self.remove_local()).await?? else {
            return Ok(true);
        };
        let origin = authority.as_deref().context("Missing account server")?;
        flush(origin, slot, signed).await
    }
}

pub(super) async fn flush(origin: &str, slot: String, signed: Signed) -> ResultType<bool> {
    // The server stops accepting queued requests after the token's maximum lifetime.
    let claims: Value = remembered::parse(&remembered::payload(&signed)?)?;
    let issued_at = claims["issued_at"].as_i64().context("Invalid pending revocation")?;
    if now()? <= issued_at.saturating_add(30 * 86400)
        && api::forget_client(origin, &signed).await.is_err()
    {
        return Ok(false);
    }
    spawn_blocking(move || -> ResultType<()> {
        if storage::pending(&slot)?.as_ref() == Some(&signed) {
            storage::clear_pending(&slot)?;
        }
        Ok(())
    }).await??;
    Ok(true)
}

impl Selection {
    pub(crate) fn print_reference(&self) -> ResultType<()> {
        if let Some(saved) = &self.saved {
            let reference = Reference::from(saved);
            let key = sign::SecretKey::from_slice(&Config::get_key_pair().0)
                .context("Invalid registration key")?;
            eprintln!(
                "Forget reference ({} on {}, {}): {}",
                saved.target.mode, reference.peer_id, reference.label(), reference.encode(&key)?
            );
        }
        Ok(())
    }
}

pub(crate) async fn cli(peer: &str, destination: &str, text: &str) -> ResultType<u8> {
    let key = sign::PublicKey::from_slice(&Config::get_key_pair().1)
        .context("Invalid registration key")?;
    let reference = Reference::parse(text, peer, destination, &key)
        .context("Check the forget reference, host ID, destination and CLI profile")?;
    if reference.revoke().await? {
        eprintln!("Forgot the {destination} connection for {peer}");
        Ok(0)
    } else {
        eprintln!("Removed the device token. Remote revocation is pending. Retry this command when online.");
        Ok(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forget_reference_selects_only_the_original_profile_peer_and_destination() {
        remembered::crypto().unwrap();
        let (key, secret) = sign::gen_keypair();
        let reference = Reference {
            destination: CLIENT.into(),
            management_id: "8bdcd6d1-b413-4772-a725-1b96af32f299".into(),
            slot: "a".repeat(64),
            peer_id: "123456789".into(),
            peer_guid: None,
            authority: None,
        };
        let text = reference.encode(&secret).unwrap();
        let selected = Reference::parse(&text, "123456789", "device", &key).unwrap();
        assert_eq!(selected.management_id, reference.management_id);
        assert_eq!(selected.slot, reference.slot);
        assert!(Reference::parse(&text, "123456789", ACCOUNT, &key).is_err());
        assert!(Reference::parse(&text, "987654321", "device", &key).is_err());
        assert!(Reference::parse(&text, "123456789", "device", &sign::gen_keypair().0).is_err());
    }
}
