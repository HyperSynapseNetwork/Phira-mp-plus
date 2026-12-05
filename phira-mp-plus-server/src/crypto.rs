//! Symmetric node MAC for the plugin crypto host API.
//!
//! This is **not** a public-key signature scheme. The key is derived from
//! HSN_SECRET_KEY at startup, the secret never leaves the host process, and
//! `public_key` is only a SHA-256 fingerprint of the MAC key so plugins can
//! identify *which* node produced a tag. Anyone who learns the fingerprint
//! still cannot forge a tag, and tags can only be verified by a holder of the
//! same secret (i.e. this node).
//!
//! HMAC-SHA256 is implemented using pure sha2 (no external hmac crate)
//! to avoid adding a direct dependency.

use sha2::{Digest, Sha256};

/// Compute SHA-256 HMAC using the nested construction:
/// HMAC(K, m) = H((K' ⊕ opad) || H((K' ⊕ ipad) || m))
fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    const BLOCK_SIZE: usize = 64;
    let mut k = key.to_vec();
    if k.len() > BLOCK_SIZE {
        let mut hasher = Sha256::new();
        hasher.update(&k);
        k = hasher.finalize().to_vec();
    }
    k.resize(BLOCK_SIZE, 0);

    let mut ipad = vec![0x36u8; BLOCK_SIZE];
    let mut opad = vec![0x5cu8; BLOCK_SIZE];
    for i in 0..k.len() {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }

    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(inner_hash);
    outer.finalize().to_vec()
}

/// Node MAC key with a non-secret fingerprint.
///
/// Name kept for API compatibility; the primitive is symmetric HMAC-SHA256,
/// not an asymmetric signature.
pub struct NodeKey {
    /// Derived MAC key (32 bytes), never exposed.
    signing_key: Vec<u8>,
    /// Fingerprint (SHA-256) of the MAC key. Not a verification key.
    pub public_key: Vec<u8>,
}

impl NodeKey {
    /// Derive a node key from the server's secret key.
    pub fn from_secret(secret: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"pmp-node-key-v1");
        hasher.update(secret);
        let signing_key = hasher.finalize().to_vec();

        let public_key = {
            let mut h = Sha256::new();
            h.update(&signing_key);
            h.finalize().to_vec()
        };

        Self {
            signing_key,
            public_key,
        }
    }

    /// Produce the node's HMAC-SHA256 tag for `payload`.
    pub fn sign(&self, payload: &[u8]) -> Vec<u8> {
        hmac_sha256(&self.signing_key, payload)
    }

    /// Verify a tag that this node produced. Only the node holds the MAC key,
    /// so this is the only verification path that can succeed.
    pub fn verify_node_mac(&self, payload: &[u8], signature: &[u8]) -> bool {
        constant_time_eq(&hmac_sha256(&self.signing_key, payload), signature)
    }

    /// Verify a tag against a known symmetric key. `key` must be the actual
    /// MAC key, not a fingerprint (`public_key` cannot verify anything).
    /// Kept for callers that share an HMAC key out of band.
    pub fn verify(key: &[u8], payload: &[u8], signature: &[u8]) -> bool {
        constant_time_eq(&hmac_sha256(key, payload), signature)
    }
}

/// Constant-time byte comparison to prevent timing attacks.
fn constant_time_eq(expected: &[u8], actual: &[u8]) -> bool {
    expected.len() == actual.len()
        && expected
            .iter()
            .zip(actual)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

/// Compute SHA-256 hash.
pub fn sha256(data: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_mac_roundtrip_and_tamper_detection() {
        let key = NodeKey::from_secret(b"test-secret-key-32-bytes-long!!");
        let payload = b"hello world";
        let tag = key.sign(payload);
        assert!(key.verify_node_mac(payload, &tag));
        assert!(!key.verify_node_mac(b"tampered", &tag));
        // The public fingerprint is not a verification key.
        assert!(!NodeKey::verify(&key.public_key, payload, &tag));
    }

    #[test]
    fn sha256_produces_32_bytes() {
        let hash = sha256(b"test data");
        assert_eq!(hash.len(), 32);
    }

    #[test]
    fn node_key_is_deterministic() {
        let a = NodeKey::from_secret(b"same-secret");
        let b = NodeKey::from_secret(b"same-secret");
        assert_eq!(a.public_key, b.public_key);
    }

    #[test]
    fn hmac_differs_from_plain_sha256() {
        let key = b"a-key";
        let data = b"some data";
        let h = hmac_sha256(key, data);
        let plain = {
            let mut hasher = Sha256::new();
            hasher.update(data);
            hasher.finalize().to_vec()
        };
        assert_ne!(h, plain, "HMAC should differ from plain hash");
    }
}
