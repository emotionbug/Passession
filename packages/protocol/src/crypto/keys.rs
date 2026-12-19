use base64::{Engine, engine::general_purpose::STANDARD};
use curve25519_dalek::montgomery::MontgomeryPoint;
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use super::CryptoError;

/// Stable Curve25519 identity. Secret bytes are never included in Debug output,
/// are preserved verbatim for disk compatibility, and are wiped on drop.
pub struct KeyPair {
    public: [u8; 32],
    secret: Zeroizing<[u8; 32]>,
}

impl KeyPair {
    pub fn generate() -> Result<Self, CryptoError> {
        let mut secret = Zeroizing::new([0; 32]);
        getrandom::fill(secret.as_mut()).map_err(|_| CryptoError::RandomUnavailable)?;
        Ok(Self::from_secret_bytes(secret))
    }

    /// Deterministic import, also useful for cross-language fixtures.
    pub fn from_secret(mut secret: [u8; 32]) -> Self {
        let key = Self::from_secret_bytes(Zeroizing::new(secret));
        secret.zeroize();
        key
    }

    fn from_secret_bytes(secret: Zeroizing<[u8; 32]>) -> Self {
        let public = MontgomeryPoint::mul_base_clamped(*secret).to_bytes();
        Self { public, secret }
    }

    pub fn from_base64(public: &str, secret: &str) -> Result<Self, CryptoError> {
        let public = import_public_key(public)?;
        let key = Self::from_secret_bytes(import_secret_key(secret)?);
        if !bool::from(key.public.ct_eq(&public)) {
            return Err(CryptoError::KeyPairMismatch);
        }
        Ok(key)
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.public
    }

    pub fn export_public_key(&self) -> String {
        export_public_key(&self.public)
    }

    /// Caller owns the exported secret and must keep it out of logs. The returned
    /// string zeroizes on drop; persisted daemon-keypair.json uses these exact bytes.
    pub fn export_secret_key(&self) -> Zeroizing<String> {
        Zeroizing::new(STANDARD.encode(self.secret.as_ref()))
    }

    pub(crate) fn dh(&self, public: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
        dh(&self.secret, public)
    }
}

impl std::fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyPair")
            .field("public", &self.export_public_key())
            .finish_non_exhaustive()
    }
}

pub fn export_public_key(public: &[u8; 32]) -> String {
    STANDARD.encode(public)
}

pub fn import_public_key(text: &str) -> Result<[u8; 32], CryptoError> {
    // A 32-byte canonical standard-base64 key is always exactly 44 characters.
    // Fixed output storage prevents attacker-controlled key strings allocating.
    if text.len() != 44 {
        return Err(CryptoError::InvalidKeyLength);
    }
    let mut bytes = [0; 33];
    let length = STANDARD
        .decode_slice(text, &mut bytes)
        .map_err(|_| CryptoError::InvalidBase64)?;
    if length != 32 {
        return Err(CryptoError::InvalidKeyLength);
    }
    let mut key = [0; 32];
    key.copy_from_slice(&bytes[..32]);
    Ok(key)
}

pub fn import_secret_key(text: &str) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    if text.len() != 44 {
        return Err(CryptoError::InvalidKeyLength);
    }
    let mut bytes = Zeroizing::new([0; 33]);
    let length = STANDARD
        .decode_slice(text, bytes.as_mut())
        .map_err(|_| CryptoError::InvalidBase64)?;
    if length != 32 {
        return Err(CryptoError::InvalidKeyLength);
    }
    let mut key = Zeroizing::new([0; 32]);
    key.copy_from_slice(&bytes[..32]);
    Ok(key)
}

pub(crate) fn dh(secret: &[u8; 32], public: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    let shared = Zeroizing::new(MontgomeryPoint(*public).mul_clamped(*secret).to_bytes());
    if bool::from(shared.as_ref().ct_eq(&[0u8; 32])) {
        return Err(CryptoError::InvalidPublicKey);
    }
    Ok(shared)
}
