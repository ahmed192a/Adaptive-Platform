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

/// Redundant copies kept by a [`KeyValueStorage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redundancy {
    /// Previous versions kept next to the main file: `<name>.bak`, then `<name>.bak2`, … (at
    /// least one).
    pub backups: u8,
    /// A directory that receives the same files on every sync, for example on another
    /// partition. Used when every local copy is unreadable.
    pub mirror: Option<PathBuf>,
}

impl Default for Redundancy {
    fn default() -> Self {
        Self {
            backups: 1,
            mirror: None,
        }
    }
}

/// One schema migration step: turns the content of version `n` into version `n + 1`.
pub type MigrationStep = fn(&mut KeyValueStorage) -> Result<(), PerError>;

/// Key holding the schema version maintained by [`KeyValueStorage::migrate`].
pub const SCHEMA_KEY: &str = "schema.version";

/// Key-value storage backed by a single file.
#[derive(Debug)]
pub struct KeyValueStorage {
    path: PathBuf,
    quota: u64,
    data: BTreeMap<String, Value>,
    redundancy: Redundancy,
    recovered_from: Option<PathBuf>,
}

impl KeyValueStorage {
    /// Default quota: 1 MiB of serialized data.
    pub const DEFAULT_QUOTA: u64 = 1 << 20;

    /// Opens the storage at `path`, creating an empty one if no file exists.
    ///
    /// A main file that fails its integrity check is replaced by the `.bak` copy when that one is
    /// intact; if neither is usable [`PerError::Corrupted`] is returned.
    pub fn open(path: impl Into<PathBuf>, quota: u64) -> Result<Self, PerError> {
        Self::open_with(path, quota, Redundancy::default())
    }

    /// Opens the storage with the given redundancy. Copies are tried newest first: the main
    /// file, its backups, then the same files in the mirror directory. If files exist but none is
    /// intact, [`PerError::Corrupted`] is returned; if none exists the storage starts empty.
    pub fn open_with(
        path: impl Into<PathBuf>,
        quota: u64,
        redundancy: Redundancy,
    ) -> Result<Self, PerError> {
        let path = path.into();
        let redundancy = Redundancy {
            backups: redundancy.backups.max(1),
            ..redundancy
        };
        let mut candidates = generations(&path, redundancy.backups);
        if let Some(mirror) = &redundancy.mirror {
            if let Some(name) = path.file_name() {
                candidates.extend(generations(&mirror.join(name), redundancy.backups));
            }
        }
        let mut any_file = false;
        for (i, candidate) in candidates.iter().enumerate() {
            let Some(bytes) = read_file(candidate)? else {
                continue;
            };
            any_file = true;
            if let Some(data) = decode(&bytes) {
                return Ok(Self {
                    recovered_from: (i > 0).then(|| candidate.clone()),
                    path,
                    quota,
                    data,
                    redundancy,
                });
            }
        }
        if any_file {
            return Err(corrupted(&path));
        }
        Ok(Self {
            path,
            quota,
            data: BTreeMap::new(),
            redundancy,
            recovered_from: None,
        })
    }

