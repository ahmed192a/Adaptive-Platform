//! The software package format.
//!
//! ```text
//! "APKG" | format (1) | manifest length (u32) | manifest JSON
//!        | file count (u32) | { name length (u16) | name | data length (u32) | data }*
//!        | Ed25519 signature (64) over every preceding byte
//! ```
//!
//! All integers are big endian. The manifest is a JSON object with `name`, `version`
//! (`major.minor.patch`) and the `function_groups` to switch off while the package is installed.

use std::fmt;
use std::str::FromStr;

use ap_core::json::Json;
use ap_crypto::curve25519::ed25519_verify;

use crate::UcmError;

const MAGIC: &[u8; 4] = b"APKG";
const FORMAT: u8 = 1;
const SIG_LEN: usize = 64;
/// Largest package accepted.
pub const MAX_PACKAGE: usize = 256 * 1024 * 1024;
const MAX_MANIFEST: usize = 64 * 1024;
const MAX_FILES: usize = 1024;

/// A `major.minor.patch` version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Version {
    /// Incompatible changes.
    pub major: u32,
    /// Compatible additions.
    pub minor: u32,
    /// Fixes.
    pub patch: u32,
}

impl Version {
    /// Builds a version.
    #[must_use]
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }
}

impl FromStr for Version {
    type Err = UcmError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || UcmError::InvalidPackage(format!("invalid version `{s}`"));
        let mut it = s.split('.').map(|p| p.parse::<u32>().map_err(|_| bad()));
        let v = Self::new(
            it.next().ok_or_else(bad)??,
            it.next().ok_or_else(bad)??,
            it.next().ok_or_else(bad)??,
        );
        if it.next().is_some() {
            Err(bad())
        } else {
            Ok(v)
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// What a package installs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageManifest {
    /// Software cluster name (`[A-Za-z0-9_-]+`).
    pub name: String,
    /// Version of the cluster in the package.
    pub version: Version,
    /// Function groups to switch off while installing.
    pub function_groups: Vec<String>,
}

/// Cluster and file names: 1 to 128 of `[A-Za-z0-9_.-]`, not starting with a dot.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

impl PackageManifest {
    fn to_json(&self) -> String {
        Json::object([
            ("name", Json::from(self.name.as_str())),
            ("version", Json::from(self.version.to_string())),
            ("function_groups", Json::from(self.function_groups.clone())),
        ])
        .to_string()
    }

    fn from_json(text: &str) -> Result<Self, UcmError> {
        let bad = |why: &str| UcmError::InvalidPackage(why.to_owned());
        let j = Json::parse(text).map_err(|e| UcmError::InvalidPackage(e.to_string()))?;
        let name = j
            .get("name")
            .and_then(Json::as_str)
            .ok_or_else(|| bad("manifest has no name"))?;
        if !valid_name(name) {
            return Err(bad("invalid cluster name"));
        }
        let version = j
            .get("version")
            .and_then(Json::as_str)
            .ok_or_else(|| bad("manifest has no version"))?;
        let function_groups = match j.get("function_groups") {
            None => Vec::new(),
            Some(v) => v
                .as_array()
                .ok_or_else(|| bad("function_groups must be an array"))?
                .iter()
                .map(|g| {
                    g.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| bad("function group must be a string"))
                })
                .collect::<Result<_, _>>()?,
        };
        Ok(Self {
            name: name.to_owned(),
            version: version.parse()?,
            function_groups,
        })
    }
}

/// A software package: a manifest and the files to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftwarePackage {
    /// The manifest.
    pub manifest: PackageManifest,
    /// Files, by name.
    pub files: Vec<(String, Vec<u8>)>,
}

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], UcmError> {
        let (h, t) = self
            .0
            .split_at_checked(n)
            .ok_or_else(|| UcmError::InvalidPackage("truncated".into()))?;
        self.0 = t;
        Ok(h)
    }
    fn u16(&mut self) -> Result<usize, UcmError> {
        let b: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| UcmError::InvalidPackage("truncated".into()))?;
        Ok(usize::from(u16::from_be_bytes(b)))
    }
    fn u32(&mut self) -> Result<usize, UcmError> {
        let b: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| UcmError::InvalidPackage("truncated".into()))?;
        usize::try_from(u32::from_be_bytes(b))
            .map_err(|_| UcmError::InvalidPackage("length".into()))
    }
}

impl SoftwarePackage {
    /// Serializes and signs the package with `sign`, which returns an Ed25519 signature.
    pub fn build(&self, sign: impl FnOnce(&[u8]) -> [u8; 64]) -> Result<Vec<u8>, UcmError> {
        let too_big = || UcmError::InvalidPackage("package too large".into());
        let manifest = self.manifest.to_json();
        let mut out = MAGIC.to_vec();
        out.push(FORMAT);
        out.extend_from_slice(
            &u32::try_from(manifest.len())
                .map_err(|_| too_big())?
                .to_be_bytes(),
        );
        out.extend_from_slice(manifest.as_bytes());
        out.extend_from_slice(
            &u32::try_from(self.files.len())
                .map_err(|_| too_big())?
                .to_be_bytes(),
        );
        for (name, data) in &self.files {
            if !valid_name(name) {
                return Err(UcmError::InvalidPackage(format!(
                    "invalid file name `{name}`"
                )));
            }
            out.extend_from_slice(
                &u16::try_from(name.len())
                    .map_err(|_| too_big())?
                    .to_be_bytes(),
            );
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(
                &u32::try_from(data.len())
                    .map_err(|_| too_big())?
                    .to_be_bytes(),
            );
            out.extend_from_slice(data);
        }
        if out.len() + SIG_LEN > MAX_PACKAGE {
            return Err(too_big());
        }
        let sig = sign(&out);
        out.extend_from_slice(&sig);
        Ok(out)
    }

