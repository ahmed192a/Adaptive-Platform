//! State management.
//!
//! The [`StateManager`] decides which mode each function group should be in and asks execution
//! management to switch, through any [`StateControl`] (the EM control socket in production, a
//! fake in tests). It
//!
//! * brings the machine up (`MachineFG`: `Starting-up`, then `Running`) and down;
//! * recovers from execution errors and expired supervisions according to a [`RecoveryPolicy`],
//!   with a restart budget per function group after which it escalates;
//! * runs update sessions for Update and Configuration Management (`RequestUpdateSession`,
//!   `PrepareUpdate`, `VerifyUpdate`, `PrepareRollback`, `StopUpdateSession`, `ResetMachine`).
//!
//! [`service`] exposes these operations as a SOME/IP service.

pub mod service;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use ap_core::{AutosarError, Clock, DomainId};

/// The function group that represents the whole machine.
pub const MACHINE_FG: &str = "MachineFG";

/// Switches function-group modes.
pub trait StateControl: Send {
    /// Requests `mode` for `function_group`.
    fn set_state(&mut self, function_group: &str, mode: &str) -> Result<(), String>;
    /// Reads the current mode.
    fn get_state(&mut self, function_group: &str) -> Result<String, String>;
}

impl StateControl for ap_exec::control::StateClient {
    fn set_state(&mut self, function_group: &str, mode: &str) -> Result<(), String> {
        ap_exec::control::StateClient::set_state(self, function_group, mode)
    }
    fn get_state(&mut self, function_group: &str) -> Result<String, String> {
        ap_exec::control::StateClient::get_state(self, function_group)
    }
}

/// Errors of state management.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmError {
    /// Execution management refused or failed the request.
    Control(String),
    /// An update session is already running.
    Busy,
    /// The operation needs an update session.
    NoUpdateSession,
    /// The function group is being updated and cannot be switched now.
    UnderUpdate(String),
}

impl fmt::Display for SmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Control(e) => write!(f, "execution management: {e}"),
            Self::Busy => f.write_str("an update session is already active"),
            Self::NoUpdateSession => f.write_str("no update session is active"),
            Self::UnderUpdate(fg) => write!(f, "function group `{fg}` is being updated"),
        }
    }
}

impl std::error::Error for SmError {}

impl AutosarError for SmError {
    const DOMAIN: DomainId = DomainId(0x8000_0000_0000_0106);
    fn value(&self) -> i32 {
        match self {
            Self::Control(_) => 1,
            Self::Busy => 2,
            Self::NoUpdateSession => 3,
            Self::UnderUpdate(_) => 4,
        }
    }
}

/// What to do when a function group reports a failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Request the current mode again, which restarts the processes that died.
    RestartProcesses,
    /// Switch the group off and back to its mode, restarting every process in it.
    RestartFunctionGroup,
    /// Switch the group to a fixed mode.
    SwitchTo(String),
    /// Restart the machine (`MachineFG` to `restart`).
    RestartMachine,
    /// Only report.
    Ignore,
}

/// How failures are handled.
#[derive(Debug, Clone)]
pub struct RecoveryPolicy {
    /// Action per function group; groups not listed use `default`.
    pub actions: BTreeMap<String, RecoveryAction>,
    /// Action for groups not listed.
    pub default: RecoveryAction,
    /// Recoveries allowed per group within `window` before escalating.
    pub max_recoveries: u32,
    /// Window for counting recoveries.
    pub window: Duration,
    /// Action once the budget is exhausted.
    pub escalation: RecoveryAction,
    /// Action once the budget of `MachineFG` is exhausted. Defaults to only reporting, so a
    /// failing platform process does not power the machine off.
    pub machine_escalation: RecoveryAction,
}

impl Default for RecoveryPolicy {
    fn default() -> Self {
        Self {
            actions: BTreeMap::new(),
            default: RecoveryAction::RestartProcesses,
            max_recoveries: 3,
            window: Duration::from_secs(60),
            escalation: RecoveryAction::SwitchTo("off".into()),
            machine_escalation: RecoveryAction::Ignore,
        }
    }
}

