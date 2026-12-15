//! The package manager: transfer, processing, activation, rollback (SWS UCM state machine).
//!
//! Every software cluster has two installation slots, `a` and `b`, under
//! `<root>/clusters/<name>/`. A package is unpacked into the inactive slot; activation switches the
//! active-slot pointer, which is kept in a [`KeyValueStorage`] together with the installed version
//! and, until [`finish`](PackageManager::finish), the previous pointer. If the machine restarts
//! more than `max_boot_attempts` times without the update being finished,
//! [`on_startup`](PackageManager::on_startup) rolls it back automatically.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use ap_per::{KeyValueStorage, PerError, Value};

use crate::UcmError;
use crate::package::{SoftwarePackage, Version};

/// Largest transfer accepted.
pub const MAX_TRANSFER: u64 = crate::package::MAX_PACKAGE as u64;

/// The package manager state (`PackageManagerStatusType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Nothing in progress.
    Idle,
    /// A package is being processed.
    Processing,
    /// Packages are processed and can be activated.
    Ready,
    /// Activation in progress.
    Activating,
    /// The new software runs and is being verified.
    Verifying,
    /// Activated; waiting for `finish` or `rollback`.
    Activated,
    /// Rollback in progress.
    RollingBack,
    /// Rolled back; waiting for `finish`.
    RolledBack,
    /// Cleaning up after `finish`.
    CleaningUp,
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

/// Coordination with state management around activation.
pub trait UpdateHooks: Send {
    /// Before switching slots: switch the affected function groups off.
    fn prepare(&mut self, function_groups: &[String]) -> Result<(), String>;
    /// After switching slots: start the function groups on the new software.
    fn verify(&mut self, function_groups: &[String]) -> Result<(), String>;
    /// Before restoring the old slots.
    fn rollback(&mut self, function_groups: &[String]) -> Result<(), String>;
    /// The update is over (finished or rolled back).
    fn finish(&mut self) -> Result<(), String>;
}

/// Hooks that do nothing, for machines without state management.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoHooks;

impl UpdateHooks for NoHooks {
    fn prepare(&mut self, _: &[String]) -> Result<(), String> {
        Ok(())
    }
    fn verify(&mut self, _: &[String]) -> Result<(), String> {
        Ok(())
    }
    fn rollback(&mut self, _: &[String]) -> Result<(), String> {
        Ok(())
    }
    fn finish(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// An installed software cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwClusterInfo {
    /// Cluster name.
    pub name: String,
    /// Installed (active) version.
    pub version: Version,
    /// `present`, or `activated` while an update awaits `finish`.
    pub state: &'static str,
}

#[derive(Debug)]
struct Transfer {
    expected: u64,
    data: Vec<u8>,
    next_block: u32,
    complete: bool,
}

#[derive(Debug, Clone)]
struct Staged {
    name: String,
    version: Version,
    slot: &'static str,
    function_groups: Vec<String>,
}

fn other(slot: &str) -> &'static str {
    if slot == "a" { "b" } else { "a" }
}

fn static_slot(slot: &str) -> &'static str {
    if slot == "b" { "b" } else { "a" }
}

/// The package manager.
pub struct PackageManager<H: UpdateHooks> {
    root: PathBuf,
    trusted: Vec<[u8; 32]>,
    kv: KeyValueStorage,
    hooks: H,
    state: State,
    transfers: HashMap<u64, Transfer>,
    next_transfer: u64,
    staged: Vec<Staged>,
    max_boot_attempts: u64,
}

