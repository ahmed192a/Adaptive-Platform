use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

use crate::{PerError, validate_name};

/// Named binary files in one directory, with a total size quota.
#[derive(Debug)]
pub struct FileStorage {
    dir: PathBuf,
    quota: u64,
}

impl FileStorage {
    /// Opens (creating the directory if needed) a storage rooted at `dir`.
    pub fn open(dir: impl Into<PathBuf>, quota: u64) -> Result<Self, PerError> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self { dir, quota })
    }

    fn path(&self, name: &str) -> Result<PathBuf, PerError> {
        validate_name(name)?;
        Ok(self.dir.join(name))
    }

    /// Total size in bytes of all stored files.
    pub fn used(&self) -> Result<u64, PerError> {
        let mut total = 0u64;
        for entry in fs::read_dir(&self.dir)? {
            let meta = entry?.metadata()?;
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
        Ok(total)
    }

    /// Writes `data` to `name`, replacing any existing content, if the quota allows it.
    pub fn write(&self, name: &str, data: &[u8]) -> Result<(), PerError> {
        let path = self.path(name)?;
        let existing = fs::metadata(&path).map_or(0, |m| m.len());
        let needed = self
            .used()?
            .saturating_sub(existing)
            .saturating_add(data.len() as u64);
        if needed > self.quota {
            return Err(PerError::QuotaExceeded {
                needed,
                quota: self.quota,
            });
        }
        let tmp = self.dir.join(format!(".{name}.tmp"));
        fs::write(&tmp, data)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Reads the content of `name`.
    pub fn read(&self, name: &str) -> Result<Vec<u8>, PerError> {
        fs::read(self.path(name)?).map_err(|e| not_found_or_io(e, name))
    }

    /// Deletes `name`.
    pub fn delete(&self, name: &str) -> Result<(), PerError> {
        fs::remove_file(self.path(name)?).map_err(|e| not_found_or_io(e, name))
    }

    /// Names of all stored files, sorted.
    pub fn list(&self) -> Result<Vec<String>, PerError> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if entry.metadata()?.is_file() {
                if let Some(n) = entry.file_name().to_str().filter(|n| !n.starts_with('.')) {
                    names.push(n.to_owned());
                }
            }
        }
        names.sort();
        Ok(names)
    }
}

fn not_found_or_io(e: std::io::Error, name: &str) -> PerError {
    if e.kind() == ErrorKind::NotFound {
        PerError::NotFound(name.to_owned())
    } else {
        e.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn storage(tag: &str, quota: u64) -> (FileStorage, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ap-per-fs-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        (FileStorage::open(&dir, quota).unwrap(), dir)
    }

    #[test]
    fn write_read_list_delete() {
        let (s, dir) = storage("basic", 1000);
        s.write("b.bin", &[1, 2, 3]).unwrap();
        s.write("a.bin", &[9]).unwrap();
        assert_eq!(s.read("b.bin").unwrap(), [1, 2, 3]);
        assert_eq!(s.list().unwrap(), ["a.bin", "b.bin"]);
        assert_eq!(s.used().unwrap(), 4);
        s.delete("a.bin").unwrap();
        assert!(matches!(s.read("a.bin"), Err(PerError::NotFound(_))));
        assert!(matches!(s.delete("a.bin"), Err(PerError::NotFound(_))));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn overwrite_counts_only_the_difference() {
        let (s, dir) = storage("overwrite", 10);
        s.write("f", &[0; 10]).unwrap();
        s.write("f", &[1; 10]).unwrap();
        assert!(matches!(
            s.write("g", &[0]),
            Err(PerError::QuotaExceeded { .. })
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn path_traversal_is_rejected() {
        let (s, dir) = storage("traversal", 100);
        for bad in ["../evil", "a/b", "", ".hidden", "x\0y"] {
            assert!(
                matches!(s.write(bad, b"x"), Err(PerError::InvalidName(_))),
                "{bad:?}"
            );
            assert!(
                matches!(s.read(bad), Err(PerError::InvalidName(_))),
                "{bad:?}"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