/// What a recovery did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The action was applied.
    Recovered {
        /// Function group.
        function_group: String,
        /// Applied action.
        action: RecoveryAction,
    },
    /// The budget was exhausted and the escalation action was applied.
    Escalated {
        /// Function group.
        function_group: String,
        /// Applied action.
        action: RecoveryAction,
    },
    /// Nothing was done (ignored, or the group is being updated).
    Skipped(String),
    /// The action failed.
    Failed(String),
}

impl fmt::Display for RecoveryAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RestartProcesses => f.write_str("restart its processes"),
            Self::RestartFunctionGroup => f.write_str("restart the function group"),
            Self::SwitchTo(mode) => write!(f, "switch to {mode}"),
            Self::RestartMachine => f.write_str("restart the machine"),
            Self::Ignore => f.write_str("ignore"),
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Recovered {
                function_group,
                action,
            } => write!(f, "recovered {function_group}: {action}"),
            Self::Escalated {
                function_group,
                action,
            } => write!(f, "recovery budget of {function_group} exhausted: {action}"),
            Self::Skipped(why) => write!(f, "no recovery: {why}"),
            Self::Failed(why) => write!(f, "recovery failed: {why}"),
        }
    }
}

#[derive(Debug, Default)]
struct UpdateSession {
    /// Mode of each prepared group before it was switched off.
    previous: HashMap<String, String>,
}

/// The state manager.
pub struct StateManager<C: StateControl> {
    control: C,
    clock: Arc<dyn Clock>,
    policy: RecoveryPolicy,
    recoveries: HashMap<String, VecDeque<Duration>>,
    supervisions: HashMap<String, String>,
    session: Option<UpdateSession>,
}

impl<C: StateControl> fmt::Debug for StateManager<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StateManager")
            .field("update_session", &self.session.is_some())
            .finish_non_exhaustive()
    }
}

impl<C: StateControl> StateManager<C> {
    /// A state manager using `control` to talk to execution management.
    pub fn new(control: C, clock: Arc<dyn Clock>, policy: RecoveryPolicy) -> Self {
        Self {
            control,
            clock,
            policy,
            recoveries: HashMap::new(),
            supervisions: HashMap::new(),
            session: None,
        }
    }

    /// Declares that supervision `name` watches a process of `function_group`.
    pub fn map_supervision(&mut self, name: &str, function_group: &str) {
        self.supervisions
            .insert(name.to_owned(), function_group.to_owned());
    }

    fn set(&mut self, fg: &str, mode: &str) -> Result<(), SmError> {
        self.control.set_state(fg, mode).map_err(SmError::Control)
    }

    /// Brings the machine up.
    pub fn startup(&mut self) -> Result<(), SmError> {
        self.set(MACHINE_FG, "Starting-up")?;
        self.set(MACHINE_FG, "Running")
    }

    /// Brings the machine down.
    pub fn shutdown(&mut self) -> Result<(), SmError> {
        self.set(MACHINE_FG, "Shuttingdown")?;
        self.set(MACHINE_FG, "off")
    }

    /// The current mode of a function group.
    pub fn state(&mut self, fg: &str) -> Result<String, SmError> {
        self.control.get_state(fg).map_err(SmError::Control)
    }

