use hbb_common::{
    anyhow::{anyhow, ensure, Context},
    base64::{engine::general_purpose::STANDARD, Engine},
    sodiumoxide::{
        self,
        crypto::{hash::sha256, sign},
    },
    ResultType,
};
use serde_derive::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::OnceLock};

const CATALOG: &[u8] = include_bytes!("../policy/catalog-v1.json");
const PREDECESSOR_CATALOG: &[u8] = include_bytes!("../policy/catalog-v1-predecessor.json");
const PREDECESSOR_SHA256: &str = "712b950634b3f917956a40e606255de739e0d81f1de60dbe3c04d556986db2ee";
const CATALOG_23: &[u8] = include_bytes!("../policy/catalog-v1-23.json");
const CATALOG_23_SHA256: &str = "f4cc510af5471715b9767c1bd7ab9fcd4e8d9a6f8e56824643c947d64c04e9ca";
const CATALOG_33: &[u8] = include_bytes!("../policy/catalog-v1-33.json");
const CATALOG_33_SHA256: &str = "95051e0567fe1b654caeb0cdc62c9e8303ccc66772e43b56c42a1de37ac4cba1";
const CATALOG_38: &[u8] = include_bytes!("../policy/catalog-v1-38.json");
const CATALOG_38_SHA256: &str = "9a1007764213857e4b6852d4c05305c21892318630af1b42a246eaef75de4040";
const CATALOG_50: &[u8] = include_bytes!("../policy/catalog-v1-50.json");
const CATALOG_50_SHA256: &str = "e33204b23a8184b5f572b1a1b95cddc12ac5e67613dd90340afd9122bb3a3d59";
const CATALOG_54: &[u8] = include_bytes!("../policy/catalog-v1-54.json");
const CATALOG_54_SHA256: &str = "038a88189f4293b1cb58f1e8df470044a1ea7d95552062dd50a8760df28dbaef";
const CATALOG_59: &[u8] = include_bytes!("../policy/catalog-v1-59.json");
const CATALOG_59_SHA256: &str = "ea70e1e952d4740f2342a49417650b8d2f833996643fbd1ba50e0634c0707b9f";
const CATALOG_72: &[u8] = include_bytes!("../policy/catalog-v1-72.json");
const CATALOG_72_SHA256: &str = "d4beea19472a0e19ebdce4b3582f11f1d0793418283bda3cb65c4fe98e7c4f5f";
const CATALOG_136: &[u8] = include_bytes!("../policy/catalog-v1-136.json");
const CATALOG_136_SHA256: &str = "0f061cdc29e87193015456d9e5066307317728ca859b1e3c8cf67e36cf12bbd8";
const SNAPSHOT_CONTEXT: &[u8] = b"TcDesk/policy/v1/snapshot\0";
const PROOF_CONTEXT: &[u8] = b"TcDesk/policy/v1/device-proof\0";
pub const MAX_ENVELOPE_BYTES: usize = 64 * 1024;

pub fn digest(bytes: &[u8]) -> String {
    sha256::hash(bytes)
        .0
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn catalog_sha256() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| digest(CATALOG))
}

#[derive(Deserialize)]
struct CatalogEntry {
    key: String,
    classification: String,
    effect: String,
    modes: Vec<String>,
    platforms: Vec<String>,
    value_type: String,
    allowed_values: Vec<serde_json::Value>,
    numeric_range: Option<NumericRange>,
}

#[derive(Deserialize)]
struct NumericRange {
    min: i32,
    max: i32,
    scale: u32,
}

impl CatalogEntry {
    fn allows_value(&self, value: &serde_json::Value) -> bool {
        if let Some(range) = self.numeric_range.as_ref().filter(|_| self.value_type == "integer") {
            return range.scale == 1 && value.as_i64().is_some_and(|value| {
                (i64::from(range.min)..=i64::from(range.max)).contains(&value)
            });
        }
        if self.value_type == "string" && self.allowed_values.is_empty() {
            return value.as_str().is_some_and(|s| {
                s.len() <= 1024 && !s.chars().any(|c| matches!(c, '\0' | '\r' | '\n'))
            });
        }
        if self.value_type != "decimal" {
            return self.allowed_values.contains(value);
        }
        let Some((range, value)) = self.numeric_range.as_ref().zip(value.as_f64()) else {
            return false;
        };
        let scale = f64::from(range.scale);
        let units = (value * scale).round();
        value.is_finite()
            && units.is_finite()
            && units >= f64::from(range.min)
            && units <= f64::from(range.max)
            && units / scale == value
    }
}

pub fn allowed_values(key: &str) -> Option<&'static [serde_json::Value]> {
    catalog()
        .ok()?
        .iter()
        .find(|entry| entry.key == key)
        .map(|entry| entry.allowed_values.as_slice())
}

pub fn effect(key: &str) -> Option<&'static str> {
    catalog()
        .ok()?
        .iter()
        .find(|entry| entry.key == key)
        .map(|entry| entry.effect.as_str())
}

#[derive(Deserialize)]
struct Catalog {
    entries: Vec<CatalogEntry>,
}

