//! The channel's OpenPGP key: signs RPM headers, `repomd.xml` and the export manifest.
//!
//! One RSA key per channel. It is read from its file, or made on the first
//! start and written there with mode 0600. RSA, because every rpm a consumer
//! may run (Fedora, EL8 and later) verifies it.

use std::path::Path;

use anyhow::{Context, Result};
use pgp::composed::{
    ArmorOptions, Deserializable, KeyType, SecretKeyParamsBuilder, SignedPublicKey,
    SignedSecretKey, StandaloneSignature,
};
use pgp::crypto::hash::HashAlgorithm;
use pgp::crypto::public_key::PublicKeyAlgorithm;
use pgp::packet::{SignatureConfig, SignatureType, Subpacket, SubpacketData};
use pgp::types::{PublicKeyTrait, SecretKeyTrait};

pub struct ChannelKey {
    secret: SignedSecretKey,
    public_armored: String,
    fingerprint: String,
}

impl ChannelKey {
    /// Read the key at `path`, or make one of `bits` there.
    pub fn load_or_generate(path: &Path, channel: &str, bits: u32) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(armored) => Self::from_armored(&armored)
                .with_context(|| format!("channel key {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!("No key for channel '{channel}': making one ({bits} bits) at {}", path.display());
                let secret = generate(channel, bits)?;
                write_private(path, &secret.to_armored_string(ArmorOptions::default())?)?;
                Self::from_secret(secret)
            }
            Err(e) => Err(e).with_context(|| format!("reading channel key {}", path.display())),
        }
    }

    pub fn from_armored(armored: &str) -> Result<Self> {
        let (secret, _) = SignedSecretKey::from_string(armored).context("not an armored OpenPGP secret key")?;
        secret.verify().context("the key's own signatures do not verify")?;
        Self::from_secret(secret)
    }

    fn from_secret(secret: SignedSecretKey) -> Result<Self> {
        anyhow::ensure!(
            secret.primary_key.algorithm() == PublicKeyAlgorithm::RSA,
            "a channel key must be RSA"
        );
        // The same self-signatures as the secret key's, so the published key is
        // byte for byte the same after every restart.
        let public = SignedPublicKey::new(
            secret.primary_key.public_key(),
            secret.details.clone(),
            secret.public_subkeys.clone(),
        );
        let key = Self {
            public_armored: public.to_armored_string(ArmorOptions::default())?,
            fingerprint: hex::encode(secret.primary_key.fingerprint().as_bytes()),
            secret,
        };
        let probe = key
            .sign_detached(b"stormstar")
            .context("the key cannot sign (is it protected by a passphrase?)")?;
        verify_detached(&key.public_armored, &probe, b"stormstar").context("the key's signature does not verify")?;
        Ok(key)
    }

    /// The public key, as dnf's `gpgkey=` wants it.
    pub fn public_armored(&self) -> &str {
        &self.public_armored
    }

    /// Lowercase hex, 40 digits.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Replace an RPM's signature with this channel's.
    pub fn sign_rpm(&self, package: &mut rpm::Package) -> Result<()> {
        let signer = rpm::signature::pgp::Signer::new(self.secret.clone())?;
        package.sign(signer)?;
        Ok(())
    }

    /// An armored detached signature over `data`.
    pub fn sign_detached(&self, data: &[u8]) -> Result<String> {
        let mut config = SignatureConfig::v4(
            SignatureType::Binary,
            PublicKeyAlgorithm::RSA,
            HashAlgorithm::SHA2_256,
        );
        config.hashed_subpackets = vec![
            Subpacket::regular(SubpacketData::IssuerFingerprint(self.secret.primary_key.fingerprint())),
            Subpacket::critical(SubpacketData::SignatureCreationTime(
                chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp(), 0)
                    .context("clock out of range")?,
            )),
        ];
        config.unhashed_subpackets =
            vec![Subpacket::regular(SubpacketData::Issuer(self.secret.primary_key.key_id()))];
        let signature = config.sign(&self.secret, String::new, data)?;
        Ok(StandaloneSignature::new(signature).to_armored_string(ArmorOptions::default())?)
    }
}

/// Check a detached signature made by `sign_detached`.
pub fn verify_detached(public_armored: &str, signature_armored: &str, data: &[u8]) -> Result<()> {
    let (key, _) = SignedPublicKey::from_string(public_armored)?;
    let (signature, _) = StandaloneSignature::from_string(signature_armored)?;
    signature.verify(&key, data)?;
    Ok(())
}

fn generate(channel: &str, bits: u32) -> Result<SignedSecretKey> {
    let params = SecretKeyParamsBuilder::default()
        .key_type(KeyType::Rsa(bits))
        .can_certify(true)
        .can_sign(true)
        .primary_user_id(format!("StormStar channel {channel}"))
        .build()
        .map_err(|e| anyhow::anyhow!("key parameters: {e}"))?;
    let key = params.generate(rand::thread_rng())?;
    Ok(key.sign(rand::thread_rng(), String::new)?)
}

/// Write a secret: mode 0600 from the moment it exists, never over another file.
fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(())
}
