//! Host management has its own storage and signed, host-bound orders.
use nkeys::KeyPair;
use serde::{Deserialize, Serialize};
pub const DEPLOY_HISTORY_FULL: &str = "deploy history full, operator required";
pub const DEPLOY_SCHEDULE: &str = "hub-deploy";

/// A capacity stop can reconstruct its alert ID from the durable timestamp.
pub fn deploy_stop_id(since_us: i64, why: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("deploy-stop/{since_us}/{why}"));
    hex::encode(&digest[..20])
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub unit: String,
    pub host: String,
    pub version: String,
    pub prior: String,
    pub build: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    pub id: String,
    #[serde(flatten)]
    pub operation: Operation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedOrder {
    pub order: Order,
    #[serde(default)]
    pub signer: String,
    #[serde(default)]
    pub signature: String,
}

/// Bootstrap supplies disjoint public key lists. Install also covers rollback.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HostKeys {
    pub install: Vec<String>,
    pub restart: Vec<String>,
}

impl Order {
    fn bytes(&self) -> Vec<u8> {
        serde_json::to_vec(&("hgl-ai/host/v1", "req.deploy.roll", self))
            .expect("serializable order")
    }

    pub fn sign(self, key: &KeyPair) -> Result<SignedOrder, String> {
        let signature = hex::encode(key.sign(&self.bytes()).map_err(|e| e.to_string())?);
        Ok(SignedOrder {
            order: self,
            signer: key.public_key(),
            signature,
        })
    }
}

impl SignedOrder {
    pub fn verify(&self, host: &str, keys: &HostKeys) -> Result<(), &'static str> {
        if self.order.operation.host != host {
            return Err("wrong order subject");
        }
        if !keys.install.contains(&self.signer) || keys.restart.contains(&self.signer) {
            return Err("signer not authorized for verb");
        }
        if self.signature.bytes().any(|c| c.is_ascii_uppercase()) {
            return Err("bad signature");
        }
        let key = KeyPair::from_public_key(&self.signer).map_err(|_| "bad public key")?;
        let signature = hex::decode(&self.signature).map_err(|_| "bad signature")?;
        if !self.signer.starts_with('U') || key.verify(&self.order.bytes(), &signature).is_err() {
            return Err("bad signature");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployState {
    #[default]
    Idle,
    Building,
    Checking,
    Installing,
    Verifying,
    RollingBack,
    Restoring,
    Broken,
}

/// One unit on one host. Stage start is in Unix microseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployRecord {
    pub installed: Option<String>,
    pub last_round: String,
    pub state: DeployState,
    pub work: Option<String>,
    pub prior: Option<String>,
    pub failed: std::collections::BTreeMap<String, String>,
    pub seconds: std::collections::BTreeMap<String, u64>,
    pub since_us: i64,
    /// Alert ID. An attempted change uses its commit. A stop before work
    /// uses a separate digest and records the cause in reason.
    pub pending: Option<String>,
    /// Alert attempts without retained proof. Never automatically resend.
    #[serde(default)]
    pub unconfirmed: std::collections::BTreeSet<String>,
    pub reason: Option<String>,
}

impl DeployState {
    pub fn stage(self) -> Option<&'static str> {
        Some(match self {
            Self::Idle | Self::Broken => return None,
            Self::Building => "build",
            Self::Checking => "check",
            Self::Installing => "install",
            Self::Verifying => "verify",
            Self::RollingBack => "rollback",
            Self::Restoring => "verify_previous",
        })
    }
}
