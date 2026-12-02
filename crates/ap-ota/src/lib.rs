//! Over-the-air updates.
//!
//! The update server (`ap-cloud`) publishes `/index.json`, built from the signed packages in a
//! directory, and serves the packages with range support. The client (`ap-ota`) compares the index
//! with the clusters UCM reports, downloads newer packages (resuming interrupted downloads),
//! checks their size and SHA-256 against the index, and installs them through UCM, which verifies
//! the signature. A compromised server can therefore withhold updates but cannot install
//! software that the trusted key did not sign, nor downgrade an installed cluster.

use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ap_core::json::Json;
use ap_crypto::sha2::Sha256;
use ap_ucm::package::{SoftwarePackage, Version};

/// Errors of the OTA client and server.
#[derive(Debug)]
pub enum OtaError {
    /// HTTP failure.
    Http(String),
    /// The server answered with an unexpected status.
    Status(u16),
    /// The index is malformed.
    Index(String),
    /// The download does not match the index.
    Integrity(String),
    /// Local file error.
    Io(std::io::Error),
    /// UCM refused the package.
    Ucm(String),
}

impl fmt::Display for OtaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(e) => write!(f, "HTTP: {e}"),
            Self::Status(s) => write!(f, "server answered {s}"),
            Self::Index(e) => write!(f, "index: {e}"),
            Self::Integrity(e) => write!(f, "integrity: {e}"),
            Self::Io(e) => write!(f, "I/O: {e}"),
            Self::Ucm(e) => write!(f, "UCM: {e}"),
        }
    }
}

impl std::error::Error for OtaError {}

impl From<std::io::Error> for OtaError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<ap_http::HttpError> for OtaError {
    fn from(e: ap_http::HttpError) -> Self {
        Self::Http(e.to_string())
    }
}

/// One package in the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    /// Cluster name.
    pub name: String,
    /// Cluster version.
    pub version: Version,
    /// File name on the server (under `/packages/`).
    pub file: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 of the file, hex.
    pub sha256: String,
}

/// Serializes an index.
#[must_use]
pub fn index_to_json(entries: &[IndexEntry]) -> String {
    let items = entries
        .iter()
        .map(|e| {
            Json::object([
                ("name", Json::from(e.name.as_str())),
                ("version", Json::from(e.version.to_string())),
                ("file", Json::from(e.file.as_str())),
                #[allow(clippy::cast_precision_loss)] // package sizes are far below 2^53
                ("size", Json::from(e.size as f64)),
                ("sha256", Json::from(e.sha256.as_str())),
            ])
        })
        .collect::<Vec<_>>();
    Json::object([("packages", Json::Array(items))]).to_string()
}

/// Parses an index.
pub fn index_from_json(text: &str) -> Result<Vec<IndexEntry>, OtaError> {
    let bad = |why: &str| OtaError::Index(why.to_owned());
    let j = Json::parse(text).map_err(|e| OtaError::Index(e.to_string()))?;
    let packages = j
        .get("packages")
        .and_then(Json::as_array)
        .ok_or_else(|| bad("no packages array"))?;
    packages
        .iter()
        .map(|p| {
            let s = |k: &str| {
                p.get(k)
                    .and_then(Json::as_str)
                    .ok_or_else(|| OtaError::Index(format!("missing `{k}`")))
            };
            let file = s("file")?;
            if !valid_file_name(file) {
                return Err(bad("invalid file name"));
            }
            Ok(IndexEntry {
                name: s("name")?.to_owned(),
                version: s("version")?
                    .parse()
                    .map_err(|e: ap_ucm::UcmError| OtaError::Index(e.to_string()))?,
                file: file.to_owned(),
                size: p
                    .get("size")
                    .and_then(Json::as_u64)
                    .ok_or_else(|| bad("missing `size`"))?,
                sha256: s("sha256")?.to_owned(),
            })
        })
        .collect()
}

/// File names on the server: `[A-Za-z0-9_.-]+`, not starting with a dot.
#[must_use]
pub fn valid_file_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn is_package_file(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("apkg"))
}

/// Builds the index from the `*.apkg` files in `dir` (newest version per cluster).
pub fn build_index(dir: &Path) -> Result<Vec<IndexEntry>, OtaError> {
    let mut best: Vec<IndexEntry> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(file) = path
            .file_name()
            .and_then(|f| f.to_str())
            .filter(|f| is_package_file(f))
        else {
            continue;
        };
        let bytes = fs::read(&path)?;
        let Ok(pkg) = SoftwarePackage::parse_unverified(&bytes) else {
            continue;
        };
        let e = IndexEntry {
            name: pkg.manifest.name,
            version: pkg.manifest.version,
            file: file.to_owned(),
            size: bytes.len() as u64,
            sha256: ap_crypto::hex(&Sha256::digest(&bytes)),
        };
        match best.iter_mut().find(|b| b.name == e.name) {
            Some(b) if b.version < e.version => *b = e,
            Some(_) => {}
            None => best.push(e),
        }
    }
    best.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(best)
}

/// Answers update-server requests for the packages in `dir`: `GET /index.json` and
/// `GET /packages/<file>.apkg` (with range support).
#[must_use]
pub fn cloud_response(dir: &Path, req: &ap_http::Request) -> ap_http::Response {
    use ap_http::Response;
    if req.method != "GET" {
        return Response::error(405, "only GET is supported");
    }
    match req.path.as_str() {
        "/index.json" => match build_index(dir) {
            Ok(index) => Response::json(index_to_json(&index)),
            Err(e) => Response::error(500, &e.to_string()),
        },
        p => match p.strip_prefix("/packages/") {
            Some(file) if valid_file_name(file) && is_package_file(file) => {
                match fs::read(dir.join(file)) {
                    Ok(bytes) => {
                        Response::bytes_with_range(req, &bytes, "application/octet-stream")
                    }
                    Err(_) => Response::error(404, "no such package"),
                }
            }
            _ => Response::error(404, "not found"),
        },
    }
}

