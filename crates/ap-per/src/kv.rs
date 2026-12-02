use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::{PerError, crc32, validate_name};

const MAGIC: &[u8; 4] = b"APKV";
const VERSION: u8 = 1;

/// A value stored under a key.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// Boolean.
    Bool(bool),
    /// Signed 64-bit integer.
    I64(i64),
    /// Unsigned 64-bit integer.
    U64(u64),
    /// 64-bit float.
    F64(f64),
    /// UTF-8 text.
    Str(String),
    /// Opaque bytes.
    Bytes(Vec<u8>),
}

impl Value {
    fn encoded_len(&self) -> usize {
        1 + match self {
            Self::Bool(_) => 1,
            Self::I64(_) | Self::U64(_) | Self::F64(_) => 8,
            Self::Str(s) => 4 + s.len(),
            Self::Bytes(b) => 4 + b.len(),
        }
    }
}

/// Cursor over a byte slice that never panics: every read returns `None` past the end.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }
    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.array::<1>()?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }
    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }
    fn len_prefixed(&mut self) -> Option<&'a [u8]> {
        let n = usize::try_from(self.u32()?).ok()?;
        self.take(n)
    }
}

/// Key-value storage backed by a single file.
#[derive(Debug)]
pub struct KeyValueStorage {
    path: PathBuf,
    quota: u64,
    data: BTreeMap<String, Value>,
}

impl KeyValueStorage {
    /// Default quota: 1 MiB of serialized data.
    pub const DEFAULT_QUOTA: u64 = 1 << 20;

    /// Opens the storage at `path`, creating an empty one if no file exists.
    ///
    /// A main file that fails its integrity check is replaced by the `.bak` copy when that one is
    /// intact; if neither is usable [`PerError::Corrupted`] is returned.
    pub fn open(path: impl Into<PathBuf>, quota: u64) -> Result<Self, PerError> {
        let path = path.into();
        let main = read_file(&path)?;
        let data = match main {
            Some(bytes) => match decode(&bytes) {
                Some(d) => d,
                None => Self::recover(&path)?,
            },
            None => match read_file(&backup_path(&path))? {
                Some(bytes) => decode(&bytes).ok_or_else(|| corrupted(&path))?,
                None => BTreeMap::new(),
            },
        };
        Ok(Self { path, quota, data })
    }

    fn recover(path: &Path) -> Result<BTreeMap<String, Value>, PerError> {
        read_file(&backup_path(path))?
            .and_then(|bytes| decode(&bytes))
            .ok_or_else(|| corrupted(path))
    }

    /// Stores `value` under `key`. The change is in memory until [`sync`](Self::sync).
    pub fn set(&mut self, key: &str, value: Value) -> Result<(), PerError> {
        validate_name(key)?;
        let previous = self.data.insert(key.to_owned(), value);
        let needed = self.encoded_size();
        if needed > self.quota {
            // Roll back so a rejected write leaves the storage unchanged.
            match previous {
                Some(v) => self.data.insert(key.to_owned(), v),
                None => self.data.remove(key),
            };
            return Err(PerError::QuotaExceeded {
                needed,
                quota: self.quota,
            });
        }
        Ok(())
    }

    /// The value under `key`.
    pub fn get(&self, key: &str) -> Result<&Value, PerError> {
        self.data
            .get(key)
            .ok_or_else(|| PerError::NotFound(key.to_owned()))
    }

    /// Typed accessor for `u64` values.
    pub fn get_u64(&self, key: &str) -> Result<u64, PerError> {
        match self.get(key)? {
            Value::U64(v) => Ok(*v),
            _ => Err(PerError::TypeMismatch(key.to_owned())),
        }
    }

    /// Typed accessor for string values.
    pub fn get_str(&self, key: &str) -> Result<&str, PerError> {
        match self.get(key)? {
            Value::Str(v) => Ok(v),
            _ => Err(PerError::TypeMismatch(key.to_owned())),
        }
    }