    /// Requests a mode on behalf of an application (`TriggerIn`). Refused for groups under update.
    pub fn request(&mut self, fg: &str, mode: &str) -> Result<(), SmError> {
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.previous.contains_key(fg))
        {
            return Err(SmError::UnderUpdate(fg.to_owned()));
        }
        self.set(fg, mode)
    }

    /// Handles an execution error reported by execution management.
    pub fn on_execution_error(&mut self, process: &str, function_group: &str) -> Outcome {
        let _ = process;
        self.recover(function_group, false)
    }

    /// Handles an expired supervision from platform health management. The supervised process
    /// is still running (it hangs or misbehaves), so `RestartProcesses` restarts the whole
    /// function group: requesting the current mode again would leave the process as it is.
    pub fn on_supervision_expired(&mut self, supervision: &str) -> Outcome {
        match self.supervisions.get(supervision).cloned() {
            Some(fg) => self.recover(&fg, true),
            None => Outcome::Skipped(format!(
                "supervision `{supervision}` is not mapped to a function group"
            )),
        }
    }

    fn recover(&mut self, fg: &str, process_alive: bool) -> Outcome {
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.previous.contains_key(fg))
        {
            return Outcome::Skipped(format!("`{fg}` is being updated"));
        }
        let now = self.clock.now();
        let window = self.policy.window;
        let history = self.recoveries.entry(fg.to_owned()).or_default();
        while history
            .front()
            .is_some_and(|t| now.saturating_sub(*t) >= window)
        {
            history.pop_front();
        }
        let exhausted = history.len() >= self.policy.max_recoveries as usize;
        history.push_back(now);
        let action = if exhausted && fg == MACHINE_FG {
            self.policy.machine_escalation.clone()
        } else if exhausted {
            self.policy.escalation.clone()
        } else {
            match self.policy.actions.get(fg).unwrap_or(&self.policy.default) {
                RecoveryAction::RestartProcesses if process_alive => {
                    RecoveryAction::RestartFunctionGroup
                }
                other => other.clone(),
            }
        };
        if let Err(e) = self.apply(fg, &action) {
            return Outcome::Failed(e.to_string());
        }
        let function_group = fg.to_owned();
        if exhausted {
            Outcome::Escalated {
                function_group,
                action,
            }
        } else if action == RecoveryAction::Ignore {
            Outcome::Skipped(format!("recovery for `{fg}` is disabled"))
        } else {
            Outcome::Recovered {
                function_group,
                action,
            }
        }
    }

    fn apply(&mut self, fg: &str, action: &RecoveryAction) -> Result<(), SmError> {
        match action {
            RecoveryAction::RestartProcesses => {
                let mode = self.state(fg)?;
                self.set(fg, &mode)
            }
            RecoveryAction::RestartFunctionGroup => {
                let mode = self.state(fg)?;
                self.set(fg, "off")?;
                self.set(fg, &mode)
            }
            RecoveryAction::SwitchTo(mode) => self.set(fg, mode),
            RecoveryAction::RestartMachine => self.set(MACHINE_FG, "restart"),
            RecoveryAction::Ignore => Ok(()),
        }
    }

    /// Starts an update session.
    pub fn request_update_session(&mut self) -> Result<(), SmError> {
        if self.session.is_some() {
            return Err(SmError::Busy);
        }
        self.session = Some(UpdateSession::default());
        Ok(())
    }

    fn session_mut(&mut self) -> Result<&mut UpdateSession, SmError> {
        self.session.as_mut().ok_or(SmError::NoUpdateSession)
    }

    /// Switches the groups to be updated off, remembering their modes.
    pub fn prepare_update(&mut self, groups: &[String]) -> Result<(), SmError> {
        self.session_mut()?;
        for fg in groups {
            let mode = self.state(fg)?;
            self.set(fg, "off")?;
            self.session_mut()?
                .previous
                .entry(fg.clone())
                .or_insert(mode);
        }
        Ok(())
    }

    /// Starts the updated groups again in their previous modes so the new software can be checked.
    pub fn verify_update(&mut self, groups: &[String]) -> Result<(), SmError> {
        let modes: Vec<(String, String)> = {
            let session = self.session_mut()?;
            groups
                .iter()
                .filter_map(|g| session.previous.get(g).map(|m| (g.clone(), m.clone())))
                .collect()
        };
        for (fg, mode) in modes {
            self.set(&fg, &mode)?;
        }
        Ok(())
    }

    /// Switches the groups off again before a rollback.
    pub fn prepare_rollback(&mut self, groups: &[String]) -> Result<(), SmError> {
        self.prepare_update(groups)
    }

    /// Ends the session and restores every group to its previous mode.
    pub fn stop_update_session(&mut self) -> Result<(), SmError> {
        let session = self.session.take().ok_or(SmError::NoUpdateSession)?;
        let mut restore: Vec<_> = session.previous.into_iter().collect();
        restore.sort();
        for (fg, mode) in restore {
            self.set(&fg, &mode)?;
        }
        Ok(())
    }

    /// Whether an update session is active.
    #[must_use]
    pub fn in_update_session(&self) -> bool {
        self.session.is_some()
    }

    /// Restarts the machine.
    pub fn reset_machine(&mut self) -> Result<(), SmError> {
        self.set(MACHINE_FG, "restart")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use ap_core::ManualClock;

    use super::*;

    #[derive(Default, Clone)]
    struct FakeEm {
        states: Arc<Mutex<BTreeMap<String, String>>>,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl StateControl for FakeEm {
        fn set_state(&mut self, fg: &str, mode: &str) -> Result<(), String> {
            if mode == "invalid" {
                return Err("invalid mode".into());
            }
            self.log.lock().unwrap().push(format!("{fg}/{mode}"));
            self.states.lock().unwrap().insert(fg.into(), mode.into());
            Ok(())
        }
        fn get_state(&mut self, fg: &str) -> Result<String, String> {
            Ok(self
                .states
                .lock()
                .unwrap()
                .get(fg)
                .cloned()
                .unwrap_or_else(|| "off".into()))
        }
    }

    fn sm(policy: RecoveryPolicy) -> (StateManager<FakeEm>, FakeEm, Arc<ManualClock>) {
        let em = FakeEm::default();
        let clock = Arc::new(ManualClock::new());
        (
            StateManager::new(em.clone(), clock.clone(), policy),
            em,
            clock,
        )
    }

    fn log(em: &FakeEm) -> Vec<String> {
        std::mem::take(&mut *em.log.lock().unwrap())
    }

    #[test]
    fn startup_and_shutdown_sequences() {
        let (mut sm, em, _) = sm(RecoveryPolicy::default());
        sm.startup().unwrap();
        assert_eq!(log(&em), ["MachineFG/Starting-up", "MachineFG/Running"]);
        sm.shutdown().unwrap();
        assert_eq!(log(&em), ["MachineFG/Shuttingdown", "MachineFG/off"]);
    }

    #[test]
    fn errors_restart_processes_until_the_budget_is_spent() {
        let (mut sm, em, clock) = sm(RecoveryPolicy::default());
        sm.request("FG_1", "on").unwrap();
        log(&em);
        for _ in 0..3 {
            assert!(matches!(
                sm.on_execution_error("ota", "FG_1"),
                Outcome::Recovered { .. }
            ));
        }
        assert_eq!(log(&em), ["FG_1/on", "FG_1/on", "FG_1/on"]);
        assert_eq!(
            sm.on_execution_error("ota", "FG_1"),
            Outcome::Escalated {
                function_group: "FG_1".into(),
                action: RecoveryAction::SwitchTo("off".into())
            }
        );
        assert_eq!(log(&em), ["FG_1/off"]);
        // The window slides: old recoveries stop counting.
        clock.advance(Duration::from_secs(61));
        sm.request("FG_1", "on").unwrap();
        assert!(matches!(
            sm.on_execution_error("ota", "FG_1"),
            Outcome::Recovered { .. }
        ));
    }

    #[test]
    fn the_machine_is_not_switched_off_by_escalation() {
        let (mut sm, em, _) = sm(RecoveryPolicy::default());
        sm.startup().unwrap();
        log(&em);
        for _ in 0..3 {
            sm.on_execution_error("SD", MACHINE_FG);
        }
        assert_eq!(
            sm.on_execution_error("SD", MACHINE_FG),
            Outcome::Escalated {
                function_group: MACHINE_FG.into(),
                action: RecoveryAction::Ignore
            }
        );
        assert_eq!(
            log(&em),
            [
                "MachineFG/Running",
                "MachineFG/Running",
                "MachineFG/Running"
            ]
        );
    }

    #[test]
    fn per_group_actions() {
        let mut policy = RecoveryPolicy::default();
        policy
            .actions
            .insert("FG_2".into(), RecoveryAction::RestartFunctionGroup);
        policy.actions.insert("FG_3".into(), RecoveryAction::Ignore);
        policy
            .actions
            .insert("FG_4".into(), RecoveryAction::RestartMachine);
        let (mut sm, em, _) = sm(policy);
        sm.request("FG_2", "on").unwrap();
        log(&em);
        sm.on_execution_error("p", "FG_2");
        assert_eq!(log(&em), ["FG_2/off", "FG_2/on"]);
        assert!(matches!(
            sm.on_execution_error("p", "FG_3"),
            Outcome::Skipped(_)
        ));
        let calls = log(&em);
        assert!(calls.is_empty(), "{calls:?}");
        sm.on_execution_error("p", "FG_4");
        assert_eq!(log(&em), ["MachineFG/restart"]);
    }

    #[test]
    fn supervision_expiry_uses_the_mapping() {
        let (mut sm, em, _) = sm(RecoveryPolicy::default());
        sm.map_supervision("radar_alive", "FG_1");
        sm.request("FG_1", "on").unwrap();
        log(&em);
        assert_eq!(
            sm.on_supervision_expired("radar_alive"),
            Outcome::Recovered {
                function_group: "FG_1".into(),
                action: RecoveryAction::RestartFunctionGroup
            }
        );
        assert_eq!(
            log(&em),
            ["FG_1/off", "FG_1/on"],
            "the hanging process is restarted with its group"
        );
        assert!(matches!(
            sm.on_supervision_expired("unknown"),
            Outcome::Skipped(_)
        ));
    }

    #[test]
    fn update_session_switches_groups_and_restores_them() {
        let (mut sm, em, _) = sm(RecoveryPolicy::default());
        sm.request("FG_1", "on").unwrap();
        log(&em);
        assert_eq!(
            sm.prepare_update(&["FG_1".into()]),
            Err(SmError::NoUpdateSession)
        );
        sm.request_update_session().unwrap();
        assert_eq!(sm.request_update_session(), Err(SmError::Busy));
        sm.prepare_update(&["FG_1".into()]).unwrap();
        assert_eq!(log(&em), ["FG_1/off"]);
        // Groups under update are protected from applications and recovery.
        assert_eq!(
            sm.request("FG_1", "on"),
            Err(SmError::UnderUpdate("FG_1".into()))
        );
        assert!(matches!(
            sm.on_execution_error("p", "FG_1"),
            Outcome::Skipped(_)
        ));
        sm.verify_update(&["FG_1".into()]).unwrap();
        assert_eq!(log(&em), ["FG_1/on"]);
        sm.prepare_rollback(&["FG_1".into()]).unwrap();
        assert_eq!(log(&em), ["FG_1/off"]);
        sm.stop_update_session().unwrap();
        assert_eq!(log(&em), ["FG_1/on"]);
        assert!(!sm.in_update_session());
        assert_eq!(sm.stop_update_session(), Err(SmError::NoUpdateSession));
    }

    #[test]
    fn control_failures_are_reported() {
        let (mut sm, _, _) = sm(RecoveryPolicy {
            default: RecoveryAction::SwitchTo("invalid".into()),
            ..RecoveryPolicy::default()
        });
        assert!(matches!(
            sm.on_execution_error("p", "FG_1"),
            Outcome::Failed(_)
        ));
        assert_eq!(
            sm.request("FG_1", "invalid"),
            Err(SmError::Control("invalid mode".into()))
        );
    }
}