/// Entries newer than what is installed (`installed` holds `(name, version)` pairs).
#[must_use]
pub fn updates(index: &[IndexEntry], installed: &[(String, Version)]) -> Vec<IndexEntry> {
    index
        .iter()
        .filter(|e| {
            installed
                .iter()
                .find(|(n, _)| *n == e.name)
                .is_none_or(|(_, v)| e.version > *v)
        })
        .cloned()
        .collect()
}

/// Fetches and parses `<server>/index.json`.
pub fn fetch_index(server: &str, timeout: Duration) -> Result<Vec<IndexEntry>, OtaError> {
    let r = ap_http::get(
        &format!("{}/index.json", server.trim_end_matches('/')),
        None,
        timeout,
    )?;
    if r.status != 200 {
        return Err(OtaError::Status(r.status));
    }
    index_from_json(&String::from_utf8_lossy(&r.body))
}

/// Downloads `entry` into `cache`, resuming from a partial file, and checks size and hash.
pub fn download(
    server: &str,
    entry: &IndexEntry,
    cache: &Path,
    timeout: Duration,
) -> Result<Vec<u8>, OtaError> {
    fs::create_dir_all(cache)?;
    let part: PathBuf = cache.join(format!("{}.part", entry.file));
    let have = fs::metadata(&part).map_or(0, |m| m.len());
    if have > entry.size {
        fs::remove_file(&part)?;
    }
    let have = fs::metadata(&part).map_or(0, |m| m.len());
    if have < entry.size {
        let url = format!("{}/packages/{}", server.trim_end_matches('/'), entry.file);
        let r = ap_http::get(&url, (have > 0).then_some(have), timeout)?;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part)?;
        match r.status {
            206 => f.write_all(&r.body)?,
            200 => {
                // The server ignored the range: start over.
                drop(f);
                fs::write(&part, &r.body)?;
            }
            s => return Err(OtaError::Status(s)),
        }
    }
    let bytes = fs::read(&part)?;
    if bytes.len() as u64 != entry.size {
        return Err(OtaError::Integrity(format!(
            "{}: {} of {} bytes",
            entry.file,
            bytes.len(),
            entry.size
        )));
    }
    if !ap_crypto::ct_eq(
        ap_crypto::hex(&Sha256::digest(&bytes)).as_bytes(),
        entry.sha256.as_bytes(),
    ) {
        fs::remove_file(&part)?;
        return Err(OtaError::Integrity(format!(
            "{}: SHA-256 mismatch",
            entry.file
        )));
    }
    Ok(bytes)
}

/// Removes the cached download of `entry`.
pub fn discard(entry: &IndexEntry, cache: &Path) {
    let _ = fs::remove_file(cache.join(format!("{}.part", entry.file)));
}

/// One update round against UCM: fetch the index, install every newer package. Returns the
/// installed entries.
pub fn update_once(
    server: &str,
    ucm: &ap_ucm::service::ucm_service::Proxy,
    cache: &Path,
    timeout: Duration,
) -> Result<Vec<IndexEntry>, OtaError> {
    // An earlier round may have been interrupted, for example when activation restarted this very
    // client. Commit what was activated, clean up a rollback, drop what was never activated.
    let ucm_err = |e: ap_com::ComError| OtaError::Ucm(e.to_string());
    match ucm.current_status().map_err(ucm_err)?.as_str() {
        "Activated" | "RolledBack" => ucm.finish().map_err(ucm_err)?,
        "Ready" => ucm.cancel().map_err(ucm_err)?,
        _ => {}
    }
    let installed: Vec<(String, Version)> = ucm
        .get_sw_cluster_info()
        .map_err(|e| OtaError::Ucm(e.to_string()))?
        .into_iter()
        .filter_map(|(n, v, _)| Some((n, v.parse().ok()?)))
        .collect();
    let mut done = Vec::new();
    for entry in updates(&fetch_index(server, timeout)?, &installed) {
        let bytes = download(server, &entry, cache, timeout)?;
        ap_ucm::service::install(ucm, &bytes)
            .map_err(|e| OtaError::Ucm(format!("{}: {e}", entry.file)))?;
        discard(&entry, cache);
        done.push(entry);
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, v: &str) -> IndexEntry {
        IndexEntry {
            name: name.into(),
            version: v.parse().unwrap(),
            file: format!("{name}-{v}.apkg"),
            size: 3,
            sha256: "ab".into(),
        }
    }

    #[test]
    fn index_roundtrip_and_validation() {
        let idx = vec![entry("radar", "1.2.3"), entry("lidar", "0.1.0")];
        assert_eq!(index_from_json(&index_to_json(&idx)).unwrap(), idx);
        assert!(index_from_json("{}").is_err());
        assert!(index_from_json(r#"{"packages":[{"name":"x","version":"1.0.0","file":"../x","size":1,"sha256":""}]}"#).is_err());
        assert!(
            index_from_json(
                r#"{"packages":[{"name":"x","version":"1.0","file":"x","size":1,"sha256":""}]}"#
            )
            .is_err()
        );
    }

    #[test]
    fn only_newer_packages_are_updates() {
        let idx = vec![
            entry("radar", "1.2.0"),
            entry("lidar", "1.0.0"),
            entry("new", "0.0.1"),
        ];
        let installed = vec![
            ("radar".to_owned(), "1.1.9".parse().unwrap()),
            ("lidar".to_owned(), "1.0.0".parse().unwrap()),
        ];
        let names: Vec<_> = updates(&idx, &installed)
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["radar", "new"]);
    }
}