    /// Removes `key`, returning its value.
    pub fn remove(&mut self, key: &str) -> Result<Value, PerError> {
        self.data
            .remove(key)
            .ok_or_else(|| PerError::NotFound(key.to_owned()))
    }

    /// All keys in sorted order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.data.keys().map(String::as_str)
    }

    /// Number of stored keys.
    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Whether no key is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    fn encoded_size(&self) -> u64 {
        let body: usize = self
            .data
            .iter()
            .map(|(k, v)| 2 + k.len() + v.encoded_len())
            .sum();
        (MAGIC.len() + 1 + 4 + body + 4) as u64
    }

    /// Writes the current content to disk atomically.
    pub fn sync(&self) -> Result<(), PerError> {
        let bytes = encode(&self.data);
        let tmp = tmp_path(&self.path);
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        if self.path.exists() {
            fs::rename(&self.path, backup_path(&self.path))?;
        }
        fs::rename(&tmp, &self.path)?;
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            // Persist the directory entries too; failure is not fatal on filesystems that
            // refuse to open directories.
            if let Ok(d) = File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    }
}

fn corrupted(path: &Path) -> PerError {
    PerError::Corrupted(path.display().to_string())
}

fn backup_path(path: &Path) -> PathBuf {
    with_suffix(path, ".bak")
}