fn parse_catalog(
    bytes: &[u8],
    cache: &'static OnceLock<Result<Catalog, serde_json::Error>>,
) -> ResultType<&'static [CatalogEntry]> {
    cache
        .get_or_init(|| serde_json::from_slice(bytes))
        .as_ref()
        .map(|c| c.entries.as_slice())
        .map_err(|_| anyhow!("invalid built-in policy catalog"))
}

fn catalog() -> ResultType<&'static [CatalogEntry]> {
    static PARSED: OnceLock<Result<Catalog, serde_json::Error>> = OnceLock::new();
    parse_catalog(CATALOG, &PARSED)
}

fn predecessor_catalog(digest: &str) -> ResultType<&'static [CatalogEntry]> {
    static PARSED_20: OnceLock<Result<Catalog, serde_json::Error>> = OnceLock::new();
    static PARSED_23: OnceLock<Result<Catalog, serde_json::Error>> = OnceLock::new();
    static PARSED_33: OnceLock<Result<Catalog, serde_json::Error>> = OnceLock::new();
    static PARSED_38: OnceLock<Result<Catalog, serde_json::Error>> = OnceLock::new();
    static PARSED_50: OnceLock<Result<Catalog, serde_json::Error>> = OnceLock::new();
    static PARSED_54: OnceLock<Result<Catalog, serde_json::Error>> = OnceLock::new();
    static PARSED_59: OnceLock<Result<Catalog, serde_json::Error>> = OnceLock::new();
    static PARSED_72: OnceLock<Result<Catalog, serde_json::Error>> = OnceLock::new();
    static PARSED_136: OnceLock<Result<Catalog, serde_json::Error>> = OnceLock::new();
    match digest {
        PREDECESSOR_SHA256 => parse_catalog(PREDECESSOR_CATALOG, &PARSED_20),
        CATALOG_23_SHA256 => parse_catalog(CATALOG_23, &PARSED_23),
        CATALOG_33_SHA256 => parse_catalog(CATALOG_33, &PARSED_33),
        CATALOG_38_SHA256 => parse_catalog(CATALOG_38, &PARSED_38),
        CATALOG_50_SHA256 => parse_catalog(CATALOG_50, &PARSED_50),
        CATALOG_54_SHA256 => parse_catalog(CATALOG_54, &PARSED_54),
        CATALOG_59_SHA256 => parse_catalog(CATALOG_59, &PARSED_59),
        CATALOG_72_SHA256 => parse_catalog(CATALOG_72, &PARSED_72),
        CATALOG_136_SHA256 => parse_catalog(CATALOG_136, &PARSED_136),
        _ => Err(anyhow!("unsupported policy catalog")),
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Signed {
    pub payload: String,
    pub signature: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveSource {
    Fixed,
    Enforced,
    Local,
    Default,
    PermissionCeiling,
    SessionDependent,
    Unsupported,
}

#[derive(Serialize)]
pub struct Proof<'a> {
    pub schema_version: u32,
    pub operation: &'a str,
    pub platform: &'a str,
    pub authority: &'a str,
    pub device_guid: &'a str,
    pub enrollment_id: Option<&'a str>,
    pub nonce: &'a str,
    pub public_key: &'a str,
    pub catalog_sha256: &'a str,
    pub applied_revision: Option<&'a str>,
    pub status: &'a str,
    pub ticket_sha256: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_sources: Option<&'a BTreeMap<String, EffectiveSource>>,
}

impl Proof<'_> {
    pub fn sign(&self, secret: &sign::SecretKey) -> ResultType<Signed> {
        Self::sign_payload(serde_json::to_vec(self)?, secret)
    }

    pub fn sign_service_sync(
        &self,
        secret: &sign::SecretKey,
        challenge: &Signed,
        authority_key: &str,
        instance_id: &str,
    ) -> ResultType<Signed> {
        #[derive(Deserialize)]
        struct Challenge {
            schema_version: u32,
            authority: String,
            operation: String,
            device_guid: String,
            enrollment_id: String,
            nonce: String,
            #[serde(default)]
            instance_tracking: bool,
        }
        let signed: Challenge = serde_json::from_slice(&verify_bytes(
            challenge,
            authority_key,
            b"TcDesk/policy/v1/challenge\0",
        )?)?;
        ensure!(
            self.operation == "sync"
                && signed.schema_version == self.schema_version
                && signed.authority == self.authority
                && signed.operation == self.operation
                && signed.device_guid == self.device_guid
                && Some(signed.enrollment_id.as_str()) == self.enrollment_id
                && signed.nonce == self.nonce,
            "challenge does not match the policy sync request"
        );
        // Older authorities reject unknown proof fields. Only a signed challenge
        // can opt into tracking, never a retry after a rejected sync.
        if signed.instance_tracking {
            self.sign_instance(secret, instance_id, None)
        } else {
            self.sign(secret)
        }
    }

    pub fn sign_instance(
        &self,
        secret: &sign::SecretKey,
        instance_id: &str,
        host: Option<serde_json::Value>,
    ) -> ResultType<Signed> {
        let mut proof = serde_json::to_value(self)?;
        proof["instance_id"] = instance_id.into();
        if let Some(host) = host {
            proof["bootstrap_host"] = host;
        }
        Self::sign_payload(serde_json::to_vec(&proof)?, secret)
    }

    pub fn sign_device_password(
        &self,
        secret: &sign::SecretKey,
        binding: serde_json::Value,
    ) -> ResultType<Signed> {
        let mut proof = serde_json::to_value(self)?;
        proof["device_password"] = binding;
        Self::sign_payload(serde_json::to_vec(&proof)?, secret)
    }

    pub fn sign_password_v2(
        &self,
        secret: &sign::SecretKey,
        binding: serde_json::Value,
    ) -> ResultType<Signed> {
        ensure!(
            self.operation == "password_v2",
            "invalid password operation"
        );
        let mut proof = serde_json::to_value(self)?;
        proof["password_v2"] = binding;
        Self::sign_payload(serde_json::to_vec(&proof)?, secret)
    }

    pub fn sign_bootstrap_host(
        &self,
        secret: &sign::SecretKey,
        binding: serde_json::Value,
    ) -> ResultType<Signed> {
        let mut proof = serde_json::to_value(self)?;
        proof["bootstrap_host"] = binding;
        Self::sign_payload(serde_json::to_vec(&proof)?, secret)
    }

    fn sign_payload(payload: Vec<u8>, secret: &sign::SecretKey) -> ResultType<Signed> {
        sodiumoxide::init().map_err(|_| anyhow!("cryptography unavailable"))?;
        let message = [PROOF_CONTEXT, &payload].concat();
        Ok(Signed {
            payload: STANDARD.encode(&payload),
            signature: STANDARD.encode(sign::sign_detached(&message, secret).to_bytes()),
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub kind: String,
    pub id: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Setting {
    pub value: serde_json::Value,
    pub scope: Scope,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Disposition {
    Active,
    Revoked,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub schema_version: u32,
    pub authority: String,
    pub device_guid: String,
    pub enrollment_id: String,
    pub revision: String,
    pub disposition: Disposition,
    pub catalog_sha256: String,
    #[serde(default)]
    pub unsupported: Vec<String>,
    #[serde(default)]
    pub restart_nonce: Option<String>,
    pub defaults: BTreeMap<String, Setting>,
    pub enforced: BTreeMap<String, Setting>,
}

pub fn revision(value: &str) -> ResultType<u64> {
    let n = value.parse::<u64>().context("invalid policy revision")?;
    ensure!(n.to_string() == value, "noncanonical policy revision");
    Ok(n)
}

fn verify_bytes(signed: &Signed, public_key: &str, context: &[u8]) -> ResultType<Vec<u8>> {
    ensure!(
        signed.payload.len() <= MAX_ENVELOPE_BYTES,
        "policy payload too large"
    );
    sodiumoxide::init().map_err(|_| anyhow!("cryptography unavailable"))?;
    let public = STANDARD.decode(public_key)?;
    let key = sign::PublicKey::from_slice(&public).context("invalid policy signing key")?;
    let signature = sign::Signature::from_bytes(&STANDARD.decode(&signed.signature)?)
        .map_err(|_| anyhow!("invalid policy signature encoding"))?;
    let payload = STANDARD.decode(&signed.payload)?;
    ensure!(
        sign::verify_detached(&signature, &[context, &payload].concat(), &key),
        "policy signature verification failed"
    );
    Ok(payload)
}

impl Signed {
    pub fn verify_branding(&self, public_key: &str) -> ResultType<Vec<u8>> {
        verify_bytes(self, public_key, b"TcDesk/policy/v1/branding\0")
    }

    pub fn verify_recovery_confirmation(&self, public_key: &str) -> ResultType<Vec<u8>> {
        verify_bytes(self, public_key, b"TcDesk/policy/v1/recover-confirmation\0")
    }

    pub fn verify_device_password(&self, public_key: &str) -> ResultType<Vec<u8>> {
        verify_bytes(self, public_key, b"TcDesk/policy/v1/device-password\0")
    }

    pub fn verify_password_v2(&self, public_key: &str) -> ResultType<Vec<u8>> {
        verify_bytes(self, public_key, b"TcDesk/policy/v2/device-password\0")
    }

    pub fn verify_snapshot(
        &self,
        public_key: &str,
        authority: &str,
        guid: &str,
        enrollment: &str,
        platform: &str,
    ) -> ResultType<Snapshot> {
        self.verify_snapshot_with(public_key, authority, guid, enrollment, platform, |_| false)
    }

    pub fn verify_stored_snapshot(
        &self,
        public_key: &str,
        authority: &str,
        guid: &str,
        enrollment: &str,
        platform: &str,
    ) -> ResultType<Snapshot> {
        self.verify_snapshot_with(public_key, authority, guid, enrollment, platform, |_| true)
    }

    pub fn verify_sync_snapshot(
        &self,
        public_key: &str,
        previous: &Snapshot,
        platform: &str,
    ) -> ResultType<Snapshot> {
        self.verify_snapshot_with(
            public_key,
            &previous.authority,
            &previous.device_guid,
            &previous.enrollment_id,
            platform,
            |snapshot| {
                snapshot.disposition == Disposition::Revoked
                    && snapshot.catalog_sha256 == previous.catalog_sha256
            },
        )
    }

    fn verify_snapshot_with(
        &self,
        public_key: &str,
        authority: &str,
        guid: &str,
        enrollment: &str,
        platform: &str,
        allow_predecessor: impl FnOnce(&Snapshot) -> bool,
    ) -> ResultType<Snapshot> {
        let payload = verify_bytes(self, public_key, SNAPSHOT_CONTEXT)?;
        let s: Snapshot = serde_json::from_slice(&payload)?;
        ensure!(s.schema_version == 1, "unsupported policy snapshot schema");
        ensure!(
            s.restart_nonce
                .as_deref()
                .map_or(true, |nonce| !nonce.is_empty() && nonce.len() <= 128),
            "invalid policy restart nonce"
        );
        let catalog = if s.catalog_sha256 == catalog_sha256() {
            catalog()?
        } else if allow_predecessor(&s) {
            predecessor_catalog(&s.catalog_sha256)?
        } else {
            return Err(anyhow!("unsupported policy catalog"));
        };
        ensure!(
            s.authority == authority && s.device_guid == guid && s.enrollment_id == enrollment,
            "policy belongs to another authority, device or enrollment"
        );
        ensure!(
            !guid.is_empty() && !enrollment.is_empty(),
            "missing policy binding"
        );
        revision(&s.revision)?;
        ensure!(
            s.disposition == Disposition::Active
                || (s.defaults.is_empty() && s.enforced.is_empty()),
            "revoked policy contains settings"
        );
        ensure!(
            s.unsupported.len() <= catalog.len()
                && s.unsupported.iter().all(|key| catalog.iter().any(
                    |entry| &entry.key == key && !entry.platforms.iter().any(|p| p == platform)
                ) && !s.defaults.contains_key(key)
                    && !s.enforced.contains_key(key)),
            "invalid excluded policy settings"
        );
        for (mode, settings) in [("default", &s.defaults), ("enforced", &s.enforced)] {
            for (key, setting) in settings {
                let valid = catalog.iter().any(|entry| {
                    entry.key == *key
                        && matches!(entry.classification.as_str(), "runtime" | "restrict-only")
                        && entry.platforms.iter().any(|p| p == platform)
                        && entry.modes.iter().any(|m| m == mode)
                        && entry.allows_value(&setting.value)
                });
                ensure!(
                    valid,
                    "unsupported policy setting {key} for {platform} in {mode}"
                );
                let scope = &setting.scope;
                ensure!(
                    match scope.kind.as_str() {
                        "global" => scope.id == "all",
                        "device" => scope.id == guid,
                        "group" | "template" => hbb_common::uuid::Uuid::parse_str(&scope.id)
                            .is_ok_and(|id| id.to_string() == scope.id),
                        _ => false,
                    },
                    "invalid policy scope for {key}"
                );
            }
        }
        Ok(s)
    }

    pub fn accept_after(
        &self,
        next: &Snapshot,
        previous: &Signed,
        current: &Snapshot,
    ) -> ResultType<()> {
        let incoming = revision(&next.revision)?;
        let prior = revision(&current.revision)?;
        ensure!(
            incoming > prior || (incoming == prior && self.payload == previous.payload),
            "stale or conflicting policy revision"
        );
        ensure!(
            current.disposition != Disposition::Revoked || next.disposition == Disposition::Revoked,
            "revoked enrollment requires local recovery"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn signed_interoperability_vectors_bind_bytes_device_and_revision() {
        let f: Value = serde_json::from_str(include_str!("../policy/wire-v1.json")).unwrap();
        let field = |name: &str| f[name].as_str().unwrap();
        let check = |name: &str, device: &str| {
            let signed: Signed = serde_json::from_value(f[name].clone()).unwrap();
            signed.verify_snapshot(
                field("policy_public_key"),
                field("authority"),
                device,
                field("enrollment_id"),
                "linux",
            )
        };
        let s = check("snapshot", field("device_guid")).unwrap();
        assert_eq!(revision(&s.revision).unwrap(), 9007199254740993);
        assert_eq!(s.enforced["enable-clipboard"].value.as_bool(), Some(false));
        assert_eq!(s.defaults["show-remote-cursor"].value.as_bool(), Some(true));
        assert_eq!(s.defaults["view-style"].value.as_str(), Some("adaptive"));
        assert_eq!(s.enforced["image-quality"].value.as_str(), Some("balanced"));
        assert_eq!(s.defaults["show-monitors-toolbar"].value, true);
        assert_eq!(s.defaults["sync-ab-tags"].value, true);
        assert_eq!(s.enforced["filter-ab-by-intersection"].value, false);
        assert_eq!(s.defaults["theme"].value, "system");
        assert_eq!(s.defaults["lang"].value, "default");
        assert_eq!(s.defaults["peer-sorting"].value, "Status");
        assert_eq!(s.defaults["relay-fallback-delay"].value, 0.3);
        assert_eq!(s.enforced["enable-tcp-punch"].value, false);
        assert_eq!(s.defaults["show-connection-ip"].value, true);
        assert_eq!(s.enforced["mask-connection-ip"].value, true);
        assert_eq!(s.enforced["show-connection-location"].value, false);
        assert_eq!(s.defaults["allow-remove-wallpaper"].value, true);
        assert_eq!(s.defaults["enable-abr"].value, false);
        assert_eq!(s.enforced["keep-awake-during-incoming-sessions"].value, false);
        assert_eq!(s.enforced["allow-auto-disconnect"].value, true);
        assert_eq!(s.enforced["auto-disconnect-timeout"].value, 7);
        assert_eq!(s.defaults["follow-remote-cursor"].value, true);
        assert_eq!(s.defaults["scroll-style"].value, "scrolledge");
        assert_eq!(s.defaults["edge-scroll-edge-thickness"].value, 20);
        assert_eq!(s.enforced["trackpad-speed"].value, 1000);
        assert_eq!(s.defaults["allow-always-software-render"].value, true);
        assert_eq!(s.defaults["use-texture-render"].value, false);
        assert_eq!(s.enforced["enable-hwcodec"].value, false);
        assert_eq!(s.defaults["allow-hide-cm"].value, true);
        assert_eq!(s.defaults["allow-hide-cm"].scope.kind, "template");
        assert_eq!(s.defaults["hide-recording-button"].value, true);
        assert_eq!(s.defaults["whitelist"].value, "10.0.0.0/8");
        assert_eq!(s.enforced["hide-stop-service"].value, true);
        assert_eq!(s.enforced["access-mode"].value, "full");
        assert_eq!(s.enforced["direct-access-port"].value, 21118);
        assert_eq!(s.enforced["temporary-password-length"].value, 8);
        assert_eq!(s.unsupported, ["main-window-always-on-top"]);
        assert!(check("tampered_snapshot", field("device_guid")).is_err());
        assert!(check("snapshot", "another-device").is_err());
        let challenge: Signed = serde_json::from_value(f["challenge"].clone()).unwrap();
        let claims: Value = serde_json::from_slice(
            &verify_bytes(
                &challenge,
                field("policy_public_key"),
                b"TcDesk/policy/v1/challenge\0",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(claims["device_guid"], field("device_guid"));
        assert_eq!(claims["expires_at"], 2000000090);
        let proof: Signed = serde_json::from_value(f["proof"].clone()).unwrap();
        let claim: Value = serde_json::from_slice(
            &verify_bytes(&proof, field("device_public_key"), PROOF_CONTEXT).unwrap(),
        )
        .unwrap();
        assert_eq!(claim["effective_sources"]["image-quality"], "unsupported");
        assert_eq!(
            claim["effective_sources"]["scroll-style"],
            "session_dependent"
        );
        assert_eq!(claim["effective_sources"]["trackpad-speed"], "enforced");
        assert_eq!(claim["effective_sources"]["enable-hwcodec"], "enforced");
        assert_eq!(claim["effective_sources"]["show-connection-ip"], "default");
        assert_eq!(claim["effective_sources"]["mask-connection-ip"], "enforced");
        assert_eq!(
            claim["effective_sources"]["show-connection-location"],
            "enforced"
        );
        assert_eq!(
            claim["effective_sources"]["one-way-clipboard-redirection"],
            "permission_ceiling",
        );
        assert_eq!(
            claim["effective_sources"]["lock-after-session-end"],
            "session_dependent",
        );
        assert_eq!(
            claim["effective_sources"]["sync-ab-with-recent-sessions"],
            "enforced",
        );
        assert!(verify_bytes(&proof, field("device_public_key"), SNAPSHOT_CONTEXT).is_err());
    }

    #[test]
    fn stored_predecessor_policy_remains_usable_until_upgrade_or_signed_revocation() {
        assert_eq!(digest(PREDECESSOR_CATALOG), PREDECESSOR_SHA256);
        assert_eq!(digest(CATALOG_23), CATALOG_23_SHA256);
        assert_eq!(digest(CATALOG_33), CATALOG_33_SHA256);
        assert_eq!(digest(CATALOG_38), CATALOG_38_SHA256);
        assert_eq!(digest(CATALOG_50), CATALOG_50_SHA256);
        assert_eq!(digest(CATALOG_54), CATALOG_54_SHA256);
        assert_eq!(digest(CATALOG_59), CATALOG_59_SHA256);
        assert_eq!(digest(CATALOG_72), CATALOG_72_SHA256);
        assert_eq!(digest(CATALOG_136), CATALOG_136_SHA256);
        let fixture: Value = serde_json::from_str(include_str!("../policy/wire-v1.json")).unwrap();
        for (name, digest) in [
            ("predecessor_snapshot", PREDECESSOR_SHA256),
            ("predecessor_23_snapshot", CATALOG_23_SHA256),
            ("predecessor_33_snapshot", CATALOG_33_SHA256),
            ("predecessor_38_snapshot", CATALOG_38_SHA256),
            ("predecessor_50_snapshot", CATALOG_50_SHA256),
            ("predecessor_54_snapshot", CATALOG_54_SHA256),
            ("predecessor_59_snapshot", CATALOG_59_SHA256),
            ("predecessor_72_snapshot", CATALOG_72_SHA256),
            ("predecessor_136_snapshot", CATALOG_136_SHA256),
        ] {
            assert_stored_policy_upgrade(&fixture, name, digest);
        }
    }

    fn assert_stored_policy_upgrade(fixture: &Value, name: &str, digest: &str) {
        let field = |name: &str| fixture[name].as_str().unwrap();
        let public_key = field("policy_public_key");
        let predecessor: Signed = serde_json::from_value(fixture[name].clone()).unwrap();
        let offline = |signed: &Signed| {
            signed.verify_stored_snapshot(
                public_key,
                field("authority"),
                field("device_guid"),
                field("enrollment_id"),
                "linux",
            )
        };
        let previous = offline(&predecessor).unwrap();
        assert_eq!(previous.catalog_sha256, digest);
        assert_eq!(previous.enforced["enable-clipboard"].value, false);
        let from_sync =
            |signed: &Signed| signed.verify_sync_snapshot(public_key, &previous, "linux");
        assert!(from_sync(&predecessor).is_err());

        let current: Signed = serde_json::from_value(fixture["snapshot"].clone()).unwrap();
        let same_revision = from_sync(&current).unwrap();
        assert!(current
            .accept_after(&same_revision, &predecessor, &previous)
            .is_err());
        let mut payload: Value =
            serde_json::from_slice(&STANDARD.decode(&current.payload).unwrap()).unwrap();
        let seed = sign::Seed(std::array::from_fn(|index| index as u8));
        let (_, secret) = sign::keypair_from_seed(&seed);
        let sign_snapshot = |value: &Value| {
            let bytes = serde_json::to_vec(value).unwrap();
            let signature = sign::sign_detached(&[SNAPSHOT_CONTEXT, &bytes].concat(), &secret);
            Signed {
                payload: STANDARD.encode(bytes),
                signature: STANDARD.encode(signature.to_bytes()),
            }
        };
        payload["revision"] = "9007199254740994".into();
        let advanced = sign_snapshot(&payload);
        let latest = from_sync(&advanced).unwrap();
        assert!(advanced
            .accept_after(&latest, &predecessor, &previous)
            .is_ok());

        payload["catalog_sha256"] = digest.into();
        assert!(offline(&sign_snapshot(&payload)).is_err());
        payload["disposition"] = "revoked".into();
        payload["defaults"] = serde_json::json!({});
        payload["enforced"] = serde_json::json!({});
        payload.as_object_mut().unwrap().remove("unsupported");
        let tombstone = if digest == CATALOG_59_SHA256 {
            serde_json::from_value(fixture["predecessor_59_revocation"].clone()).unwrap()
        } else if digest == CATALOG_72_SHA256 {
            serde_json::from_value(fixture["predecessor_72_revocation"].clone()).unwrap()
        } else if digest == CATALOG_136_SHA256 {
            serde_json::from_value(fixture["predecessor_136_revocation"].clone()).unwrap()
        } else {
            sign_snapshot(&payload)
        };
        let revoked = from_sync(&tombstone).unwrap();
        assert_eq!(revoked.revision, "9007199254740994");
        assert!(tombstone
            .accept_after(&revoked, &predecessor, &previous)
            .is_ok());
        assert!(offline(&tombstone).unwrap().disposition == Disposition::Revoked);
        assert!(tombstone
            .verify_sync_snapshot(public_key, &latest, "linux")
            .is_err());
        payload["catalog_sha256"] = "a".repeat(64).into();
        assert!(offline(&sign_snapshot(&payload)).is_err());
    }

    #[test]
    fn signed_session_restrictions_require_enforced_booleans_with_the_restrictive_value() {
        let fixture: Value = serde_json::from_str(include_str!("../policy/wire-v1.json")).unwrap();
        let field = |name: &str| fixture[name].as_str().unwrap();
        let snapshot: Signed = serde_json::from_value(fixture["snapshot"].clone()).unwrap();
        let verify = |signed: &Signed| {
            signed.verify_snapshot(
                field("policy_public_key"),
                field("authority"),
                field("device_guid"),
                field("enrollment_id"),
                "linux",
            )
        };
        let valid = verify(&snapshot).unwrap();
        let original: Value =
            serde_json::from_slice(&STANDARD.decode(&snapshot.payload).unwrap()).unwrap();
        let seed = sign::Seed(std::array::from_fn(|index| index as u8));
        let (_, secret) = sign::keypair_from_seed(&seed);
        for (key, allowed) in [
            ("allow-auto-record-incoming", false),
            ("allow-auto-record-outgoing", false),
            ("disable-audio", true),
            ("disable-clipboard", true),
            ("enable-file-copy-paste", false),
            ("lock-after-session-end", true),
            ("one-way-clipboard-redirection", true),
            ("one-way-file-transfer", true),
            ("privacy-mode", false),
            ("sync-ab-with-recent-sessions", false),
            ("sync-init-clipboard", false),
            ("terminal-persistent", false),
            ("view-only", true),
        ] {
            assert_eq!(valid.enforced[key].value, allowed);
            for (mode, value) in [
                ("defaults", Value::from(allowed)),
                ("enforced", Value::from(!allowed)),
                ("enforced", Value::from(allowed.to_string())),
            ] {
                let mut payload = original.clone();
                let mut setting = payload["enforced"]
                    .as_object_mut()
                    .unwrap()
                    .remove(key)
                    .unwrap();
                setting["value"] = value;
                payload[mode][key] = setting;
                let bytes = serde_json::to_vec(&payload).unwrap();
                let signature = sign::sign_detached(&[SNAPSHOT_CONTEXT, &bytes].concat(), &secret);
                let invalid = Signed {
                    payload: STANDARD.encode(bytes),
                    signature: STANDARD.encode(signature.to_bytes()),
                };
                assert!(
                    verify(&invalid).is_err(),
                    "{} accepted invalid {} rule",
                    key,
                    mode,
                );
            }
        }
    }

    #[test]
    fn relay_delay_catalog_accepts_only_tenths_between_point_one_and_ninety_nine_point_nine() {
        let entry = catalog()
            .unwrap()
            .iter()
            .find(|entry| entry.key == "relay-fallback-delay")
            .unwrap();
        for tenth in 1..=999 {
            let value: Value =
                serde_json::from_str(&format!("{}.{}", tenth / 10, tenth % 10)).unwrap();
            assert!(entry.allows_value(&value), "rejected {}", value);
        }
        for value in ["0", "100", "0.01", "99.91", "\"0.3\"", "null", "true"] {
            assert!(
                !entry.allows_value(&serde_json::from_str(value).unwrap()),
                "accepted {}",
                value
            );
        }
    }

    #[test]
    fn idle_disconnect_catalog_accepts_only_bounded_whole_minutes_and_restrictive_enable() {
        let catalog = catalog().unwrap();
        let lookup = |key: &str| catalog.iter().find(|entry| entry.key == key).unwrap();
        let enable = lookup("allow-auto-disconnect");
        assert_eq!(enable.modes, ["enforced"]);
        assert!(enable.allows_value(&Value::Bool(true)));
        assert!(!enable.allows_value(&Value::Bool(false)));
        let timeout = lookup("auto-disconnect-timeout");
        assert_eq!(timeout.modes, ["default", "enforced"]);
        for value in [1, 65535] {
            assert!(timeout.allows_value(&Value::from(value)));
        }
        for value in ["0", "-1", "65536", "1.0", "12.5", "\"10\"", "true"] {
            assert!(!timeout.allows_value(&serde_json::from_str(value).unwrap()));
        }
    }

    #[test]
    fn peer_navigation_catalog_accepts_only_supported_styles_and_bounded_integers() {
        let catalog = catalog().unwrap();
        let lookup = |key: &str| catalog.iter().find(|entry| entry.key == key).unwrap();
        let styles = lookup("scroll-style");
        assert_eq!(styles.modes, ["default", "enforced"]);
        assert!(styles.allows_value(&Value::from("scrollauto")));
        assert!(styles.allows_value(&Value::from("scrollbar")));
        assert!(styles.allows_value(&Value::from("scrolledge")));
        assert!(!styles.allows_value(&Value::from("adaptive")));
        for (key, min, max) in [
            ("edge-scroll-edge-thickness", 20, 150),
            ("trackpad-speed", 10, 1000),
        ] {
            let entry = lookup(key);
            assert_eq!(entry.modes, ["default", "enforced"]);
            assert!(entry.allows_value(&Value::from(min)));
            assert!(entry.allows_value(&Value::from(max)));
            assert!(!entry.allows_value(&Value::from(min - 1)));
            assert!(!entry.allows_value(&Value::from(max + 1)));
            assert!(!entry.allows_value(&Value::from(min as f64)));
        }
        assert!(lookup("touch-mode").modes.is_empty());
    }

    #[test]
    fn video_catalog_accepts_only_bounded_integers_and_supported_preferences() {
        let catalog = catalog().unwrap();
        let lookup = |key: &str| catalog.iter().find(|entry| entry.key == key).unwrap();
        for (key, min, max) in [("custom-image-quality", 10, 2000), ("custom-fps", 5, 120)] {
            let entry = lookup(key);
            assert_eq!(entry.modes, ["default", "enforced"]);
            for value in [min, max] {
                assert!(entry.allows_value(&Value::from(value)));
            }
            for value in [Value::from(min - 1), Value::from(max + 1), Value::from(min as f64)] {
                assert!(!entry.allows_value(&value));
            }
        }
        let codec = lookup("codec-preference");
        for value in ["auto", "vp8", "vp9", "av1", "h264", "h265"] {
            assert!(codec.allows_value(&Value::from(value)));
        }
        assert!(!codec.allows_value(&Value::from("VP9")));
        let i444 = lookup("i444");
        assert!(i444.allows_value(&Value::from(true)));
        assert!(i444.allows_value(&Value::from(false)));
        assert!(!i444.allows_value(&Value::from("Y")));
        assert!(!lookup("image-quality").allows_value(&Value::from("custom")));
    }

    #[test]
    fn backend_catalog_admits_only_supported_booleans_in_both_modes() {
        let entries = catalog().unwrap();
        for (key, platforms, yes, no) in [
            (
                "use-texture-render",
                &["windows", "macos", "linux"][..],
                true,
                true,
            ),
            ("enable-directx-capture", &["windows"][..], true, true),
            ("allow-d3d-render", &["windows"][..], true, true),
            ("allow-always-software-render", &["linux"][..], true, false),
            (
                "enable-hwcodec",
                &["windows", "macos", "linux"][..],
                false,
                true,
            ),
        ] {
            let entry = entries.iter().find(|entry| entry.key == key).unwrap();
            assert_eq!(entry.platforms, platforms);
            assert_eq!(entry.modes, ["default", "enforced"]);
            assert_eq!(entry.effect, "next-app-start");
            assert_eq!(entry.allows_value(&Value::Bool(true)), yes);
            assert_eq!(entry.allows_value(&Value::Bool(false)), no);
            assert!(!entry.allows_value(&Value::from("N")));
        }
    }

    #[test]
    fn signed_clears_and_revocations_cannot_be_replayed_over_a_newer_policy() {
        let f: Value = serde_json::from_str(include_str!("../policy/wire-v1.json")).unwrap();
        let field = |name: &str| f[name].as_str().unwrap();
        let signed: Signed = serde_json::from_value(f["snapshot"].clone()).unwrap();
        let original: Value =
            serde_json::from_slice(&STANDARD.decode(&signed.payload).unwrap()).unwrap();
        let verify = |s: &Signed| {
            s.verify_snapshot(
                field("policy_public_key"),
                field("authority"),
                field("device_guid"),
                field("enrollment_id"),
                "linux",
            )
        };
        let active = verify(&signed).unwrap();
        let seed = sign::Seed::from_slice(&(0u8..32).collect::<Vec<_>>()).unwrap();
        let (_, secret) = sign::keypair_from_seed(&seed);
        let sign_snapshot = |s: &Value| {
            let payload = serde_json::to_vec(s).unwrap();
            Signed {
                signature: STANDARD.encode(
                    sign::sign_detached(&[SNAPSHOT_CONTEXT, &payload].concat(), &secret).to_bytes(),
                ),
                payload: STANDARD.encode(payload),
            }
        };
        let mut clear = original.clone();
        clear["enforced"] = serde_json::json!({});
        clear["defaults"] = serde_json::json!({});
        let conflict = sign_snapshot(&clear);
        assert!(conflict
            .accept_after(&verify(&conflict).unwrap(), &signed, &active)
            .is_err());
        clear["revision"] = serde_json::json!("9007199254740994");
        let newer = sign_snapshot(&clear);
        let empty = verify(&newer).unwrap();
        assert!(newer.accept_after(&empty, &signed, &active).is_ok());
        assert!(signed.accept_after(&active, &newer, &empty).is_err());
        clear["revision"] = serde_json::json!("9007199254740995");
        clear["disposition"] = serde_json::json!("revoked");
        let tombstone = sign_snapshot(&clear);
        let revoked = verify(&tombstone).unwrap();
        assert!(tombstone.accept_after(&revoked, &newer, &empty).is_ok());
        assert!(tombstone
            .accept_after(&revoked, &tombstone, &revoked)
            .is_ok());
        clear["revision"] = serde_json::json!("9007199254740996");
        clear["disposition"] = serde_json::json!("active");
        let revived = sign_snapshot(&clear);
        assert!(revived
            .accept_after(&verify(&revived).unwrap(), &tombstone, &revoked)
            .is_err());
        let mut granted = original;
        granted["enforced"]["enable-clipboard"]["value"] = serde_json::json!(true);
        assert!(verify(&sign_snapshot(&granted)).is_err());
    }

    #[test]
    fn signed_snapshot_accepts_optional_restart_nonce_and_rejects_empty() {
        let f: Value = serde_json::from_str(include_str!("../policy/wire-v1.json")).unwrap();
        let pk = f["policy_public_key"].as_str().unwrap();
        let verify = |s: &Signed| {
            s.verify_snapshot(
                pk,
                f["authority"].as_str().unwrap(),
                f["device_guid"].as_str().unwrap(),
                f["enrollment_id"].as_str().unwrap(),
                "linux",
            )
        };
        let signed: Signed = serde_json::from_value(f["snapshot"].clone()).unwrap();
        let baseline = verify(&signed).unwrap();
        assert!(baseline.restart_nonce.is_none());

        let mut payload: Value =
            serde_json::from_slice(&STANDARD.decode(&signed.payload).unwrap()).unwrap();
        let seed = sign::Seed::from_slice(&(0u8..32).collect::<Vec<_>>()).unwrap();
        let (_, secret) = sign::keypair_from_seed(&seed);
        let sign_snapshot = |s: &Value| {
            let bytes = serde_json::to_vec(s).unwrap();
            Signed {
                signature: STANDARD.encode(
                    sign::sign_detached(&[SNAPSHOT_CONTEXT, &bytes].concat(), &secret).to_bytes(),
                ),
                payload: STANDARD.encode(bytes),
            }
        };

        payload["restart_nonce"] = serde_json::json!("restart-nonce-1");
        let with_nonce = verify(&sign_snapshot(&payload)).unwrap();
        assert_eq!(with_nonce.restart_nonce.as_deref(), Some("restart-nonce-1"));

        payload["restart_nonce"] = serde_json::json!("");
        assert!(verify(&sign_snapshot(&payload)).is_err());
    }
}
