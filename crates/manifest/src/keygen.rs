//! OS-CSPRNG Ed25519 curator keypair generation and secure (`0600`) keyfile persistence.

use std::fs;
use std::path::Path;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::error::ManifestError;
use crate::zbase32::format_pkarr_uri;

/// On-disk JSON representation of a curator Ed25519 keypair.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuratorKeyFile {
    pub schema_version: u32,
    pub label: String,
    pub pkarr_uri: String,
    pub ed25519_uri: String,
    pub public_key_hex: String,
    pub secret_seed_hex: String,
}

/// In-memory Ed25519 curator signing identity.
#[derive(Clone)]
pub struct CuratorKeypair {
    signing_key: SigningKey,
}

impl std::fmt::Debug for CuratorKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CuratorKeypair")
            .field("pkarr_uri", &self.pkarr_uri())
            .field("public_key_hex", &self.public_key_hex())
            .finish()
    }
}

impl CuratorKeypair {
    /// Generates a fresh Ed25519 keypair using OS cryptographic randomness (`getrandom`).
    pub fn generate() -> Result<Self, ManifestError> {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).map_err(|e| ManifestError::Rng(e.to_string()))?;
        Ok(Self::from_seed_bytes(seed))
    }

    /// Reconstructs a deterministic keypair from its 32-byte private seed.
    pub fn from_seed_bytes(seed: [u8; 32]) -> Self {
        Self {
            signing_key: SigningKey::from_bytes(&seed),
        }
    }

    /// Reconstructs a keypair from a 64-character hex private seed.
    pub fn from_seed_hex(seed_hex: &str) -> Result<Self, ManifestError> {
        let bytes = hex::decode(seed_hex.trim()).map_err(|e| {
            ManifestError::InvalidSecretKey(format!("invalid hex in secret seed: {e}"))
        })?;
        let arr: [u8; 32] = bytes.try_into().map_err(|v: Vec<u8>| {
            ManifestError::InvalidSecretKey(format!(
                "expected 32-byte Ed25519 seed, got {} bytes",
                v.len()
            ))
        })?;
        Ok(Self::from_seed_bytes(arr))
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing_key.verifying_key()
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    pub fn public_key_hex(&self) -> String {
        hex::encode(self.public_key_bytes())
    }

    pub fn ed25519_uri(&self) -> String {
        format!("ed25519:{}", self.public_key_hex())
    }

    pub fn pkarr_uri(&self) -> String {
        format_pkarr_uri(&self.public_key_bytes())
    }

    pub fn sign_bytes(&self, msg: &[u8]) -> [u8; 64] {
        let sig: Signature = self.signing_key.sign(msg);
        sig.to_bytes()
    }

    /// Saves the curator keypair JSON file with restricted owner-only permissions (`0600` on Unix).
    pub fn save_key_file(&self, path: &Path, label: impl Into<String>) -> Result<CuratorKeyFile, ManifestError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let kf = CuratorKeyFile {
            schema_version: 1,
            label: label.into(),
            pkarr_uri: self.pkarr_uri(),
            ed25519_uri: self.ed25519_uri(),
            public_key_hex: self.public_key_hex(),
            secret_seed_hex: hex::encode(self.signing_key.to_bytes()),
        };
        let bytes = serde_json::to_vec_pretty(&kf)?;
        fs::write(path, bytes)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }

        Ok(kf)
    }

    /// Loads a curator keypair from a saved JSON keyfile and verifies public key consistency.
    pub fn load_key_file(path: &Path) -> Result<(Self, CuratorKeyFile), ManifestError> {
        let raw = fs::read(path)?;
        let kf: CuratorKeyFile = serde_json::from_slice(&raw)?;
        let kp = Self::from_seed_hex(&kf.secret_seed_hex)?;
        if kp.public_key_hex() != kf.public_key_hex.to_ascii_lowercase() {
            return Err(ManifestError::InvalidSecretKey(
                "keyfile public_key_hex does not match derived public key from secret_seed_hex"
                    .into(),
            ));
        }
        Ok((kp, kf))
    }
}

/// Strictly verifies a 64-byte Ed25519 signature over `msg` (rejecting malleable or
/// small-order torsion signatures via `verify_strict`).
pub fn verify_ed25519_strict(
    pubkey_bytes: &[u8; 32],
    msg: &[u8],
    sig_bytes: &[u8; 64],
) -> Result<(), ManifestError> {
    let vk = VerifyingKey::from_bytes(pubkey_bytes).map_err(|e| {
        ManifestError::InvalidPublicKey(format!("invalid Ed25519 point: {e}"))
    })?;
    let sig = Signature::from_bytes(sig_bytes);
    vk.verify_strict(msg, &sig)
        .map_err(|e| ManifestError::InvalidSignature {
            signer: hex::encode(pubkey_bytes),
            reason: e.to_string(),
        })
}
