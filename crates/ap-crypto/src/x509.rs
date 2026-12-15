//! X.509 certificates (RFC 5280): DER and PEM parsing and chain validation.
//!
//! Supported keys and signatures: RSA (`sha256WithRSAEncryption`), ECDSA P-256
//! (`ecdsa-with-SHA256`) and Ed25519. Validation checks signatures, validity periods, issuer and
//! subject name chaining, `basicConstraints` (CA flag and path length), `keyUsage.keyCertSign` for
//! issuers, and rejects unknown critical extensions. Revocation (CRL, OCSP) is not checked.

use crate::CryptoError;
use crate::curve25519::ed25519_verify;
use crate::p256::EcdsaPublicKey;
use crate::rsa::RsaPublicKey;

fn err(why: &str) -> CryptoError {
    CryptoError::Certificate(why.to_owned())
}

/// One DER element.
#[derive(Debug, Clone, Copy)]
struct Tlv<'a> {
    tag: u8,
    content: &'a [u8],
    raw: &'a [u8],
}

/// A cursor over DER elements.
struct Der<'a>(&'a [u8]);

impl<'a> Der<'a> {
    fn next(&mut self) -> Result<Tlv<'a>, CryptoError> {
        let bad = || err("malformed DER");
        let (&tag, rest) = self.0.split_first().ok_or_else(bad)?;
        if tag & 0x1f == 0x1f {
            return Err(err("multi-byte DER tags are not supported"));
        }
        let (&first, rest) = rest.split_first().ok_or_else(bad)?;
        let (len, rest) = if first < 0x80 {
            (usize::from(first), rest)
        } else {
            let n = usize::from(first & 0x7f);
            if n == 0 || n > 4 {
                return Err(bad());
            }
            let (bytes, rest) = rest.split_at_checked(n).ok_or_else(bad)?;
            if bytes.first() == Some(&0) {
                return Err(bad()); // not minimal
            }
            let len = bytes
                .iter()
                .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
            if len < 0x80 {
                return Err(bad()); // short lengths must use the short form
            }
            (len, rest)
        };
        let (content, rest) = rest.split_at_checked(len).ok_or_else(bad)?;
        let header = self.0.len() - rest.len() - len;
        let raw = self.0.get(..header + len).ok_or_else(bad)?;
        self.0 = rest;
        Ok(Tlv { tag, content, raw })
    }

    fn expect(&mut self, tag: u8) -> Result<Tlv<'a>, CryptoError> {
        let t = self.next()?;
        if t.tag == tag {
            Ok(t)
        } else {
            Err(err("unexpected DER element"))
        }
    }

    fn peek_tag(&self) -> Option<u8> {
        self.0.first().copied()
    }

    fn done(&self) -> Result<(), CryptoError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(err("trailing DER data"))
        }
    }
}

const SEQUENCE: u8 = 0x30;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;
const OID: u8 = 0x06;
const BOOLEAN: u8 = 0x01;

const OID_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const OID_RSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];
const OID_CN: &[u8] = &[0x55, 0x04, 0x03];
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
const OID_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f];
/// Non-critical extensions this parser knows and ignores safely (SKI, AKI, SAN, EKU).
const KNOWN: [&[u8]; 4] = [
    &[0x55, 0x1d, 0x0e],
    &[0x55, 0x1d, 0x23],
    &[0x55, 0x1d, 0x11],
    &[0x55, 0x1d, 0x25],
];

