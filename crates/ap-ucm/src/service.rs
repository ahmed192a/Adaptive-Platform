//! The package manager as a SOME/IP service, and update hooks backed by state management.

use std::sync::{Arc, Mutex, PoisonError};

use ap_com::message::ReturnCode;
use ap_core::AutosarError;
use ap_sm::service::sm_service;

use crate::UcmError;
use crate::manager::{PackageManager, UpdateHooks};

/// Size of the blocks clients should send with `transfer_data`.
pub const BLOCK_SIZE: usize = 64 * 1024;

ap_com::service! {
    /// `PackageManagement`: install, activate and roll back software clusters.
    pub mod ucm_service {
        id = 0x0520, major = 1;
        methods {
            /// Starts a transfer of `size` bytes; returns the transfer id.
            1 => fn transfer_start(size: u64) -> u64;
            /// Sends block `block` (from 1) of a transfer.
            2 => fn transfer_data(id: u64, data: Vec<u8>, block: u32) -> ();
            /// Completes a transfer.
            3 => fn transfer_exit(id: u64) -> ();
            /// Discards a transfer.
            4 => fn delete_transfer(id: u64) -> ();
            /// Verifies and unpacks a transferred package.
            5 => fn process_swpackage(id: u64) -> ();
            /// Activates the processed packages.
            6 => fn activate() -> ();
            /// Commits (or, after a rollback, cleans up) the update.
            7 => fn finish() -> ();
            /// Restores the previous versions.
            8 => fn rollback() -> ();
            /// Drops processed packages that were not activated.
            9 => fn cancel() -> ();
            /// Installed clusters as (name, version, state).
            10 => fn get_sw_cluster_info() -> Vec<(String, String, String)>;
            /// The package manager state.
            11 => fn current_status() -> String;
        }
        events {}
    }
}

/// The return code carried by an error response for `e`.
#[must_use]
pub fn return_code(e: &UcmError) -> ReturnCode {
    ReturnCode::Other(0x20 + u8::try_from(e.value()).unwrap_or(0))
}

/// Serves a shared [`PackageManager`] through the generated skeleton.
pub struct UcmProvider<H: UpdateHooks + 'static>(pub Arc<Mutex<PackageManager<H>>>);

impl<H: UpdateHooks + 'static> UcmProvider<H> {
    fn with<T>(
        &self,
        f: impl FnOnce(&mut PackageManager<H>) -> Result<T, UcmError>,
    ) -> Result<T, ReturnCode> {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner)).map_err(|e| return_code(&e))
    }
}

impl<H: UpdateHooks + 'static> ucm_service::Service for UcmProvider<H> {
    fn transfer_start(&mut self, size: u64) -> Result<u64, ReturnCode> {
        self.with(|pm| pm.transfer_start(size))
    }
    fn transfer_data(&mut self, id: u64, data: Vec<u8>, block: u32) -> Result<(), ReturnCode> {
        self.with(|pm| pm.transfer_data(id, &data, block))
    }
    fn transfer_exit(&mut self, id: u64) -> Result<(), ReturnCode> {
        self.with(|pm| pm.transfer_exit(id))
    }
    fn delete_transfer(&mut self, id: u64) -> Result<(), ReturnCode> {
        self.with(|pm| pm.delete_transfer(id))
    }
    fn process_swpackage(&mut self, id: u64) -> Result<(), ReturnCode> {
        self.with(|pm| pm.process_swpackage(id))
    }
    fn activate(&mut self) -> Result<(), ReturnCode> {
        self.with(PackageManager::activate)
    }
    fn finish(&mut self) -> Result<(), ReturnCode> {
        self.with(PackageManager::finish)
    }
    fn rollback(&mut self) -> Result<(), ReturnCode> {
        self.with(PackageManager::rollback)
    }
    fn cancel(&mut self) -> Result<(), ReturnCode> {
        self.with(PackageManager::cancel)
    }
    fn get_sw_cluster_info(&mut self) -> Result<Vec<(String, String, String)>, ReturnCode> {
        self.with(|pm| {
            Ok(pm
                .sw_cluster_info()
                .into_iter()
                .map(|c| (c.name, c.version.to_string(), c.state.to_owned()))
                .collect())
        })
    }
    fn current_status(&mut self) -> Result<String, ReturnCode> {
        self.with(|pm| Ok(pm.state().to_string()))
    }
}

/// Update hooks that call the state management service.
#[derive(Debug)]
pub struct SmHooks {
    proxy: sm_service::Proxy,
}

impl SmHooks {
    /// Uses `proxy` to reach state management.
    #[must_use]
    pub fn new(proxy: sm_service::Proxy) -> Self {
        Self { proxy }
    }
}