fn tmp_path(path: &Path) -> PathBuf {
    with_suffix(path, ".tmp")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn read_file(path: &Path) -> Result<Option<Vec<u8>>, PerError> {
    match fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn encode(data: &BTreeMap<String, Value>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&u32::try_from(data.len()).unwrap_or(u32::MAX).to_le_bytes());
    for (key, value) in data {
        out.extend_from_slice(&u16::try_from(key.len()).unwrap_or(u16::MAX).to_le_bytes());
        out.extend_from_slice(key.as_bytes());
        match value {
            Value::Bool(v) => out.extend_from_slice(&[0, u8::from(*v)]),
            Value::I64(v) => {
                out.push(1);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Value::U64(v) => {
                out.push(2);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Value::F64(v) => {
                out.push(3);
                out.extend_from_slice(&v.to_bits().to_le_bytes());
            }
            Value::Str(s) => put_blob(&mut out, 4, s.as_bytes()),
            Value::Bytes(b) => put_blob(&mut out, 5, b),
        }
    }
    let crc = crc32(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

fn put_blob(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn decode(bytes: &[u8]) -> Option<BTreeMap<String, Value>> {
    let (body, crc_bytes) = bytes.split_at_checked(bytes.len().checked_sub(4)?)?;
    if crc32(body) != u32::from_le_bytes(crc_bytes.try_into().ok()?) {
        return None;
    }
    let mut r = Reader(body);
    if r.take(4)? != MAGIC || r.u8()? != VERSION {
        return None;
    }
    let count = r.u32()?;
    let mut map = BTreeMap::new();
    for _ in 0..count {
        let key_len = usize::from(r.u16()?);
        let key = String::from_utf8(r.take(key_len)?.to_vec()).ok()?;
        let value = match r.u8()? {
            0 => Value::Bool(r.u8()? != 0),
            1 => Value::I64(i64::from_le_bytes(r.array()?)),
            2 => Value::U64(u64::from_le_bytes(r.array()?)),
            3 => Value::F64(f64::from_bits(u64::from_le_bytes(r.array()?))),
            4 => Value::Str(String::from_utf8(r.len_prefixed()?.to_vec()).ok()?),
            5 => Value::Bytes(r.len_prefixed()?.to_vec()),
            _ => return None,
        };
        map.insert(key, value);
    }
    r.0.is_empty().then_some(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ap-per-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn roundtrip_all_types() {
        let dir = temp_dir("rt");
        let path = dir.join("kv.bin");
        let mut s = KeyValueStorage::open(&path, KeyValueStorage::DEFAULT_QUOTA).unwrap();
        s.set("b", Value::Bool(true)).unwrap();
        s.set("i", Value::I64(-5)).unwrap();
        s.set("u", Value::U64(u64::MAX)).unwrap();
        s.set("f", Value::F64(1.5)).unwrap();
        s.set("s", Value::Str("héllo".into())).unwrap();
        s.set("y", Value::Bytes(vec![0, 1, 2])).unwrap();
        s.sync().unwrap();

        let r = KeyValueStorage::open(&path, KeyValueStorage::DEFAULT_QUOTA).unwrap();
        assert_eq!(r.len(), 6);
        assert_eq!(r.get("i").unwrap(), &Value::I64(-5));
        assert_eq!(r.get_u64("u").unwrap(), u64::MAX);
        assert_eq!(r.get_str("s").unwrap(), "héllo");
        assert!(matches!(r.get_u64("s"), Err(PerError::TypeMismatch(_))));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupted_main_falls_back_to_backup() {
        let dir = temp_dir("bak");
        let path = dir.join("kv.bin");
        let mut s = KeyValueStorage::open(&path, KeyValueStorage::DEFAULT_QUOTA).unwrap();
        s.set("v", Value::U64(1)).unwrap();
        s.sync().unwrap(); // version 1
        s.set("v", Value::U64(2)).unwrap();
        s.sync().unwrap(); // version 2, version 1 becomes the backup

        let mut bytes = fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xFF;
        fs::write(&path, bytes).unwrap();

        let r = KeyValueStorage::open(&path, KeyValueStorage::DEFAULT_QUOTA).unwrap();
        assert_eq!(r.get_u64("v").unwrap(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupted_without_backup_is_an_error() {
        let dir = temp_dir("bad");
        let path = dir.join("kv.bin");
        fs::write(&path, b"garbage").unwrap();
        assert!(matches!(
            KeyValueStorage::open(&path, 1024),
            Err(PerError::Corrupted(_))
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quota_rejects_and_rolls_back() {
        let dir = temp_dir("quota");
        let mut s = KeyValueStorage::open(dir.join("kv.bin"), 64).unwrap();
        s.set("a", Value::Bytes(vec![0; 10])).unwrap();
        let err = s.set("a", Value::Bytes(vec![0; 100])).unwrap_err();
        assert!(matches!(err, PerError::QuotaExceeded { quota: 64, .. }));
        assert_eq!(s.get("a").unwrap(), &Value::Bytes(vec![0; 10]));
        let err = s.set("b", Value::Bytes(vec![0; 100])).unwrap_err();
        assert!(matches!(err, PerError::QuotaExceeded { .. }));
        assert!(matches!(s.get("b"), Err(PerError::NotFound(_))));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_keys_are_rejected() {
        let dir = temp_dir("keys");
        let mut s = KeyValueStorage::open(dir.join("kv.bin"), 1024).unwrap();
        for bad in ["", "../x", ".hidden", "a b", "a/b"] {
            assert!(
                matches!(s.set(bad, Value::Bool(true)), Err(PerError::InvalidName(_))),
                "{bad}"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn truncated_and_flipped_data_never_panics() {
        let mut map = BTreeMap::new();
        map.insert("k".to_owned(), Value::Str("value".into()));
        let good = encode(&map);
        for n in 0..good.len() {
            assert!(decode(&good[..n]).is_none());
        }
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 0x55;
            assert!(decode(&bad).is_none(), "flip at {i} accepted");
        }
        assert!(decode(&good).is_some());
    }

    #[test]
    fn remove_and_keys() {
        let dir = temp_dir("rm");
        let mut s = KeyValueStorage::open(dir.join("kv.bin"), 1024).unwrap();
        s.set("b", Value::Bool(false)).unwrap();
        s.set("a", Value::Bool(true)).unwrap();
        assert_eq!(s.keys().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(s.remove("a").unwrap(), Value::Bool(true));
        assert!(matches!(s.remove("a"), Err(PerError::NotFound(_))));
        assert!(!s.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }
}