/// A subject public key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicKey {
    /// RSA.
    Rsa(RsaPublicKey),
    /// ECDSA on P-256.
    EcdsaP256(EcdsaPublicKey),
    /// Ed25519.
    Ed25519([u8; 32]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SigAlg {
    RsaSha256,
    EcdsaSha256,
    Ed25519,
}

fn ecdsa_signature_from_der(der: &[u8]) -> Result<[u8; 64], CryptoError> {
    let mut outer = Der(der);
    let seq = outer.expect(SEQUENCE)?;
    outer.done()?;
    let mut d = Der(seq.content);
    let mut out = [0u8; 64];
    for half in out.chunks_exact_mut(32) {
        let int = d.expect(INTEGER)?.content;
        let trimmed = match int {
            [0, rest @ ..] => rest,
            all => all,
        };
        if trimmed.len() > 32 {
            return Err(err("ECDSA signature integer too large"));
        }
        if let Some(dst) = half.get_mut(32 - trimmed.len()..) {
            dst.copy_from_slice(trimmed);
        }
    }
    d.done()?;
    Ok(out)
}

impl PublicKey {
    fn verify(&self, alg: SigAlg, msg: &[u8], sig: &[u8]) -> Result<(), CryptoError> {
        match (self, alg) {
            (Self::Rsa(k), SigAlg::RsaSha256) => k.verify_pkcs1v15(msg, sig),
            (Self::EcdsaP256(k), SigAlg::EcdsaSha256) => {
                k.verify(msg, &ecdsa_signature_from_der(sig)?)
            }
            (Self::Ed25519(k), SigAlg::Ed25519) => ed25519_verify(
                k,
                msg,
                sig.try_into().map_err(|_| CryptoError::InvalidSignature)?,
            ),
            _ => Err(err("signature algorithm does not match the issuer key")),
        }
    }

    fn parse(spki: &[u8]) -> Result<Self, CryptoError> {
        let mut d = Der(spki);
        let mut alg = Der(d.expect(SEQUENCE)?.content);
        let oid = alg.expect(OID)?.content;
        let bits = d.expect(BIT_STRING)?.content;
        d.done()?;
        let [0, key @ ..] = bits else {
            return Err(err("public key bit string has unused bits"));
        };
        match oid {
            OID_RSA => {
                let mut seq = Der(key);
                let mut k = Der(seq.expect(SEQUENCE)?.content);
                let n = k.expect(INTEGER)?.content;
                let e = k.expect(INTEGER)?.content;
                Ok(Self::Rsa(RsaPublicKey::new(n, e)?))
            }
            OID_EC_PUBLIC_KEY => {
                if alg.expect(OID)?.content != OID_P256 {
                    return Err(err("only the P-256 curve is supported"));
                }
                Ok(Self::EcdsaP256(EcdsaPublicKey::from_sec1(key)?))
            }
            OID_ED25519 => Ok(Self::Ed25519(
                key.try_into().map_err(|_| CryptoError::InvalidKey)?,
            )),
            _ => Err(err("unsupported public key algorithm")),
        }
    }
}

fn sig_alg(alg_seq: &[u8]) -> Result<SigAlg, CryptoError> {
    match Der(alg_seq).expect(OID)?.content {
        OID_RSA_SHA256 => Ok(SigAlg::RsaSha256),
        OID_ECDSA_SHA256 => Ok(SigAlg::EcdsaSha256),
        OID_ED25519 => Ok(SigAlg::Ed25519),
        _ => Err(err("unsupported signature algorithm")),
    }
}

fn common_name(name: &[u8]) -> Option<String> {
    let mut rdns = Der(name);
    while let Ok(set) = rdns.next() {
        let mut attrs = Der(set.content);
        while let Ok(attr) = attrs.next() {
            let mut a = Der(attr.content);
            if a.expect(OID).ok()?.content == OID_CN {
                return std::str::from_utf8(a.next().ok()?.content)
                    .ok()
                    .map(str::to_owned);
            }
        }
    }
    None
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_time(t: Tlv<'_>) -> Result<i64, CryptoError> {
    let s = std::str::from_utf8(t.content).map_err(|_| err("bad time"))?;
    let digits = s.strip_suffix('Z').ok_or_else(|| err("time must be UTC"))?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(err("bad time"));
    }
    let num = |r: std::ops::Range<usize>| -> Result<i64, CryptoError> {
        digits
            .get(r)
            .and_then(|x| x.parse().ok())
            .ok_or_else(|| err("bad time"))
    };
    let (year, rest) = match (t.tag, digits.len()) {
        (0x17, 12) => {
            let yy = num(0..2)?;
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, 2)
        }
        (0x18, 14) => (num(0..4)?, 4),
        _ => return Err(err("bad time")),
    };
    let (mo, d, h, mi, sec) = (
        num(rest..rest + 2)?,
        num(rest + 2..rest + 4)?,
        num(rest + 4..rest + 6)?,
        num(rest + 6..rest + 8)?,
        num(rest + 8..rest + 10)?,
    );
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return Err(err("bad time"));
    }
    Ok(days_from_civil(year, mo, d) * 86_400 + h * 3600 + mi * 60 + sec)
}

