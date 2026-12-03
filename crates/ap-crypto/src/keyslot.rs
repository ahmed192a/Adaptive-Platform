//! Key storage provider: named key slots with an algorithm and a usage policy.
//!
//! Persistent slots are stored as `<slot>.key` files through [`ap_per::FileStorage`]. Each file is
//! the key sealed with ChaCha20-Poly1305 under the provider's wrapping key, with the slot name and
//! the full prototype as associated data. A file that was modified, copied to another slot or
//! loaded under a changed policy therefore fails to open and the slot reports
//! [`SlotState::Corrupted`].

use std::collections::BTreeMap;
use std::path::Path;

use ap_per::{FileStorage, PerError};

use crate::curve25519::{Ed25519Keypair, ed25519_verify, x25519_agree, x25519_public};
use crate::mac::{HmacSha256, pbkdf2_sha256};
use crate::p256::EcdsaPrivateKey;
use crate::{CryptoError, SecretBytes, chacha, rng};

/// Algorithm of the key held by a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algorithm {
    /// Ed25519 signing key (32-byte seed).
    Ed25519,
    /// X25519 key-agreement key.
    X25519,
    /// ChaCha20-Poly1305 symmetric key.
    ChaCha20Poly1305,
    /// HMAC-SHA-256 key (32 bytes).
    HmacSha256,
    /// ECDSA P-256 signing key (32-byte scalar).
    EcdsaP256,
    /// AES-256-GCM symmetric key.
    Aes256Gcm,
}

impl Algorithm {
    fn tag(self) -> u8 {
        match self {
            Self::Ed25519 => 1,
            Self::X25519 => 2,
            Self::ChaCha20Poly1305 => 3,
            Self::HmacSha256 => 4,
            Self::EcdsaP256 => 5,
            Self::Aes256Gcm => 6,
        }
    }
}

/// Operations a key may be used for (a bit set).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage(u8);

impl Usage {
    /// Create signatures.
    pub const SIGN: Self = Self(1);
    /// Verify signatures.
    pub const VERIFY: Self = Self(2);
    /// Encrypt.
    pub const ENCRYPT: Self = Self(4);
    /// Decrypt.
    pub const DECRYPT: Self = Self(8);
    /// Derive shared secrets.
    pub const AGREE: Self = Self(16);
    /// Compute and check MACs.
    pub const MAC: Self = Self(32);

    /// Whether every bit of `other` is allowed.
    #[must_use]
    pub fn allows(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for Usage {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// The policy of a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotPrototype {
    /// Algorithm of the key.
    pub algorithm: Algorithm,
    /// Allowed operations.
    pub usage: Usage,
    /// Whether the key may be exported.
    pub exportable: bool,
    /// Whether the key is written to storage.
    pub persistent: bool,
}

impl SlotPrototype {
    fn bytes(self) -> [u8; 4] {
        [
            self.algorithm.tag(),
            self.usage.0,
            u8::from(self.exportable),
            u8::from(self.persistent),
        ]
    }
}

/// State of a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    /// No key.
    Empty,
    /// Holds a key.
    Loaded,
    /// The persisted key failed its integrity check.
    Corrupted,
}

#[derive(Debug)]
struct Slot {
    proto: SlotPrototype,
    key: Option<SecretBytes>,
    corrupted: bool,
}

/// Manages key slots.
#[derive(Debug)]
pub struct KeyStorageProvider {
    storage: Option<FileStorage>,
    wrapping_key: SecretBytes,
    slots: BTreeMap<String, Slot>,
}

const AAD_PREFIX: &[u8] = b"ap-keyslot-v1\0";

/// Derives a wrapping key from a passphrase (PBKDF2-HMAC-SHA-256, 100 000 rounds).
pub fn wrapping_key_from_passphrase(
    passphrase: &str,
    salt: &[u8],
) -> Result<[u8; 32], CryptoError> {
    let mut key = [0u8; 32];
    pbkdf2_sha256(passphrase.as_bytes(), salt, 100_000, &mut key)?;
    Ok(key)
}

impl KeyStorageProvider {
    /// A provider whose persistent slots live in `dir`, wrapped under `wrapping_key`.
    pub fn open(dir: impl AsRef<Path>, wrapping_key: [u8; 32]) -> Result<Self, CryptoError> {
        let storage = FileStorage::open(dir.as_ref(), 1 << 20)?;
        Ok(Self {
            storage: Some(storage),
            wrapping_key: SecretBytes::new(wrapping_key.to_vec()),
            slots: BTreeMap::new(),
        })
    }