impl<H: UpdateHooks> fmt::Debug for PackageManager<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackageManager")
            .field("root", &self.root)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl<H: UpdateHooks> PackageManager<H> {
    /// Opens (creating if needed) the installation tree at `root`, trusting packages signed by
    /// one of `trusted` Ed25519 public keys.
    pub fn open(
        root: impl Into<PathBuf>,
        trusted: Vec<[u8; 32]>,
        hooks: H,
    ) -> Result<Self, UcmError> {
        let root = root.into();
        fs::create_dir_all(root.join("clusters"))?;
        let kv = KeyValueStorage::open(root.join("ucm.db"), KeyValueStorage::DEFAULT_QUOTA)?;
        Ok(Self {
            root,
            trusted,
            kv,
            hooks,
            state: State::Idle,
            transfers: HashMap::new(),
            next_transfer: 1,
            staged: Vec::new(),
            max_boot_attempts: 3,
        })
    }

    /// How many restarts an unfinished activation survives before it is rolled back.
    pub fn set_max_boot_attempts(&mut self, n: u64) {
        self.max_boot_attempts = n;
    }

    /// The current state.
    #[must_use]
    pub fn state(&self) -> State {
        self.state
    }

    fn require(&self, allowed: &[State]) -> Result<(), UcmError> {
        if allowed.contains(&self.state) {
            Ok(())
        } else {
            Err(UcmError::InvalidState(self.state.to_string()))
        }
    }

    // ---- persistent bookkeeping -------------------------------------------------------------

    fn key(name: &str, field: &str) -> String {
        format!("cluster.{name}.{field}")
    }

    fn installed(&self, name: &str) -> Option<(Version, &'static str)> {
        let version = self
            .kv
            .get_str(&Self::key(name, "version"))
            .ok()?
            .parse()
            .ok()?;
        let slot = static_slot(self.kv.get_str(&Self::key(name, "slot")).ok()?);
        Some((version, slot))
    }

    fn pending(&self) -> Vec<String> {
        self.kv
            .get_str("pending")
            .map(|s| {
                s.split(',')
                    .filter(|n| !n.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn set(&mut self, key: &str, value: Value) -> Result<(), UcmError> {
        self.kv.set(key, value)?;
        Ok(())
    }

    fn remove(&mut self, key: &str) {
        let _ = self.kv.remove(key);
    }

    fn cluster_dir(&self, name: &str) -> PathBuf {
        self.root.join("clusters").join(name)
    }

    /// Directory of the active installation of cluster `name`.
    #[must_use]
    pub fn installed_dir(&self, name: &str) -> Option<PathBuf> {
        self.installed(name)
            .map(|(_, slot)| self.cluster_dir(name).join(slot))
    }

    /// Installed clusters, sorted by name.
    #[must_use]
    pub fn sw_cluster_info(&self) -> Vec<SwClusterInfo> {
        let pending = self.pending();
        let mut names: Vec<String> = self
            .kv
            .keys()
            .filter_map(|k| {
                k.strip_prefix("cluster.")?
                    .strip_suffix(".version")
                    .map(str::to_owned)
            })
            .collect();
        names.sort();
        names
            .into_iter()
            .filter_map(|name| {
                let (version, _) = self.installed(&name)?;
                let state = if pending.contains(&name) {
                    "activated"
                } else {
                    "present"
                };
                Some(SwClusterInfo {
                    name,
                    version,
                    state,
                })
            })
            .collect()
    }

    // ---- transfer ---------------------------------------------------------------------------

    /// Starts a transfer of `size` bytes and returns its id.
    pub fn transfer_start(&mut self, size: u64) -> Result<u64, UcmError> {
        self.require(&[State::Idle, State::Ready])?;
        if size == 0 || size > MAX_TRANSFER {
            return Err(UcmError::IncorrectSize);
        }
        let id = self.next_transfer;
        self.next_transfer += 1;
        let capacity = usize::try_from(size).map_err(|_| UcmError::IncorrectSize)?;
        self.transfers.insert(
            id,
            Transfer {
                expected: size,
                data: Vec::with_capacity(capacity),
                next_block: 1,
                complete: false,
            },
        );
        Ok(id)
    }

    /// Appends block `block` (counted from 1) to transfer `id`.
    pub fn transfer_data(&mut self, id: u64, data: &[u8], block: u32) -> Result<(), UcmError> {
        let t = self
            .transfers
            .get_mut(&id)
            .ok_or(UcmError::UnknownTransfer)?;
        if t.complete {
            return Err(UcmError::InvalidState("transfer already complete".into()));
        }
        if block != t.next_block {
            return Err(UcmError::IncorrectBlock {
                expected: t.next_block,
                got: block,
            });
        }
        if t.data.len() as u64 + data.len() as u64 > t.expected {
            return Err(UcmError::IncorrectSize);
        }
        t.data.extend_from_slice(data);
        t.next_block += 1;
        Ok(())
    }

    /// Completes transfer `id`; all announced bytes must have arrived.
    pub fn transfer_exit(&mut self, id: u64) -> Result<(), UcmError> {
        let t = self
            .transfers
            .get_mut(&id)
            .ok_or(UcmError::UnknownTransfer)?;
        if t.data.len() as u64 != t.expected {
            return Err(UcmError::IncorrectSize);
        }
        t.complete = true;
        Ok(())
    }

    /// Discards transfer `id`.
    pub fn delete_transfer(&mut self, id: u64) -> Result<(), UcmError> {
        self.transfers
            .remove(&id)
            .map(|_| ())
            .ok_or(UcmError::UnknownTransfer)
    }

    // ---- processing -------------------------------------------------------------------------

    /// Verifies the transferred package and unpacks it into the inactive slot.
    pub fn process_swpackage(&mut self, id: u64) -> Result<(), UcmError> {
        self.require(&[State::Idle, State::Ready])?;
        if !self
            .transfers
            .get(&id)
            .ok_or(UcmError::UnknownTransfer)?
            .complete
        {
            return Err(UcmError::InvalidState("transfer not complete".into()));
        }
        let before = self.state;
        self.state = State::Processing;
        let transfer = self
            .transfers
            .remove(&id)
            .ok_or(UcmError::UnknownTransfer)?;
        let result = self.process(&transfer.data);
        self.state = if result.is_ok() || before == State::Ready {
            State::Ready
        } else {
            State::Idle
        };
        result
    }

    fn process(&mut self, bytes: &[u8]) -> Result<(), UcmError> {
        let pkg = SoftwarePackage::parse_verified(bytes, &self.trusted)?;
        let m = &pkg.manifest;
        if self.staged.iter().any(|s| s.name == m.name) {
            return Err(UcmError::InvalidPackage(format!(
                "`{}` is already staged",
                m.name
            )));
        }
        let slot = match self.installed(&m.name) {
            Some((installed, _)) if installed >= m.version => {
                return Err(UcmError::OldVersion {
                    installed: installed.to_string(),
                    offered: m.version.to_string(),
                });
            }
            Some((_, active)) => other(active),
            None => "a",
        };
        let dir = self.cluster_dir(&m.name).join(slot);
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        fs::create_dir_all(&dir)?;
        for (name, data) in &pkg.files {
            fs::write(dir.join(name), data)?;
        }
        self.staged.push(Staged {
            name: m.name.clone(),
            version: m.version,
            slot,
            function_groups: m.function_groups.clone(),
        });
        Ok(())
    }

    /// Drops all staged packages.
    pub fn cancel(&mut self) -> Result<(), UcmError> {
        self.require(&[State::Ready])?;
        for s in std::mem::take(&mut self.staged) {
            let _ = fs::remove_dir_all(self.cluster_dir(&s.name).join(s.slot));
        }
        self.state = State::Idle;
        Ok(())
    }

    // ---- activation -------------------------------------------------------------------------

    fn function_groups(staged: &[Staged]) -> Vec<String> {
        let mut fgs: Vec<String> = staged
            .iter()
            .flat_map(|s| s.function_groups.iter().cloned())
            .collect();
        fgs.sort();
        fgs.dedup();
        fgs
    }

    /// Switches every staged cluster to its new slot.
    pub fn activate(&mut self) -> Result<(), UcmError> {
        self.require(&[State::Ready])?;
        self.state = State::Activating;
        let fgs = Self::function_groups(&self.staged);
        if let Err(e) = self.hooks.prepare(&fgs) {
            self.state = State::Ready;
            return Err(UcmError::Hook(e));
        }
        let staged = std::mem::take(&mut self.staged);
        let mut pending = Vec::new();
        for s in &staged {
            if let Some((v, slot)) = self.installed(&s.name) {
                self.set(
                    &Self::key(&s.name, "prev_version"),
                    Value::Str(v.to_string()),
                )?;
                self.set(&Self::key(&s.name, "prev_slot"), Value::Str(slot.into()))?;
            }
            self.set(
                &Self::key(&s.name, "version"),
                Value::Str(s.version.to_string()),
            )?;
            self.set(&Self::key(&s.name, "slot"), Value::Str(s.slot.into()))?;
            self.set(
                &Self::key(&s.name, "fgs"),
                Value::Str(s.function_groups.join(",")),
            )?;
            pending.push(s.name.clone());
        }
        self.set("pending", Value::Str(pending.join(",")))?;
        self.set("boot_attempts", Value::U64(0))?;
        self.kv.sync()?;
        self.state = State::Verifying;
        if let Err(e) = self.hooks.verify(&fgs) {
            self.state = State::Activated;
            self.rollback()?;
            return Err(UcmError::Hook(e));
        }
        self.state = State::Activated;
        Ok(())
    }

    fn pending_function_groups(&self, pending: &[String]) -> Vec<String> {
        let mut fgs: Vec<String> = pending
            .iter()
            .filter_map(|n| self.kv.get_str(&Self::key(n, "fgs")).ok())
            .flat_map(|s| {
                s.split(',')
                    .filter(|g| !g.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect();
        fgs.sort();
        fgs.dedup();
        fgs
    }

    /// Restores the clusters of the last activation to their previous versions.
    pub fn rollback(&mut self) -> Result<(), UcmError> {
        self.require(&[State::Activated])?;
        self.state = State::RollingBack;
        let pending = self.pending();
        let fgs = self.pending_function_groups(&pending);
        self.hooks.rollback(&fgs).map_err(UcmError::Hook)?;
        for name in &pending {
            let prev_version = self
                .kv
                .get_str(&Self::key(name, "prev_version"))
                .map(str::to_owned);
            let prev_slot = self
                .kv
                .get_str(&Self::key(name, "prev_slot"))
                .map(str::to_owned);
            if let (Ok(v), Ok(slot)) = (prev_version, prev_slot) {
                self.set(&Self::key(name, "version"), Value::Str(v))?;
                self.set(&Self::key(name, "slot"), Value::Str(slot))?;
            } else {
                // Newly installed cluster: rolling back removes it.
                self.remove(&Self::key(name, "version"));
                self.remove(&Self::key(name, "slot"));
            }
        }
        self.kv.sync()?;
        self.state = State::RolledBack;
        Ok(())
    }

    /// Ends the update: commits an activation or cleans up after a rollback.
    pub fn finish(&mut self) -> Result<(), UcmError> {
        self.require(&[State::Activated, State::RolledBack])?;
        self.state = State::CleaningUp;
        for name in self.pending() {
            // The slot that is not active now holds either the old or the rolled-back software.
            if let Some((_, active)) = self.installed(&name) {
                let _ = fs::remove_dir_all(self.cluster_dir(&name).join(other(active)));
            } else {
                let _ = fs::remove_dir_all(self.cluster_dir(&name));
            }
            for field in ["prev_version", "prev_slot", "fgs"] {
                self.remove(&Self::key(&name, field));
            }
        }
        self.remove("pending");
        self.remove("boot_attempts");
        self.kv.sync()?;
        let hook = self.hooks.finish();
        self.state = State::Idle;
        hook.map_err(UcmError::Hook)
    }

    /// Call once at start-up. Counts restarts during an unfinished activation and rolls back once
    /// they exceed the limit. Returns whether a rollback happened.
    pub fn on_startup(&mut self) -> Result<bool, UcmError> {
        if self.pending().is_empty() {
            return Ok(false);
        }
        self.state = State::Activated;
        let attempts = self.kv.get_u64("boot_attempts").unwrap_or(0) + 1;
        self.set("boot_attempts", Value::U64(attempts))?;
        self.kv.sync()?;
        if attempts <= self.max_boot_attempts {
            return Ok(false);
        }
        self.rollback()?;
        self.finish()?;
        Ok(true)
    }

    /// The root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl From<PerError> for UcmError {
    fn from(e: PerError) -> Self {
        Self::Storage(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use ap_crypto::curve25519::Ed25519Keypair;

    use super::*;
    use crate::package::{PackageManifest, SoftwarePackage};

    fn key() -> Ed25519Keypair {
        Ed25519Keypair::from_seed(&[11; 32])
    }

    fn package(name: &str, version: &str, content: &str) -> Vec<u8> {
        SoftwarePackage {
            manifest: PackageManifest {
                name: name.into(),
                version: version.parse().unwrap(),
                function_groups: vec!["FG_1".into()],
            },
            files: vec![("app".into(), content.as_bytes().to_vec())],
        }
        .build(|m| key().sign(m))
        .unwrap()
    }

    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<String>>>);

    impl UpdateHooks for Recorder {
        fn prepare(&mut self, f: &[String]) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("prepare {f:?}"));
            Ok(())
        }
        fn verify(&mut self, f: &[String]) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("verify {f:?}"));
            Ok(())
        }
        fn rollback(&mut self, f: &[String]) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("rollback {f:?}"));
            Ok(())
        }
        fn finish(&mut self) -> Result<(), String> {
            self.0.lock().unwrap().push("finish".into());
            Ok(())
        }
    }

    fn root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ap-ucm-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn upload<H: UpdateHooks>(pm: &mut PackageManager<H>, bytes: &[u8]) -> Result<(), UcmError> {
        let id = pm.transfer_start(bytes.len() as u64)?;
        for (i, chunk) in bytes.chunks(100).enumerate() {
            pm.transfer_data(id, chunk, u32::try_from(i + 1).unwrap())?;
        }
        pm.transfer_exit(id)?;
        pm.process_swpackage(id)
    }

    fn content<H: UpdateHooks>(pm: &PackageManager<H>, name: &str) -> String {
        fs::read_to_string(pm.installed_dir(name).unwrap().join("app")).unwrap()
    }

    #[test]
    fn install_update_and_finish() {
        let dir = root("install");
        let hooks = Recorder::default();
        let mut pm = PackageManager::open(&dir, vec![key().public()], hooks.clone()).unwrap();
        upload(&mut pm, &package("radar", "1.0.0", "v1")).unwrap();
        assert_eq!(pm.state(), State::Ready);
        pm.activate().unwrap();
        assert_eq!(pm.state(), State::Activated);
        assert_eq!(pm.sw_cluster_info()[0].state, "activated");
        pm.finish().unwrap();
        assert_eq!(content(&pm, "radar"), "v1");

        upload(&mut pm, &package("radar", "1.1.0", "v2")).unwrap();
        pm.activate().unwrap();
        pm.finish().unwrap();
        assert_eq!(content(&pm, "radar"), "v2");
        assert_eq!(
            pm.sw_cluster_info(),
            [SwClusterInfo {
                name: "radar".into(),
                version: Version::new(1, 1, 0),
                state: "present"
            }]
        );
        assert_eq!(
            *hooks.0.lock().unwrap(),
            [
                "prepare [\"FG_1\"]",
                "verify [\"FG_1\"]",
                "finish",
                "prepare [\"FG_1\"]",
                "verify [\"FG_1\"]",
                "finish"
            ]
        );
        // The state survives a restart of UCM.
        let pm = PackageManager::open(&dir, vec![key().public()], NoHooks).unwrap();
        assert_eq!(content(&pm, "radar"), "v2");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rollback_restores_the_previous_version() {
        let dir = root("rollback");
        let mut pm = PackageManager::open(&dir, vec![key().public()], NoHooks).unwrap();
        upload(&mut pm, &package("radar", "1.0.0", "v1")).unwrap();
        pm.activate().unwrap();
        pm.finish().unwrap();
        upload(&mut pm, &package("radar", "2.0.0", "v2")).unwrap();
        pm.activate().unwrap();
        assert_eq!(content(&pm, "radar"), "v2");
        pm.rollback().unwrap();
        assert_eq!(pm.state(), State::RolledBack);
        assert_eq!(content(&pm, "radar"), "v1");
        pm.finish().unwrap();
        assert_eq!(pm.sw_cluster_info()[0].version, Version::new(1, 0, 0));
        // Rolling back a first installation removes the cluster.
        upload(&mut pm, &package("lidar", "1.0.0", "l1")).unwrap();
        pm.activate().unwrap();
        pm.rollback().unwrap();
        pm.finish().unwrap();
        assert!(pm.installed_dir("lidar").is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn repeated_restarts_roll_an_unfinished_update_back() {
        let dir = root("boot");
        {
            let mut pm = PackageManager::open(&dir, vec![key().public()], NoHooks).unwrap();
            upload(&mut pm, &package("radar", "1.0.0", "v1")).unwrap();
            pm.activate().unwrap();
            pm.finish().unwrap();
            upload(&mut pm, &package("radar", "1.0.1", "v2")).unwrap();
            pm.activate().unwrap();
            // Power loss before finish.
        }
        for attempt in 1..=3 {
            let mut pm = PackageManager::open(&dir, vec![key().public()], NoHooks).unwrap();
            assert!(!pm.on_startup().unwrap(), "attempt {attempt}");
            assert_eq!(content(&pm, "radar"), "v2");
        }
        let mut pm = PackageManager::open(&dir, vec![key().public()], NoHooks).unwrap();
        assert!(pm.on_startup().unwrap());
        assert_eq!(content(&pm, "radar"), "v1");
        assert_eq!(pm.state(), State::Idle);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn untrusted_old_and_malformed_packages_are_refused() {
        let dir = root("refuse");
        let mut pm = PackageManager::open(&dir, vec![key().public()], NoHooks).unwrap();
        let forged = SoftwarePackage::parse_unverified(&package("radar", "9.0.0", "evil"))
            .unwrap()
            .build(|m| Ed25519Keypair::from_seed(&[66; 32]).sign(m))
            .unwrap();
        assert!(matches!(
            upload(&mut pm, &forged),
            Err(UcmError::AuthenticationFailed)
        ));
        assert_eq!(pm.state(), State::Idle);
        upload(&mut pm, &package("radar", "1.0.0", "v1")).unwrap();
        pm.activate().unwrap();
        pm.finish().unwrap();
        assert!(matches!(
            upload(&mut pm, &package("radar", "1.0.0", "same")),
            Err(UcmError::OldVersion { .. })
        ));
        assert!(matches!(
            upload(&mut pm, &package("radar", "0.9.0", "older")),
            Err(UcmError::OldVersion { .. })
        ));
        assert!(matches!(upload(&mut pm, b"garbage that is not a package at all, but long enough to have a signature tail......."), Err(UcmError::InvalidPackage(_))));
        assert_eq!(content(&pm, "radar"), "v1");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn transfer_rules_and_state_checks() {
        let dir = root("transfer");
        let mut pm = PackageManager::open(&dir, vec![key().public()], NoHooks).unwrap();
        assert!(matches!(pm.transfer_start(0), Err(UcmError::IncorrectSize)));
        let id = pm.transfer_start(10).unwrap();
        assert!(matches!(
            pm.transfer_data(id, &[0; 4], 2),
            Err(UcmError::IncorrectBlock {
                expected: 1,
                got: 2
            })
        ));
        pm.transfer_data(id, &[0; 4], 1).unwrap();
        assert!(matches!(
            pm.transfer_data(id, &[0; 7], 2),
            Err(UcmError::IncorrectSize)
        ));
        assert!(matches!(pm.transfer_exit(id), Err(UcmError::IncorrectSize)));
        assert!(matches!(
            pm.process_swpackage(id),
            Err(UcmError::InvalidState(_))
        ));
        pm.delete_transfer(id).unwrap();
        assert!(matches!(
            pm.transfer_data(id, &[0], 2),
            Err(UcmError::UnknownTransfer)
        ));
        assert!(matches!(pm.activate(), Err(UcmError::InvalidState(_))));
        assert!(matches!(pm.finish(), Err(UcmError::InvalidState(_))));
        assert!(matches!(pm.rollback(), Err(UcmError::InvalidState(_))));
        upload(&mut pm, &package("radar", "1.0.0", "v1")).unwrap();
        pm.cancel().unwrap();
        assert!(pm.installed_dir("radar").is_none());
        fs::remove_dir_all(dir).unwrap();
    }
}