/// A parsed certificate.
#[derive(Debug, Clone)]
pub struct Certificate {
    raw: Vec<u8>,
    tbs: Vec<u8>,
    sig_alg: SigAlg,
    signature: Vec<u8>,
    issuer: Vec<u8>,
    subject: Vec<u8>,
    /// Serial number (big-endian).
    pub serial: Vec<u8>,
    /// Common name of the subject.
    pub subject_cn: Option<String>,
    /// Common name of the issuer.
    pub issuer_cn: Option<String>,
    /// Start of validity, Unix seconds.
    pub not_before: i64,
    /// End of validity, Unix seconds.
    pub not_after: i64,
    /// The subject's key.
    pub public_key: PublicKey,
    /// `basicConstraints.cA`.
    pub is_ca: bool,
    /// `basicConstraints.pathLenConstraint`.
    pub path_len: Option<u32>,
    /// `keyUsage.keyCertSign`, if a key usage extension is present.
    pub key_cert_sign: Option<bool>,
}

impl Certificate {
    /// Parses one DER certificate.
    pub fn from_der(der: &[u8]) -> Result<Self, CryptoError> {
        let mut top = Der(der);
        let cert = top.expect(SEQUENCE)?;
        top.done()?;
        let mut c = Der(cert.content);
        let tbs = c.expect(SEQUENCE)?;
        let outer_alg = sig_alg(c.expect(SEQUENCE)?.content)?;
        let signature = match c.expect(BIT_STRING)?.content {
            [0, sig @ ..] => sig.to_vec(),
            _ => return Err(err("signature bit string has unused bits")),
        };
        c.done()?;

        let mut t = Der(tbs.content);
        if t.peek_tag() == Some(0xa0) {
            let mut v = Der(t.next()?.content);
            if v.expect(INTEGER)?.content != [2] {
                return Err(err("only X.509 v3 is supported"));
            }
        }
        let serial = t.expect(INTEGER)?.content.to_vec();
        if sig_alg(t.expect(SEQUENCE)?.content)? != outer_alg {
            return Err(err("signature algorithms disagree"));
        }
        let issuer = t.expect(SEQUENCE)?;
        let mut validity = Der(t.expect(SEQUENCE)?.content);
        let not_before = parse_time(validity.next()?)?;
        let not_after = parse_time(validity.next()?)?;
        validity.done()?;
        let subject = t.expect(SEQUENCE)?;
        let public_key = PublicKey::parse(t.expect(SEQUENCE)?.content)?;
        let (mut is_ca, mut path_len, mut key_cert_sign) = (false, None, None);
        while let Some(tag) = t.peek_tag() {
            let field = t.next()?;
            if tag != 0xa3 {
                continue; // issuer/subject unique ids
            }
            let mut exts = Der(Der(field.content).expect(SEQUENCE)?.content);
            while exts.peek_tag().is_some() {
                let mut e = Der(exts.expect(SEQUENCE)?.content);
                let oid = e.expect(OID)?.content;
                let critical = if e.peek_tag() == Some(BOOLEAN) {
                    e.next()?.content == [0xff]
                } else {
                    false
                };
                let value = e.expect(OCTET_STRING)?.content;
                match oid {
                    OID_BASIC_CONSTRAINTS => {
                        let mut bc = Der(Der(value).expect(SEQUENCE)?.content);
                        if bc.peek_tag() == Some(BOOLEAN) {
                            is_ca = bc.next()?.content == [0xff];
                        }
                        if bc.peek_tag() == Some(INTEGER) {
                            let n = bc.next()?.content;
                            if n.len() > 4 {
                                return Err(err("path length too large"));
                            }
                            path_len = Some(n.iter().fold(0u32, |a, &b| (a << 8) | u32::from(b)));
                        }
                    }
                    OID_KEY_USAGE => {
                        let bits = Der(value).expect(BIT_STRING)?.content;
                        key_cert_sign = Some(bits.get(1).is_some_and(|b| b & 0x04 != 0));
                    }
                    other if critical && !KNOWN.contains(&other) => {
                        return Err(err("unknown critical extension"));
                    }
                    _ => {}
                }
            }
        }
        Ok(Self {
            raw: der.to_vec(),
            tbs: tbs.raw.to_vec(),
            sig_alg: outer_alg,
            signature,
            issuer: issuer.raw.to_vec(),
            subject: subject.raw.to_vec(),
            serial,
            subject_cn: common_name(subject.content),
            issuer_cn: common_name(issuer.content),
            not_before,
            not_after,
            public_key,
            is_ca,
            path_len,
            key_cert_sign,
        })
    }