    /// A provider without storage; persistent slots behave like volatile ones.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            storage: None,
            wrapping_key: SecretBytes::new(vec![0; 32]),
            slots: BTreeMap::new(),
        }
    }

    fn wrap_key(&self) -> [u8; 32] {
        let mut k = [0u8; 32];
        k.copy_from_slice(self.wrapping_key.expose());
        k
    }

    fn aad(name: &str, proto: SlotPrototype) -> Vec<u8> {
        let mut aad = AAD_PREFIX.to_vec();
        aad.extend_from_slice(name.as_bytes());
        aad.push(0);
        aad.extend_from_slice(&proto.bytes());
        aad
    }

    fn file_name(name: &str) -> String {
        format!("{name}.key")
    }

    /// Defines (or redefines) a slot and loads its persisted key, if any.
    pub fn define_slot(
        &mut self,
        name: &str,
        proto: SlotPrototype,
    ) -> Result<SlotState, CryptoError> {
        let mut slot = Slot {
            proto,
            key: None,
            corrupted: false,
        };
        if let (true, Some(storage)) = (proto.persistent, &self.storage) {
            match storage.read(&Self::file_name(name)) {
                Ok(blob) => match self.unwrap_blob(name, proto, &blob) {
                    Ok(key) => slot.key = Some(key),
                    Err(_) => slot.corrupted = true,
                },
                Err(PerError::NotFound(_)) => {}
                Err(e) => return Err(e.into()),
            }
        }
        let state = Self::state_of(&slot);
        self.slots.insert(name.to_owned(), slot);
        Ok(state)
    }

    fn unwrap_blob(
        &self,
        name: &str,
        proto: SlotPrototype,
        blob: &[u8],
    ) -> Result<SecretBytes, CryptoError> {
        let (nonce, sealed) = blob
            .split_first_chunk::<{ chacha::NONCE_LEN }>()
            .ok_or(CryptoError::AuthenticationFailed)?;
        chacha::open(&self.wrap_key(), nonce, &Self::aad(name, proto), sealed).map(SecretBytes::new)
    }

    fn state_of(slot: &Slot) -> SlotState {
        match (&slot.key, slot.corrupted) {
            (_, true) => SlotState::Corrupted,
            (Some(_), false) => SlotState::Loaded,
            (None, false) => SlotState::Empty,
        }
    }

    /// State of slot `name`.
    pub fn state(&self, name: &str) -> Result<SlotState, CryptoError> {
        self.slots
            .get(name)
            .map(Self::state_of)
            .ok_or_else(|| CryptoError::UnknownSlot(name.into()))
    }

    /// Names of all defined slots.
    pub fn slot_names(&self) -> impl Iterator<Item = &str> {
        self.slots.keys().map(String::as_str)
    }

    /// The prototype of slot `name`.
    pub fn prototype(&self, name: &str) -> Result<SlotPrototype, CryptoError> {
        self.slots
            .get(name)
            .map(|s| s.proto)
            .ok_or_else(|| CryptoError::UnknownSlot(name.into()))
    }

    fn store(&mut self, name: &str, key: SecretBytes) -> Result<(), CryptoError> {
        let proto = self.prototype(name)?;
        if let (true, Some(storage)) = (proto.persistent, &self.storage) {
            let nonce = rng::array::<{ chacha::NONCE_LEN }>()?;
            let mut blob = nonce.to_vec();
            blob.extend_from_slice(&chacha::seal(
                &self.wrap_key(),
                &nonce,
                &Self::aad(name, proto),
                key.expose(),
            ));
            storage.write(&Self::file_name(name), &blob)?;
        }
        let slot = self
            .slots
            .get_mut(name)
            .ok_or_else(|| CryptoError::UnknownSlot(name.into()))?;
        slot.key = Some(key);
        slot.corrupted = false;
        Ok(())
    }

    /// Generates a fresh key in slot `name`, replacing any previous key.
    pub fn generate(&mut self, name: &str) -> Result<(), CryptoError> {
        let key = match self.prototype(name)?.algorithm {
            Algorithm::EcdsaP256 => EcdsaPrivateKey::generate()?.to_bytes(),
            _ => rng::array::<32>()?,
        };
        self.store(name, SecretBytes::new(key.to_vec()))
    }

    /// Imports `key` (32 bytes for every supported algorithm) into slot `name`.
    pub fn import(&mut self, name: &str, key: &[u8]) -> Result<(), CryptoError> {
        let algorithm = self.prototype(name)?.algorithm;
        let key: [u8; 32] = key.try_into().map_err(|_| CryptoError::InvalidKey)?;
        if algorithm == Algorithm::EcdsaP256 {
            EcdsaPrivateKey::from_bytes(&key)?;
        }
        self.store(name, SecretBytes::new(key.to_vec()))
    }

    /// Exports the key of slot `name`, if its prototype allows it.
    pub fn export(&self, name: &str) -> Result<SecretBytes, CryptoError> {
        let (slot, key) = self.loaded(name)?;
        if !slot.proto.exportable {
            return Err(CryptoError::NotExportable);
        }
        Ok(key.clone())
    }

    /// Removes the key from slot `name` and from storage.
    pub fn clear(&mut self, name: &str) -> Result<(), CryptoError> {
        let slot = self
            .slots
            .get_mut(name)
            .ok_or_else(|| CryptoError::UnknownSlot(name.into()))?;
        slot.key = None;
        slot.corrupted = false;
        if let (true, Some(storage)) = (slot.proto.persistent, &self.storage) {
            match storage.delete(&Self::file_name(name)) {
                Ok(()) | Err(PerError::NotFound(_)) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn loaded(&self, name: &str) -> Result<(&Slot, &SecretBytes), CryptoError> {
        let slot = self
            .slots
            .get(name)
            .ok_or_else(|| CryptoError::UnknownSlot(name.into()))?;
        if slot.corrupted {
            return Err(CryptoError::SlotCorrupted(name.into()));
        }
        let key = slot.key.as_ref().ok_or(CryptoError::EmptySlot)?;
        Ok((slot, key))
    }

    fn key_for(
        &self,
        name: &str,
        algorithm: Algorithm,
        usage: Usage,
    ) -> Result<[u8; 32], CryptoError> {
        let (alg, key) = self.key_any(name, &[algorithm], usage)?;
        debug_assert_eq!(alg, algorithm);
        Ok(key)
    }

    /// The key of a slot whose algorithm is one of `allowed`, checked against `usage`.
    fn key_any(
        &self,
        name: &str,
        allowed: &[Algorithm],
        usage: Usage,
    ) -> Result<(Algorithm, [u8; 32]), CryptoError> {
        let (slot, key) = self.loaded(name)?;
        if !allowed.contains(&slot.proto.algorithm) {
            return Err(CryptoError::Unsupported);
        }
        if !slot.proto.usage.allows(usage) {
            return Err(CryptoError::UsageViolation);
        }
        let key = key
            .expose()
            .try_into()
            .map_err(|_| CryptoError::InvalidKey)?;
        Ok((slot.proto.algorithm, key))
    }

    /// The public key of an Ed25519 or X25519 slot (32 bytes) or an ECDSA P-256 slot (65-byte
    /// uncompressed point).
    pub fn public_key(&self, name: &str) -> Result<Vec<u8>, CryptoError> {
        let (slot, key) = self.loaded(name)?;
        let seed: [u8; 32] = key
            .expose()
            .try_into()
            .map_err(|_| CryptoError::InvalidKey)?;
        match slot.proto.algorithm {
            Algorithm::Ed25519 => Ok(Ed25519Keypair::from_seed(&seed).public().to_vec()),
            Algorithm::X25519 => Ok(x25519_public(&seed).to_vec()),
            Algorithm::EcdsaP256 => Ok(EcdsaPrivateKey::from_bytes(&seed)?
                .public()
                .to_sec1()
                .to_vec()),
            _ => Err(CryptoError::Unsupported),
        }
    }

    /// Signs `msg` with an Ed25519 slot or an ECDSA P-256 slot (`r || s`, SHA-256).
    pub fn sign(&self, name: &str, msg: &[u8]) -> Result<[u8; 64], CryptoError> {
        let (alg, mut key) = self.key_any(
            name,
            &[Algorithm::Ed25519, Algorithm::EcdsaP256],
            Usage::SIGN,
        )?;
        let sig = if alg == Algorithm::EcdsaP256 {
            EcdsaPrivateKey::from_bytes(&key).map(|k| k.sign(msg))
        } else {
            Ok(Ed25519Keypair::from_seed(&key).sign(msg))
        };
        crate::zeroize(&mut key);
        sig
    }

    /// Verifies a signature with the slot's public key.
    pub fn verify(&self, name: &str, msg: &[u8], sig: &[u8; 64]) -> Result<(), CryptoError> {
        let (alg, mut key) = self.key_any(
            name,
            &[Algorithm::Ed25519, Algorithm::EcdsaP256],
            Usage::VERIFY,
        )?;
        let result = if alg == Algorithm::EcdsaP256 {
            EcdsaPrivateKey::from_bytes(&key).and_then(|k| k.public().verify(msg, sig))
        } else {
            ed25519_verify(&Ed25519Keypair::from_seed(&key).public(), msg, sig)
        };
        crate::zeroize(&mut key);
        result
    }

    /// Encrypts with a ChaCha20-Poly1305 or AES-256-GCM slot; returns `nonce || ciphertext || tag`.
    pub fn encrypt(
        &self,
        name: &str,
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let (alg, mut key) = self.key_any(
            name,
            &[Algorithm::ChaCha20Poly1305, Algorithm::Aes256Gcm],
            Usage::ENCRYPT,
        )?;
        let nonce = rng::array::<12>()?;
        let mut out = nonce.to_vec();
        let sealed = if alg == Algorithm::Aes256Gcm {
            crate::aes::gcm_seal(&key, &nonce, aad, plaintext)
        } else {
            Ok(chacha::seal(&key, &nonce, aad, plaintext))
        };
        crate::zeroize(&mut key);
        out.extend_from_slice(&sealed?);
        Ok(out)
    }

    /// Decrypts the output of [`encrypt`](Self::encrypt).
    pub fn decrypt(&self, name: &str, aad: &[u8], data: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let (alg, mut key) = self.key_any(
            name,
            &[Algorithm::ChaCha20Poly1305, Algorithm::Aes256Gcm],
            Usage::DECRYPT,
        )?;
        let (nonce, sealed) = data
            .split_first_chunk::<12>()
            .ok_or(CryptoError::AuthenticationFailed)?;
        let result = if alg == Algorithm::Aes256Gcm {
            crate::aes::gcm_open(&key, nonce, aad, sealed)
        } else {
            chacha::open(&key, nonce, aad, sealed)
        };
        crate::zeroize(&mut key);
        result
    }

    /// HMAC-SHA-256 with a MAC slot.
    pub fn mac(&self, name: &str, data: &[u8]) -> Result<[u8; 32], CryptoError> {
        let mut key = self.key_for(name, Algorithm::HmacSha256, Usage::MAC)?;
        let mut m = HmacSha256::new(&key);
        m.update(data);
        crate::zeroize(&mut key);
        Ok(m.finalize())
    }

    /// X25519 shared secret with `peer_public`.
    pub fn agree(&self, name: &str, peer_public: &[u8; 32]) -> Result<SecretBytes, CryptoError> {
        let mut key = self.key_for(name, Algorithm::X25519, Usage::AGREE)?;
        let shared = x25519_agree(&key, peer_public);
        crate::zeroize(&mut key);
        shared.map(|s| SecretBytes::new(s.to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const SIGNER: SlotPrototype = SlotPrototype {
        algorithm: Algorithm::Ed25519,
        usage: Usage(Usage::SIGN.0 | Usage::VERIFY.0),
        exportable: false,
        persistent: true,
    };

    fn dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ap-crypto-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn keys_persist_and_reload() {
        let d = dir("persist");
        let public = {
            let mut ksp = KeyStorageProvider::open(&d, [9; 32]).unwrap();
            assert_eq!(
                ksp.define_slot("pkg_signer", SIGNER).unwrap(),
                SlotState::Empty
            );
            ksp.generate("pkg_signer").unwrap();
            ksp.public_key("pkg_signer").unwrap()
        };
        let mut ksp = KeyStorageProvider::open(&d, [9; 32]).unwrap();
        assert_eq!(
            ksp.define_slot("pkg_signer", SIGNER).unwrap(),
            SlotState::Loaded
        );
        assert_eq!(ksp.public_key("pkg_signer").unwrap(), public);
        let sig = ksp.sign("pkg_signer", b"package").unwrap();
        ksp.verify("pkg_signer", b"package", &sig).unwrap();
        ed25519_verify(&public.clone().try_into().unwrap(), b"package", &sig).unwrap();
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn tampering_copying_and_policy_changes_are_detected() {
        let d = dir("tamper");
        let mut ksp = KeyStorageProvider::open(&d, [1; 32]).unwrap();
        ksp.define_slot("a", SIGNER).unwrap();
        ksp.define_slot("b", SIGNER).unwrap();
        ksp.generate("a").unwrap();

        // Copy a's file to b: bound to the slot name, so b is corrupted.
        fs::copy(d.join("a.key"), d.join("b.key")).unwrap();
        assert_eq!(ksp.define_slot("b", SIGNER).unwrap(), SlotState::Corrupted);
        assert_eq!(
            ksp.sign("b", b"x"),
            Err(CryptoError::SlotCorrupted("b".into()))
        );

        // Loosen the policy: bound to the prototype, so a is corrupted.
        let exportable = SlotPrototype {
            exportable: true,
            ..SIGNER
        };
        assert_eq!(
            ksp.define_slot("a", exportable).unwrap(),
            SlotState::Corrupted
        );

        // Flip a byte: corrupted.
        let mut blob = fs::read(d.join("a.key")).unwrap();
        blob[20] ^= 1;
        fs::write(d.join("a.key"), blob).unwrap();
        assert_eq!(ksp.define_slot("a", SIGNER).unwrap(), SlotState::Corrupted);

        // Wrong wrapping key: corrupted.
        ksp.generate("a").unwrap();
        let mut other = KeyStorageProvider::open(&d, [2; 32]).unwrap();
        assert_eq!(
            other.define_slot("a", SIGNER).unwrap(),
            SlotState::Corrupted
        );

        // Clearing recovers the slot.
        other.clear("a").unwrap();
        assert_eq!(other.state("a").unwrap(), SlotState::Empty);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn usage_and_export_policy_is_enforced() {
        let mut ksp = KeyStorageProvider::in_memory();
        let verify_only = SlotPrototype {
            usage: Usage::VERIFY,
            persistent: false,
            ..SIGNER
        };
        ksp.define_slot("v", verify_only).unwrap();
        ksp.generate("v").unwrap();
        assert_eq!(ksp.sign("v", b"x"), Err(CryptoError::UsageViolation));
        assert_eq!(ksp.export("v").unwrap_err(), CryptoError::NotExportable);

        let enc = SlotPrototype {
            algorithm: Algorithm::ChaCha20Poly1305,
            usage: Usage::ENCRYPT | Usage::DECRYPT,
            exportable: true,
            persistent: false,
        };
        ksp.define_slot("e", enc).unwrap();
        assert_eq!(ksp.encrypt("e", b"", b"x"), Err(CryptoError::EmptySlot));
        ksp.import("e", &[5; 32]).unwrap();
        let ct = ksp.encrypt("e", b"aad", b"hello").unwrap();
        assert_eq!(ksp.decrypt("e", b"aad", &ct).unwrap(), b"hello");
        assert!(ksp.decrypt("e", b"other", &ct).is_err());
        assert_eq!(ksp.export("e").unwrap().expose(), [5; 32]);
        assert_eq!(ksp.sign("e", b"x"), Err(CryptoError::Unsupported));
        assert_eq!(ksp.import("e", &[1; 16]), Err(CryptoError::InvalidKey));
        assert!(matches!(
            ksp.state("nope"),
            Err(CryptoError::UnknownSlot(_))
        ));
    }

    #[test]
    fn mac_and_key_agreement() {
        let mut ksp = KeyStorageProvider::in_memory();
        let mac = SlotPrototype {
            algorithm: Algorithm::HmacSha256,
            usage: Usage::MAC,
            exportable: false,
            persistent: false,
        };
        ksp.define_slot("m", mac).unwrap();
        ksp.import("m", &[3; 32]).unwrap();
        assert_eq!(
            ksp.mac("m", b"data").unwrap(),
            crate::mac::hmac_sha256(&[3; 32], b"data")
        );

        let dh = SlotPrototype {
            algorithm: Algorithm::X25519,
            usage: Usage::AGREE,
            ..mac
        };
        ksp.define_slot("alice", dh).unwrap();
        ksp.define_slot("bob", dh).unwrap();
        ksp.generate("alice").unwrap();
        ksp.generate("bob").unwrap();
        let ab = ksp
            .agree("alice", &ksp.public_key("bob").unwrap().try_into().unwrap())
            .unwrap();
        let ba = ksp
            .agree("bob", &ksp.public_key("alice").unwrap().try_into().unwrap())
            .unwrap();
        assert_eq!(ab, ba);
    }

    #[test]
    fn ecdsa_and_aes_gcm_slots() {
        let mut ksp = KeyStorageProvider::in_memory();
        let ecdsa = SlotPrototype {
            algorithm: Algorithm::EcdsaP256,
            usage: Usage::SIGN | Usage::VERIFY,
            exportable: false,
            persistent: false,
        };
        ksp.define_slot("ecu_identity", ecdsa).unwrap();
        ksp.generate("ecu_identity").unwrap();
        let public =
            crate::p256::EcdsaPublicKey::from_sec1(&ksp.public_key("ecu_identity").unwrap())
                .unwrap();
        let sig = ksp.sign("ecu_identity", b"challenge").unwrap();
        public.verify(b"challenge", &sig).unwrap();
        ksp.verify("ecu_identity", b"challenge", &sig).unwrap();
        assert_eq!(
            ksp.import("ecu_identity", &[0xff; 32]),
            Err(CryptoError::InvalidKey),
            "scalar >= n"
        );

        let gcm = SlotPrototype {
            algorithm: Algorithm::Aes256Gcm,
            usage: Usage::ENCRYPT | Usage::DECRYPT,
            ..ecdsa
        };
        ksp.define_slot("storage_key", gcm).unwrap();
        ksp.generate("storage_key").unwrap();
        let ct = ksp
            .encrypt("storage_key", b"per", b"odometer=12345")
            .unwrap();
        assert_eq!(
            ksp.decrypt("storage_key", b"per", &ct).unwrap(),
            b"odometer=12345"
        );
        assert!(ksp.decrypt("storage_key", b"other", &ct).is_err());
        assert_eq!(ksp.mac("storage_key", b"x"), Err(CryptoError::Unsupported));
    }

    #[test]
    fn passphrase_wrapping_key_is_deterministic() {
        let a = wrapping_key_from_passphrase("hunter2", b"salt").unwrap();
        assert_eq!(a, wrapping_key_from_passphrase("hunter2", b"salt").unwrap());
        assert_ne!(a, wrapping_key_from_passphrase("hunter3", b"salt").unwrap());
    }
}