impl UpdateHooks for SmHooks {
    fn prepare(&mut self, function_groups: &[String]) -> Result<(), String> {
        self.proxy
            .request_update_session()
            .map_err(|e| e.to_string())?;
        self.proxy
            .prepare_update(function_groups.to_vec())
            .map_err(|e| e.to_string())
    }
    fn verify(&mut self, function_groups: &[String]) -> Result<(), String> {
        self.proxy
            .verify_update(function_groups.to_vec())
            .map_err(|e| e.to_string())
    }
    fn rollback(&mut self, function_groups: &[String]) -> Result<(), String> {
        self.proxy
            .prepare_rollback(function_groups.to_vec())
            .map_err(|e| e.to_string())
    }
    fn finish(&mut self) -> Result<(), String> {
        self.proxy.stop_update_session().map_err(|e| e.to_string())
    }
}

/// Uploads `package` through a UCM proxy and installs it: transfer, process, activate, finish.
/// If activation fails the processed package is cancelled; if finishing fails the update is
/// rolled back.
pub fn install(proxy: &ucm_service::Proxy, package: &[u8]) -> Result<(), ap_com::ComError> {
    let id = proxy.transfer_start(package.len() as u64)?;
    for (block, chunk) in (1u32..).zip(package.chunks(BLOCK_SIZE)) {
        proxy.transfer_data(id, chunk.to_vec(), block)?;
    }
    proxy.transfer_exit(id)?;
    proxy.process_swpackage(id)?;
    if let Err(e) = proxy.activate() {
        let _ = proxy.cancel();
        return Err(e);
    }
    if let Err(e) = proxy.finish() {
        let _ = proxy.rollback();
        let _ = proxy.finish();
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ap_com::ComError;
    use ap_core::ManualClock;
    use ap_crypto::curve25519::Ed25519Keypair;
    use ap_sm::service::SmProvider;
    use ap_sm::{RecoveryPolicy, StateControl, StateManager};

    use super::*;
    use crate::manager::NoHooks;
    use crate::package::{PackageManifest, SoftwarePackage};

    fn package(version: &str, size: usize) -> Vec<u8> {
        SoftwarePackage {
            manifest: PackageManifest {
                name: "radar".into(),
                version: version.parse().unwrap(),
                function_groups: vec!["FG_1".into()],
            },
            files: vec![("blob".into(), vec![0x5A; size])],
        }
        .build(|m| Ed25519Keypair::from_seed(&[1; 32]).sign(m))
        .unwrap()
    }

    fn root(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ap-ucm-svc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn install_over_someip_in_blocks() {
        let dir = root("blocks");
        let pm = PackageManager::open(
            &dir,
            vec![Ed25519Keypair::from_seed(&[1; 32]).public()],
            NoHooks,
        )
        .unwrap();
        let skeleton =
            ucm_service::Skeleton::offer_tcp("127.0.0.1:0", UcmProvider(Arc::new(Mutex::new(pm))))
                .unwrap();
        let proxy = ucm_service::Proxy::connect(skeleton.local_addr()).unwrap();
        install(&proxy, &package("1.0.0", 200_000)).unwrap(); // several 64 KiB blocks
        assert_eq!(
            proxy.get_sw_cluster_info().unwrap(),
            [("radar".into(), "1.0.0".into(), "present".into())]
        );
        assert_eq!(proxy.current_status().unwrap(), "Idle");
        assert_eq!(
            install(&proxy, &package("1.0.0", 10)),
            Err(ComError::Remote(return_code(&UcmError::OldVersion {
                installed: String::new(),
                offered: String::new()
            })))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    struct Em(
        Arc<Mutex<BTreeMap<String, String>>>,
        Arc<Mutex<Vec<String>>>,
    );
    impl StateControl for Em {
        fn set_state(&mut self, fg: &str, mode: &str) -> Result<(), String> {
            self.1.lock().unwrap().push(format!("{fg}/{mode}"));
            self.0.lock().unwrap().insert(fg.into(), mode.into());
            Ok(())
        }
        fn get_state(&mut self, fg: &str) -> Result<String, String> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(fg)
                .cloned()
                .unwrap_or_else(|| "on".into()))
        }
    }

    #[test]
    fn updates_switch_function_groups_through_state_management() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sm = StateManager::new(
            Em(Arc::default(), Arc::clone(&log)),
            Arc::new(ManualClock::new()),
            RecoveryPolicy::default(),
        );
        let sm_skeleton =
            sm_service::Skeleton::offer_tcp("127.0.0.1:0", SmProvider(Arc::new(Mutex::new(sm))))
                .unwrap();
        let hooks = SmHooks::new(sm_service::Proxy::connect(sm_skeleton.local_addr()).unwrap());
        let dir = root("sm");
        let pm = PackageManager::open(
            &dir,
            vec![Ed25519Keypair::from_seed(&[1; 32]).public()],
            hooks,
        )
        .unwrap();
        let skeleton =
            ucm_service::Skeleton::offer_tcp("127.0.0.1:0", UcmProvider(Arc::new(Mutex::new(pm))))
                .unwrap();
        install(
            &ucm_service::Proxy::connect(skeleton.local_addr()).unwrap(),
            &package("1.0.0", 10),
        )
        .unwrap();
        assert_eq!(*log.lock().unwrap(), ["FG_1/off", "FG_1/on", "FG_1/on"]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