    /// Parses every `CERTIFICATE` block of a PEM text.
    pub fn from_pem(pem: &str) -> Result<Vec<Self>, CryptoError> {
        let mut out = Vec::new();
        let mut body: Option<String> = None;
        for line in pem.lines().map(str::trim) {
            match (line, &mut body) {
                ("-----BEGIN CERTIFICATE-----", None) => body = Some(String::new()),
                ("-----END CERTIFICATE-----", Some(b)) => {
                    out.push(Self::from_der(
                        &base64_decode(b).ok_or_else(|| err("bad base64"))?,
                    )?);
                    body = None;
                }
                (l, Some(b)) => b.push_str(l),
                _ => {}
            }
        }
        if out.is_empty() {
            Err(err("no certificate in PEM"))
        } else {
            Ok(out)
        }
    }

    /// The DER encoding.
    #[must_use]
    pub fn to_der(&self) -> &[u8] {
        &self.raw
    }

    /// Checks that `issuer_key` signed this certificate.
    pub fn verify_signed_by(&self, issuer_key: &PublicKey) -> Result<(), CryptoError> {
        issuer_key.verify(self.sig_alg, &self.tbs, &self.signature)
    }

    fn valid_at(&self, now: i64) -> bool {
        (self.not_before..=self.not_after).contains(&now)
    }

    fn can_issue(&self, below: usize) -> bool {
        self.is_ca
            && self.key_cert_sign != Some(false)
            && self
                .path_len
                .is_none_or(|n| usize::try_from(n).is_ok_and(|n| below <= n))
    }
}

/// Builds and checks a path from `leaf` through `intermediates` to one of `roots` at time `now`
/// (Unix seconds). Returns the subject names along the path, leaf first.
pub fn verify_chain(
    leaf: &Certificate,
    intermediates: &[Certificate],
    roots: &[Certificate],
    now: i64,
) -> Result<Vec<String>, CryptoError> {
    let name = |c: &Certificate| c.subject_cn.clone().unwrap_or_else(|| "(no CN)".into());
    if !leaf.valid_at(now) {
        return Err(err("leaf certificate is outside its validity period"));
    }
    let mut path = vec![name(leaf)];
    let mut current = leaf;
    // Number of intermediate CAs between the current certificate and the leaf.
    for below in 0..8 {
        let issued = |ca: &&Certificate| {
            ca.subject == current.issuer && current.verify_signed_by(&ca.public_key).is_ok()
        };
        if let Some(root) = roots.iter().find(issued) {
            if !root.valid_at(now) || !root.can_issue(below) {
                return Err(err("trust anchor may not issue this chain"));
            }
            path.push(name(root));
            return Ok(path);
        }
        let ca = intermediates
            .iter()
            .find(issued)
            .ok_or_else(|| err("no issuer found for a certificate in the chain"))?;
        if !ca.valid_at(now) || !ca.can_issue(below) {
            return Err(err("an intermediate CA may not issue this chain"));
        }
        path.push(name(ca));
        current = ca;
    }
    Err(err("chain too long"))
}

/// Decodes standard Base64 (with or without padding); `None` on invalid input.
#[must_use]
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace()) {
        if c == b'=' {
            break;
        }
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((acc >> bits) & 0xff).ok()?);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_and_dates() {
        assert_eq!(
            base64_decode("aGVsbG8gd29ybGQ="),
            Some(b"hello world".to_vec())
        );
        assert_eq!(base64_decode("aGk"), Some(b"hi".to_vec()));
        assert_eq!(base64_decode("a$b"), None);
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2026, 1, 1) * 86_400, 1_767_225_600);
        let utc = Tlv {
            tag: 0x17,
            content: b"260601000000Z",
            raw: &[],
        };
        assert_eq!(parse_time(utc).unwrap(), 1_780_272_000);
        let generalized = Tlv {
            tag: 0x18,
            content: b"20491231235959Z",
            raw: &[],
        };
        assert_eq!(
            parse_time(generalized).unwrap(),
            days_from_civil(2049, 12, 31) * 86_400 + 86_399
        );
        assert!(
            parse_time(Tlv {
                tag: 0x17,
                content: b"261301000000Z",
                raw: &[]
            })
            .is_err()
        );
    }

    #[test]
    fn der_lengths_are_strict() {
        assert!(
            Der(&[0x30, 0x81, 0x05, 0, 0, 0, 0, 0]).next().is_err(),
            "long form for a short length"
        );
        assert!(Der(&[0x30, 0x80]).next().is_err(), "indefinite length");
        assert!(Der(&[0x30, 0x05, 0, 0]).next().is_err(), "truncated");
        assert!(Der(&[0x30, 0x02, 0, 0]).next().is_ok());
    }
}