    /// Parses a package without checking its signature (for inspection tools and indexes).
    pub fn parse_unverified(bytes: &[u8]) -> Result<Self, UcmError> {
        Ok(Self::split(bytes)?.0)
    }

    /// Parses a package and checks that one of `trusted` public keys signed it.
    pub fn parse_verified(bytes: &[u8], trusted: &[[u8; 32]]) -> Result<Self, UcmError> {
        let (pkg, signed, sig) = Self::split(bytes)?;
        if trusted
            .iter()
            .any(|k| ed25519_verify(k, signed, &sig).is_ok())
        {
            Ok(pkg)
        } else {
            Err(UcmError::AuthenticationFailed)
        }
    }

    fn split(bytes: &[u8]) -> Result<(Self, &[u8], [u8; 64]), UcmError> {
        let bad = |why: &str| UcmError::InvalidPackage(why.to_owned());
        if bytes.len() > MAX_PACKAGE {
            return Err(bad("package too large"));
        }
        let (signed, sig) = bytes
            .split_at_checked(
                bytes
                    .len()
                    .checked_sub(SIG_LEN)
                    .ok_or_else(|| bad("truncated"))?,
            )
            .ok_or_else(|| bad("truncated"))?;
        let sig: [u8; 64] = sig.try_into().map_err(|_| bad("truncated"))?;
        let mut c = Cursor(signed);
        if c.take(4)? != MAGIC {
            return Err(bad("not a software package"));
        }
        if c.take(1)? != [FORMAT] {
            return Err(bad("unsupported package format"));
        }
        let mlen = c.u32()?;
        if mlen > MAX_MANIFEST {
            return Err(bad("manifest too large"));
        }
        let manifest =
            std::str::from_utf8(c.take(mlen)?).map_err(|_| bad("manifest is not UTF-8"))?;
        let manifest = PackageManifest::from_json(manifest)?;
        let count = c.u32()?;
        if count > MAX_FILES {
            return Err(bad("too many files"));
        }
        let mut files: Vec<(String, Vec<u8>)> = Vec::with_capacity(count);
        for _ in 0..count {
            let nlen = c.u16()?;
            let name =
                std::str::from_utf8(c.take(nlen)?).map_err(|_| bad("file name is not UTF-8"))?;
            if !valid_name(name) || files.iter().any(|(n, _)| n == name) {
                return Err(UcmError::InvalidPackage(format!(
                    "invalid or duplicate file name `{name}`"
                )));
            }
            let dlen = c.u32()?;
            files.push((name.to_owned(), c.take(dlen)?.to_vec()));
        }
        if !c.0.is_empty() {
            return Err(bad("trailing bytes"));
        }
        Ok((Self { manifest, files }, signed, sig))
    }
}

#[cfg(test)]
mod tests {
    use ap_crypto::curve25519::Ed25519Keypair;

    use super::*;

    pub(crate) fn sample(version: &str) -> SoftwarePackage {
        SoftwarePackage {
            manifest: PackageManifest {
                name: "radar_app".into(),
                version: version.parse().unwrap(),
                function_groups: vec!["FG_1".into()],
            },
            files: vec![
                ("radar_app".into(), b"#!/bin/sh\necho radar\n".to_vec()),
                ("config.json".into(), b"{}".to_vec()),
            ],
        }
    }

    #[test]
    fn versions_parse_and_order() {
        let v: Version = "1.10.2".parse().unwrap();
        assert_eq!(v, Version::new(1, 10, 2));
        assert!(Version::new(1, 10, 2) > Version::new(1, 9, 99));
        assert_eq!(v.to_string(), "1.10.2");
        for bad in ["1.2", "1.2.3.4", "a.b.c", "", "1..2"] {
            assert!(bad.parse::<Version>().is_err(), "{bad}");
        }
    }

    #[test]
    fn signed_packages_roundtrip_and_verify() {
        let key = Ed25519Keypair::from_seed(&[7; 32]);
        let other = Ed25519Keypair::from_seed(&[8; 32]);
        let bytes = sample("1.0.0").build(|m| key.sign(m)).unwrap();
        let pkg = SoftwarePackage::parse_verified(&bytes, &[other.public(), key.public()]).unwrap();
        assert_eq!(pkg, sample("1.0.0"));
        assert!(matches!(
            SoftwarePackage::parse_verified(&bytes, &[other.public()]),
            Err(UcmError::AuthenticationFailed)
        ));
        for i in [0, 5, 20, bytes.len() / 2, bytes.len() - 1] {
            let mut bad = bytes.clone();
            bad[i] ^= 1;
            assert!(
                SoftwarePackage::parse_verified(&bad, &[key.public()]).is_err(),
                "flip at {i}"
            );
        }
    }

    #[test]
    fn malformed_packages_are_rejected_without_panicking() {
        let key = Ed25519Keypair::from_seed(&[7; 32]);
        let bytes = sample("1.0.0").build(|m| key.sign(m)).unwrap();
        for n in 0..bytes.len() {
            assert!(
                SoftwarePackage::parse_unverified(&bytes[..n]).is_err(),
                "len {n}"
            );
        }
        let mut evil = sample("1.0.0");
        evil.files.push(("../../etc/passwd".into(), vec![]));
        assert!(evil.build(|m| key.sign(m)).is_err());
        let mut x = 0x1357_9BDF_2468_ACE0u64;
        for _ in 0..2000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut b = bytes.clone();
            let i = usize::try_from(x % b.len() as u64).unwrap();
            b[i] = x.to_le_bytes()[1];
            let _ = SoftwarePackage::parse_unverified(&b);
        }
    }
}