    /// The copy the content was loaded from, when it was not the main file (a backup or the
    /// mirror). The next [`sync`](Self::sync) writes a fresh main file.
    #[must_use]
    pub fn recovered_from(&self) -> Option<&Path> {
        self.recovered_from.as_deref()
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

    /// Writes the current content to disk atomically, keeping the previous versions as backups
    /// and updating the mirror.
    pub fn sync(&self) -> Result<(), PerError> {
        let bytes = encode(&self.data);
        write_rotating(&self.path, &bytes, self.redundancy.backups)?;
        if let Some(mirror) = &self.redundancy.mirror {
            if let Some(name) = self.path.file_name() {
                fs::create_dir_all(mirror)?;
                write_rotating(&mirror.join(name), &bytes, self.redundancy.backups)?;
            }
        }
        Ok(())
    }

    /// The schema version of the content (0 when it was never migrated).
    #[must_use]
    pub fn schema_version(&self) -> u64 {
        self.get_u64(SCHEMA_KEY).unwrap_or(0)
    }

    /// Brings the content to schema version `steps.len()`: `steps[n]` turns version `n` into
    /// `n + 1`. The content before the migration is saved as `<name>.v<old>` first, so
    /// [`restore_schema`](Self::restore_schema) can return to it when the update is rolled back.
    /// A failing step leaves the content as it was. Returns the versions before and after.
    pub fn migrate(&mut self, steps: &[MigrationStep]) -> Result<(u64, u64), PerError> {
        let from = self.schema_version();
        let to = u64::try_from(steps.len()).unwrap_or(u64::MAX);
        if from > to {
            return Err(PerError::SchemaTooNew {
                found: from,
                supported: to,
            });
        }
        if from == to {
            return Ok((from, to));
        }
        write_atomic(&snapshot_path(&self.path, from), &encode(&self.data))?;
        let before = self.data.clone();
        let start = usize::try_from(from).unwrap_or(usize::MAX);
        for (version, step) in (from..).zip(steps.iter().skip(start)) {
            if let Err(e) = step(self).and_then(|()| self.set(SCHEMA_KEY, Value::U64(version + 1)))
            {
                self.data = before;
                return Err(e);
            }
        }
        self.sync()?;
        Ok((from, to))
    }

    /// Replaces the content with the snapshot taken before migrating away from `version`, and
    /// saves it.
    pub fn restore_schema(&mut self, version: u64) -> Result<(), PerError> {
        let path = snapshot_path(&self.path, version);
        let bytes =
            read_file(&path)?.ok_or_else(|| PerError::NotFound(path.display().to_string()))?;
        self.data = decode(&bytes).ok_or_else(|| corrupted(&path))?;
        self.sync()
    }
}

/// The main file followed by its backup generations.
fn generations(path: &Path, backups: u8) -> Vec<PathBuf> {
    std::iter::once(path.to_path_buf())
        .chain((1..=backups).map(|g| backup_generation(path, g)))
        .collect()
}

fn backup_generation(path: &Path, generation: u8) -> PathBuf {
    if generation <= 1 {
        backup_path(path)
    } else {
        with_suffix(path, &format!(".bak{generation}"))
    }
}

fn snapshot_path(path: &Path, version: u64) -> PathBuf {
    with_suffix(path, &format!(".v{version}"))
}

/// Writes `bytes` to a temporary file, flushes it and renames it to `path`.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), PerError> {
    let tmp = tmp_path(path);
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    sync_dir(path);
    Ok(())
}

/// Shifts the backups one generation down, moves the main file to `.bak` and writes the new
/// main file; a crash at any point leaves an intact copy.
fn write_rotating(path: &Path, bytes: &[u8], backups: u8) -> Result<(), PerError> {
    let tmp = tmp_path(path);
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    for g in (1..backups).rev() {
        let older = backup_generation(path, g);
        if older.exists() {
            fs::rename(&older, backup_generation(path, g + 1))?;
        }
    }
    if path.exists() {
        fs::rename(path, backup_path(path))?;
    }
    fs::rename(&tmp, path)?;
    sync_dir(path);
    Ok(())
}

