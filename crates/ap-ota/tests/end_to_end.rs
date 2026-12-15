//! Cloud server, OTA client and UCM working together over real sockets.
#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ap_crypto::curve25519::Ed25519Keypair;
use ap_http::{Request, Server};
use ap_ota::{IndexEntry, OtaError, download, fetch_index, update_once};
use ap_ucm::manager::{NoHooks, PackageManager};
use ap_ucm::package::{PackageManifest, SoftwarePackage};
use ap_ucm::service::{UcmProvider, ucm_service};

const T: Duration = Duration::from_secs(5);

fn signer() -> Ed25519Keypair {
    Ed25519Keypair::from_seed(&[3; 32])
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ap-ota-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn publish(dir: &Path, name: &str, version: &str, size: usize, key: &Ed25519Keypair) -> Vec<u8> {
    let bytes = SoftwarePackage {
        manifest: PackageManifest {
            name: name.into(),
            version: version.parse().unwrap(),
            function_groups: vec![],
        },
        files: vec![("app".into(), vec![0xA5; size])],
    }
    .build(|m| key.sign(m))
    .unwrap();
    std::fs::write(dir.join(format!("{name}-{version}.apkg")), &bytes).unwrap();
    bytes
}

fn cloud(dir: &Path) -> (Server, String) {
    let d = dir.to_owned();
    let server = Server::bind(
        "127.0.0.1:0",
        Arc::new(move |r: &Request| ap_ota::cloud_response(&d, r)),
    )
    .unwrap();
    let url = format!("http://{}", server.local_addr());
    (server, url)
}

fn ucm(root: &Path) -> (ucm_service::Skeleton, ucm_service::Proxy) {
    let pm = PackageManager::open(root, vec![signer().public()], NoHooks).unwrap();
    let skeleton =
        ucm_service::Skeleton::offer_tcp("127.0.0.1:0", UcmProvider(Arc::new(Mutex::new(pm))))
            .unwrap();
    let proxy = ucm_service::Proxy::connect(skeleton.local_addr()).unwrap();
    (skeleton, proxy)
}

#[test]
fn updates_flow_from_cloud_to_ucm() {
    let (packages, root, cache) = (tmp("pkgs"), tmp("root"), tmp("cache"));
    publish(&packages, "radar", "1.0.0", 100_000, &signer());
    publish(&packages, "lidar", "0.1.0", 10, &signer());
    let (_cloud, url) = cloud(&packages);
    let (_skeleton, proxy) = ucm(&root);

    let installed = update_once(&url, &proxy, &cache, T).unwrap();
    assert_eq!(
        installed
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>(),
        ["lidar", "radar"]
    );
    assert!(
        update_once(&url, &proxy, &cache, T).unwrap().is_empty(),
        "nothing new"
    );

    publish(&packages, "radar", "1.1.0", 50, &signer());
    let installed = update_once(&url, &proxy, &cache, T).unwrap();
    assert_eq!(installed.len(), 1);
    let info = proxy.get_sw_cluster_info().unwrap();
    assert!(info.contains(&("radar".into(), "1.1.0".into(), "present".into())));
}

#[test]
fn packages_signed_by_an_unknown_key_are_refused() {
    let (packages, root, cache) = (tmp("evil-pkgs"), tmp("evil-root"), tmp("evil-cache"));
    publish(
        &packages,
        "radar",
        "9.9.9",
        10,
        &Ed25519Keypair::from_seed(&[99; 32]),
    );
    let (_cloud, url) = cloud(&packages);
    let (_skeleton, proxy) = ucm(&root);
    assert!(matches!(
        update_once(&url, &proxy, &cache, T),
        Err(OtaError::Ucm(_))
    ));
    let clusters = proxy.get_sw_cluster_info().unwrap();
    assert!(clusters.is_empty(), "{clusters:?}");
}

#[test]
fn interrupted_downloads_resume_and_corruption_is_caught() {
    let (packages, cache) = (tmp("resume-pkgs"), tmp("resume-cache"));
    let bytes = publish(&packages, "radar", "1.0.0", 200_000, &signer());
    let (_cloud, url) = cloud(&packages);
    let entry: IndexEntry = fetch_index(&url, T).unwrap().remove(0);

    // Half of the file is already in the cache.
    std::fs::write(
        cache.join(format!("{}.part", entry.file)),
        &bytes[..100_000],
    )
    .unwrap();
    assert_eq!(download(&url, &entry, &cache, T).unwrap(), bytes);

    // A cached file with wrong content fails the hash check and is discarded.
    let mut wrong = bytes.clone();
    wrong[5] ^= 1;
    std::fs::write(cache.join(format!("{}.part", entry.file)), &wrong).unwrap();
    assert!(matches!(
        download(&url, &entry, &cache, T),
        Err(OtaError::Integrity(_))
    ));
    assert_eq!(
        download(&url, &entry, &cache, T).unwrap(),
        bytes,
        "starts over after a mismatch"
    );
}