/// Persists the directory entries too; failure is not fatal on filesystems that refuse to open
/// directories.
fn sync_dir(path: &Path) {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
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

    fn corrupt(path: &Path) {
        let mut bytes = fs::read(path).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xFF;
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn several_backup_generations_and_a_mirror() {
        let dir = temp_dir("gens");
        let path = dir.join("kv.bin");
        let redundancy = Redundancy {
            backups: 3,
            mirror: Some(dir.join("mirror")),
        };
        let mut s = KeyValueStorage::open_with(&path, 4096, redundancy.clone()).unwrap();
        for v in 1..=5 {
            s.set("v", Value::U64(v)).unwrap();
            s.sync().unwrap();
        }
        let generation = |g| backup_generation(&path, g);
        assert!(generation(1).exists() && generation(2).exists() && generation(3).exists());
        assert!(
            !backup_generation(&path, 4).exists(),
            "only three generations are kept"
        );

        corrupt(&path);
        corrupt(&generation(1));
        let r = KeyValueStorage::open_with(&path, 4096, redundancy.clone()).unwrap();
        assert_eq!(
            r.get_u64("v").unwrap(),
            3,
            "the newest intact generation wins"
        );
        assert_eq!(r.recovered_from(), Some(generation(2).as_path()));

        for g in 2..=3 {
            corrupt(&generation(g)); // main and the first backup are already damaged
        }
        let r = KeyValueStorage::open_with(&path, 4096, redundancy.clone()).unwrap();
        assert_eq!(
            r.get_u64("v").unwrap(),
            5,
            "the mirror has the latest version"
        );
        assert_eq!(
            r.recovered_from(),
            Some(dir.join("mirror/kv.bin").as_path())
        );
        r.sync().unwrap();
        let r = KeyValueStorage::open_with(&path, 4096, redundancy).unwrap();
        assert_eq!(
            r.recovered_from(),
            None,
            "the next sync repaired the main file"
        );
        assert!(matches!(
            KeyValueStorage::open(dir.join("mirror/../kv.bin.bak"), 4096),
            Err(PerError::Corrupted(_))
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn schema_migration_and_rollback() {
        fn v0_to_v1(s: &mut KeyValueStorage) -> Result<(), PerError> {
            // Version 1 stores the speed limit in km/h instead of m/s.
            let mps = s.get_u64("speed_limit")?;
            s.remove("speed_limit")?;
            s.set("speed_limit_kmh", Value::U64(mps * 36 / 10))
        }
        fn v1_to_v2(s: &mut KeyValueStorage) -> Result<(), PerError> {
            s.set("units", Value::Str("metric".into()))
        }
        fn broken(s: &mut KeyValueStorage) -> Result<(), PerError> {
            s.get_u64("missing").map(drop)
        }
        let dir = temp_dir("migrate");
        let path = dir.join("app.kv");
        let mut s = KeyValueStorage::open(&path, 4096).unwrap();
        s.set("speed_limit", Value::U64(25)).unwrap();
        s.sync().unwrap();
        assert_eq!(s.schema_version(), 0);

        assert_eq!(s.migrate(&[v0_to_v1, v1_to_v2]).unwrap(), (0, 2));
        let r = KeyValueStorage::open(&path, 4096).unwrap();
        assert_eq!(r.get_u64("speed_limit_kmh").unwrap(), 90);
        assert_eq!(r.get_str("units").unwrap(), "metric");
        assert_eq!(r.schema_version(), 2);
        assert_eq!(
            s.migrate(&[v0_to_v1, v1_to_v2]).unwrap(),
            (2, 2),
            "nothing to do"
        );
        assert!(matches!(
            s.migrate(&[v0_to_v1]),
            Err(PerError::SchemaTooNew {
                found: 2,
                supported: 1
            })
        ));
        let before: Vec<String> = s.keys().map(str::to_owned).collect();
        assert!(s.migrate(&[v0_to_v1, v1_to_v2, broken]).is_err());
        assert_eq!(
            s.keys().map(str::to_owned).collect::<Vec<_>>(),
            before,
            "unchanged"
        );

        s.restore_schema(0).unwrap();
        let r = KeyValueStorage::open(&path, 4096).unwrap();
        assert_eq!(
            r.get_u64("speed_limit").unwrap(),
            25,
            "rolled back to the old schema"
        );
        assert_eq!(r.schema_version(), 0);
        assert!(matches!(s.restore_schema(7), Err(PerError::NotFound(_))));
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
