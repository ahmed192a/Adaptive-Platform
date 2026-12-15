//! The execution manager: function-group states drive process lifecycles.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use ap_core::{AutosarError, Clock, DomainId, SystemClock};

use crate::manifest::{ExecutionManifest, MachineManifest, ManifestError, ProcessSpec};

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitInfo {
    /// Exit code, if the process exited normally.
    pub code: Option<i32>,
    /// Whether it ended with status 0.
    pub success: bool,
}

/// A running process.
pub trait ProcessHandle {
    /// Non-blocking check whether the process has ended.
    fn try_wait(&mut self) -> io::Result<Option<ExitInfo>>;
    /// Asks the process to terminate and waits up to `grace`; forces termination afterwards.
    fn terminate(&mut self, grace: Duration) -> io::Result<ExitInfo>;
}

/// Starts processes by name.
pub trait ProcessLauncher {
    /// The handle type of started processes.
    type Handle: ProcessHandle;
    /// Starts the process described by `spec`.
    fn launch(&mut self, spec: &ProcessSpec) -> io::Result<Self::Handle>;
}

/// Errors of the execution cluster.
#[derive(Debug)]
pub enum ExecError {
    /// The manifests are invalid or inconsistent.
    Manifest(ManifestError),
    /// The function group is not declared.
    UnknownFunctionGroup(String),
    /// The mode is not declared for the function group.
    InvalidState {
        /// The function group.
        function_group: String,
        /// The undeclared mode.
        mode: String,
    },
    /// The process is not running.
    UnknownProcess(String),
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Manifest(e) => write!(f, "invalid manifest: {e}"),
            Self::UnknownFunctionGroup(g) => write!(f, "unknown function group `{g}`"),
            Self::InvalidState {
                function_group,
                mode,
            } => {
                write!(
                    f,
                    "`{mode}` is not a mode of function group `{function_group}`"
                )
            }
            Self::UnknownProcess(p) => write!(f, "process `{p}` is not running"),
        }
    }
}

impl std::error::Error for ExecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Manifest(e) => Some(e),
            _ => None,
        }
    }
}

impl From<ManifestError> for ExecError {
    fn from(e: ManifestError) -> Self {
        Self::Manifest(e)
    }
}

impl AutosarError for ExecError {
    const DOMAIN: DomainId = DomainId(0x8000_0000_0000_0104);
    fn value(&self) -> i32 {
        match self {
            Self::Manifest(_) => 1,
            Self::UnknownFunctionGroup(_) => 2,
            Self::InvalidState { .. } => 3,
            Self::UnknownProcess(_) => 4,
        }
    }
}

/// What a state change did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Transition {
    /// Processes started, in startup order.
    pub started: Vec<String>,
    /// Processes stopped, in shutdown order.
    pub stopped: Vec<String>,
    /// Processes that should run but could not be launched, with the reason.
    pub failed: Vec<(String, String)>,
}

/// Asynchronous happenings reported by [`ExecutionManager::poll`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionEvent {
    /// A process ended with status 0 without being asked to.
    ProcessExited {
        /// Process name.
        process: String,
    },
    /// A process ended abnormally without being asked to: an execution error of its function
    /// group.
    ExecutionError {
        /// Process name.
        process: String,
        /// The function group the process was started for.
        function_group: String,
        /// Exit code, if there was one (`None` when killed by a signal or after a start-up
        /// timeout).
        code: Option<i32>,
    },
    /// A process did not report `Running` within its start-up timeout and was terminated. A
    /// [`Restarted`](Self::Restarted) or [`ExecutionError`](Self::ExecutionError) follows.
    StartupTimeout {
        /// Process name.
        process: String,
        /// The function group it was started for.
        function_group: String,
    },
    /// A process that ended abnormally was started again under its restart policy.
    Restarted {
        /// Process name.
        process: String,
        /// Restarts within the policy's window, this one included.
        attempt: u32,
        /// Exit code of the ended instance, if there was one.
        code: Option<i32>,
    },
}

/// Execution state of a running process (`ara::exec::ExecutionState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionState {
    /// Started, has not reported `Running` yet.
    Starting,
    /// Running.
    Running,
}

struct Running<H> {
    handle: H,
    function_group: String,
    /// The start-up deadline while the process has not reported `Running`; `None` once it has,
    /// or from the start when it has no start-up timeout.
    starting: Option<Duration>,
}

/// Starts and stops processes as function-group states change.
pub struct ExecutionManager<L: ProcessLauncher> {
    machine: MachineManifest,
    processes: Vec<ProcessSpec>,
    launcher: L,
    states: BTreeMap<String, String>,
    running: BTreeMap<String, Running<L::Handle>>,
    grace: Duration,
    clock: Arc<dyn Clock>,
    restarts: BTreeMap<String, VecDeque<Duration>>,
}

impl<L: ProcessLauncher> ExecutionManager<L> {
    /// Creates a manager after checking that the manifests agree with each other.
    ///
    /// Every function group starts in `off` if it declares that mode, otherwise in its first mode.
    pub fn new(
        machine: MachineManifest,
        exec: ExecutionManifest,
        launcher: L,
    ) -> Result<Self, ExecError> {
        exec.validate(&machine)?;
        let states = machine
            .function_groups
            .iter()
            .map(|(name, modes)| {
                let initial = modes
                    .iter()
                    .find(|m| m.as_str() == "off")
                    .or_else(|| modes.first())
                    .cloned()
                    .unwrap_or_default();
                (name.clone(), initial)
            })
            .collect();
        Ok(Self {
            machine,
            processes: exec.processes,
            launcher,
            states,
            running: BTreeMap::new(),
            grace: Duration::from_secs(2),
            clock: Arc::new(SystemClock::new()),
            restarts: BTreeMap::new(),
        })
    }

    /// Uses `clock` for start-up timeouts and restart windows (the system clock by default).
    pub fn set_clock(&mut self, clock: Arc<dyn Clock>) {
        self.clock = clock;
    }

    /// The execution state of a running process.
    #[must_use]
    pub fn execution_state(&self, process: &str) -> Option<ExecutionState> {
        self.running.get(process).map(|r| {
            if r.starting.is_some() {
                ExecutionState::Starting
            } else {
                ExecutionState::Running
            }
        })
    }

    /// Records that `process` reported `Running` (`ReportExecutionState(kRunning)`).
    pub fn report_running(&mut self, process: &str) -> Result<(), ExecError> {
        let r = self
            .running
            .get_mut(process)
            .ok_or_else(|| ExecError::UnknownProcess(process.to_owned()))?;
        r.starting = None;
        Ok(())
    }

    fn spec(&self, name: &str) -> Option<&ProcessSpec> {
        self.processes.iter().find(|p| p.name == name)
    }

    fn grace_for(&self, name: &str) -> Duration {
        self.spec(name)
            .and_then(|s| s.termination_timeout)
            .unwrap_or(self.grace)
    }

    /// Launches `name` for `function_group` and books it as running.
    fn start(&mut self, name: &str, function_group: &str) -> io::Result<()> {
        let spec = self
            .processes
            .iter()
            .find(|p| p.name == name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not in the manifest"))?;
        let handle = self.launcher.launch(spec)?;
        let starting = spec
            .startup_timeout
            .map(|t| self.clock.now().saturating_add(t));
        self.running.insert(
            name.to_owned(),
            Running {
                handle,
                function_group: function_group.to_owned(),
                starting,
            },
        );
        Ok(())
    }

    /// How long processes get to terminate gracefully before being killed.
    pub fn set_grace_period(&mut self, grace: Duration) {
        self.grace = grace;
    }

    /// The current mode of a function group.
    #[must_use]
    pub fn state(&self, function_group: &str) -> Option<&str> {
        self.states.get(function_group).map(String::as_str)
    }

    /// Names of the running processes, sorted.
    #[must_use]
    pub fn running(&self) -> Vec<&str> {
        self.running.keys().map(String::as_str).collect()
    }

    /// The function group a process was started for, if it is running.
    #[must_use]
    pub fn function_group_of(&self, process: &str) -> Option<&str> {
        self.running.get(process).map(|r| r.function_group.as_str())
    }

    /// The function group the machine's lifecycle is tied to (`MachineFG`), if declared.
    #[must_use]
    pub fn is_machine_off(&self) -> bool {
        self.state("MachineFG") == Some("off")
    }

    /// Changes the mode of a function group and starts and stops processes accordingly.
    pub fn set_state(&mut self, function_group: &str, mode: &str) -> Result<Transition, ExecError> {
        let modes = self
            .machine
            .function_groups
            .get(function_group)
            .ok_or_else(|| ExecError::UnknownFunctionGroup(function_group.to_owned()))?;
        if !modes.iter().any(|m| m == mode) {
            return Err(ExecError::InvalidState {
                function_group: function_group.to_owned(),
                mode: mode.to_owned(),
            });
        }
        self.states
            .insert(function_group.to_owned(), mode.to_owned());
        Ok(self.reconcile())
    }

    /// The function group of the first satisfied configuration, if the process should run. A
    /// process belongs to the most specific group it depends on: the first one other than
    /// `MachineFG`, which every process implicitly depends on.
    fn satisfied_group(&self, spec: &ProcessSpec) -> Option<String> {
        spec.configs.iter().find_map(|config| {
            let holds = config.dependencies.iter().all(|d| {
                self.states
                    .get(&d.function_group)
                    .is_some_and(|s| d.modes.contains(s))
            });
            if holds {
                let deps = &config.dependencies;
                deps.iter()
                    .find(|d| d.function_group != "MachineFG")
                    .or_else(|| deps.first())
                    .map(|d| d.function_group.clone())
            } else {
                None
            }
        })
    }

    fn reconcile(&mut self) -> Transition {
        let mut t = Transition::default();
        let wanted: Vec<(String, Option<String>)> = self
            .processes
            .iter()
            .map(|p| (p.name.clone(), self.satisfied_group(p)))
            .collect();

        // Stop in reverse startup order, so dependents go before what they depend on.
        for (name, group) in wanted.iter().rev() {
            if group.is_none() {
                if let Some(mut r) = self.running.remove(name) {
                    // A process that cannot be stopped cleanly is still gone from our books.
                    let _ = r.handle.terminate(self.grace_for(name));
                    t.stopped.push(name.clone());
                }
            }
        }
        for (name, group) in &wanted {
            let Some(group) = group else { continue };
            if self.running.contains_key(name) {
                continue;
            }
            match self.start(name, group) {
                Ok(()) => t.started.push(name.clone()),
                Err(e) => t.failed.push((name.clone(), e.to_string())),
            }
        }
        t
    }

    /// Notices processes that ended on their own and start-up timeouts, restarting processes
    /// whose restart policy allows it. Call regularly.
    pub fn poll(&mut self) -> Vec<ExecutionEvent> {
        let now = self.clock.now();
        let mut ended = Vec::new();
        let mut late = Vec::new();
        for (name, r) in &mut self.running {
            match r.handle.try_wait() {
                Ok(Some(exit)) => ended.push((name.clone(), exit)),
                Ok(None) if r.starting.is_some_and(|deadline| now >= deadline) => {
                    late.push(name.clone());
                }
                Ok(None) => {}
                // The handle is unusable; treat it as an abnormal end.
                Err(_) => ended.push((
                    name.clone(),
                    ExitInfo {
                        code: None,
                        success: false,
                    },
                )),
            }
        }
        let mut events = Vec::new();
        for name in late {
            let grace = self.grace_for(&name);
            let Some(mut r) = self.running.remove(&name) else {
                continue;
            };
            let _ = r.handle.terminate(grace);
            events.push(ExecutionEvent::StartupTimeout {
                process: name.clone(),
                function_group: r.function_group.clone(),
            });
            events.push(self.failed(name, r.function_group, None, now));
        }
        for (name, exit) in ended {
            let Some(r) = self.running.remove(&name) else {
                continue;
            };
            events.push(if exit.success {
                ExecutionEvent::ProcessExited { process: name }
            } else {
                self.failed(name, r.function_group, exit.code, now)
            });
        }
        events
    }

    /// Restarts an abnormally ended process if its policy allows, else reports the error.
    fn failed(
        &mut self,
        name: String,
        function_group: String,
        code: Option<i32>,
        now: Duration,
    ) -> ExecutionEvent {
        let policy = self.spec(&name).map(|s| s.restart).unwrap_or_default();
        let history = self.restarts.entry(name.clone()).or_default();
        while history
            .front()
            .is_some_and(|t| now.saturating_sub(*t) >= policy.window)
        {
            history.pop_front();
        }
        let budget_left = history.len() < policy.attempts as usize;
        if budget_left && self.start(&name, &function_group).is_ok() {
            let history = self.restarts.entry(name.clone()).or_default();
            history.push_back(now);
            return ExecutionEvent::Restarted {
                process: name,
                attempt: u32::try_from(history.len()).unwrap_or(u32::MAX),
                code,
            };
        }
        ExecutionEvent::ExecutionError {
            process: name,
            function_group,
            code,
        }
    }

    /// Stops every process (reverse startup order) and returns their names.
    pub fn shutdown(&mut self) -> Vec<String> {
        let mut stopped = Vec::new();
        for spec in self.processes.iter().rev() {
            if let Some(mut r) = self.running.remove(&spec.name) {
                let _ = r
                    .handle
                    .terminate(spec.termination_timeout.unwrap_or(self.grace));
                stopped.push(spec.name.clone());
            }
        }
        stopped
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;
    use crate::manifest::tests::{EXEC, MACHINE};

    #[derive(Default)]
    struct World {
        /// Pending exit status per live process name.
        exits: BTreeMap<String, Option<ExitInfo>>,
        log: Vec<String>,
        refuse: Vec<String>,
        graces: Vec<(String, Duration)>,
    }

    struct FakeHandle {
        name: String,
        world: Rc<RefCell<World>>,
    }

    impl ProcessHandle for FakeHandle {
        fn try_wait(&mut self) -> io::Result<Option<ExitInfo>> {
            Ok(self.world.borrow().exits.get(&self.name).copied().flatten())
        }
        fn terminate(&mut self, grace: Duration) -> io::Result<ExitInfo> {
            let mut w = self.world.borrow_mut();
            w.log.push(format!("stop {}", self.name));
            w.graces.push((self.name.clone(), grace));
            w.exits.remove(&self.name);
            Ok(ExitInfo {
                code: Some(0),
                success: true,
            })
        }
    }

    struct FakeLauncher(Rc<RefCell<World>>);

    impl ProcessLauncher for FakeLauncher {
        type Handle = FakeHandle;
        fn launch(&mut self, spec: &ProcessSpec) -> io::Result<FakeHandle> {
            let name = spec.name.as_str();
            let mut w = self.0.borrow_mut();
            if w.refuse.iter().any(|n| n == name) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no such executable",
                ));
            }
            w.log.push(format!("start {name}"));
            w.exits.insert(name.to_owned(), None);
            Ok(FakeHandle {
                name: name.to_owned(),
                world: Rc::clone(&self.0),
            })
        }
    }

    fn manager() -> (ExecutionManager<FakeLauncher>, Rc<RefCell<World>>) {
        manager_with(EXEC)
    }

    fn manager_with(exec: &str) -> (ExecutionManager<FakeLauncher>, Rc<RefCell<World>>) {
        let world = Rc::new(RefCell::new(World::default()));
        let em = ExecutionManager::new(
            MachineManifest::parse(MACHINE).unwrap(),
            ExecutionManifest::parse(exec).unwrap(),
            FakeLauncher(Rc::clone(&world)),
        )
        .unwrap();
        (em, world)
    }

    fn crash(world: &Rc<RefCell<World>>, name: &str, code: i32) {
        world.borrow_mut().exits.insert(
            name.into(),
            Some(ExitInfo {
                code: Some(code),
                success: false,
            }),
        );
    }

    /// `SD` with extra manifest members.
    fn sd_with(members: &str) -> String {
        EXEC.replace(
            r#""Process_name": "SD","#,
            &format!(r#""Process_name": "SD", {members},"#),
        )
    }

    #[test]
    fn function_groups_start_in_off() {
        let (em, _) = manager();
        assert_eq!(em.state("MachineFG"), Some("off"));
        assert_eq!(em.state("FG_1"), Some("off"));
        let running = em.running();
        assert!(running.is_empty(), "{running:?}");
        assert!(em.is_machine_off());
    }

    #[test]
    fn states_start_and_stop_processes() {
        let (mut em, _) = manager();
        let t = em.set_state("MachineFG", "Starting-up").unwrap();
        assert_eq!(t.started, ["SD"]);
        assert_eq!(em.running(), ["SD"]);

        // `ota` needs both MachineFG=Running and FG_1=on.
        let t = em.set_state("MachineFG", "Running").unwrap();
        assert!(t.started.is_empty() && t.stopped.is_empty());
        let t = em.set_state("FG_1", "on").unwrap();
        assert_eq!(t.started, ["ota"]);
        assert_eq!(
            em.function_group_of("ota"),
            Some("FG_1"),
            "the most specific group"
        );
        assert_eq!(em.function_group_of("SD"), Some("MachineFG"));

        let t = em.set_state("FG_1", "off").unwrap();
        assert_eq!(t.stopped, ["ota"]);
        let t = em.set_state("MachineFG", "off").unwrap();
        assert_eq!(t.stopped, ["SD"]);
        assert!(em.is_machine_off());
    }

    #[test]
    fn shutdown_stops_in_reverse_startup_order() {
        let (mut em, world) = manager();
        em.set_state("MachineFG", "Running").unwrap();
        em.set_state("FG_1", "on").unwrap();
        world.borrow_mut().log.clear();
        assert_eq!(em.shutdown(), ["ota", "SD"]);
        assert_eq!(world.borrow().log, ["stop ota", "stop SD"]);
    }

    #[test]
    fn invalid_requests_change_nothing() {
        let (mut em, _) = manager();
        assert!(matches!(
            em.set_state("Nope", "on"),
            Err(ExecError::UnknownFunctionGroup(_))
        ));
        assert!(matches!(
            em.set_state("FG_1", "blink"),
            Err(ExecError::InvalidState { .. })
        ));
        assert_eq!(em.state("FG_1"), Some("off"));
    }

    #[test]
    fn launch_failures_are_reported_not_fatal() {
        let (mut em, world) = manager();
        world.borrow_mut().refuse.push("SD".into());
        let t = em.set_state("MachineFG", "Starting-up").unwrap();
        let started = &t.started;
        assert!(started.is_empty(), "{started:?}");
        assert_eq!(t.failed.len(), 1);
        assert_eq!(t.failed[0].0, "SD");
        // The next state change retries it.
        world.borrow_mut().refuse.clear();
        let t = em.set_state("MachineFG", "Running").unwrap();
        assert_eq!(t.started, ["SD"]);
    }

    #[test]
    fn crashes_become_execution_errors_and_clean_exits_do_not() {
        let (mut em, world) = manager();
        em.set_state("MachineFG", "Running").unwrap();
        em.set_state("FG_1", "on").unwrap();
        let events = em.poll();
        assert!(events.is_empty(), "{events:?}");

        world.borrow_mut().exits.insert(
            "SD".into(),
            Some(ExitInfo {
                code: Some(139),
                success: false,
            }),
        );
        world.borrow_mut().exits.insert(
            "ota".into(),
            Some(ExitInfo {
                code: Some(0),
                success: true,
            }),
        );
        let events = em.poll();
        assert_eq!(
            events,
            [
                ExecutionEvent::ExecutionError {
                    process: "SD".into(),
                    function_group: "MachineFG".into(),
                    code: Some(139)
                },
                ExecutionEvent::ProcessExited {
                    process: "ota".into()
                },
            ],
            "events are reported in process-name order"
        );
        let running = em.running();
        assert!(running.is_empty(), "{running:?}");
        let events = em.poll();
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn startup_timeout_needs_a_running_report() {
        let (mut em, world) = manager_with(&sd_with(r#""Startup_timeout_ms": 500"#));
        let clock = Arc::new(ap_core::ManualClock::new());
        em.set_clock(clock.clone());
        em.set_state("MachineFG", "Running").unwrap();
        assert_eq!(em.execution_state("SD"), Some(ExecutionState::Starting));
        clock.advance(Duration::from_millis(400));
        let events = em.poll();
        assert!(events.is_empty(), "{events:?}");
        em.report_running("SD").unwrap();
        assert_eq!(em.execution_state("SD"), Some(ExecutionState::Running));
        clock.advance(Duration::from_secs(5));
        assert!(em.poll().is_empty(), "a reported process never times out");
        assert!(matches!(
            em.report_running("ota"),
            Err(ExecError::UnknownProcess(_))
        ));

        // Started again without reporting: terminated after the timeout.
        em.set_state("MachineFG", "off").unwrap();
        em.set_state("MachineFG", "Running").unwrap();
        clock.advance(Duration::from_millis(500));
        assert_eq!(
            em.poll(),
            [
                ExecutionEvent::StartupTimeout {
                    process: "SD".into(),
                    function_group: "MachineFG".into()
                },
                ExecutionEvent::ExecutionError {
                    process: "SD".into(),
                    function_group: "MachineFG".into(),
                    code: None
                },
            ]
        );
        let running = em.running();
        assert!(running.is_empty(), "{running:?}");
        assert_eq!(
            world.borrow().log.last().map(String::as_str),
            Some("stop SD")
        );
    }

    #[test]
    fn restart_policy_restarts_within_its_budget() {
        let (mut em, world) = manager_with(&sd_with(
            r#""Restart": {"Attempts": 2, "Window_ms": 10000}, "Termination_timeout_ms": 250"#,
        ));
        let clock = Arc::new(ap_core::ManualClock::new());
        em.set_clock(clock.clone());
        em.set_state("MachineFG", "Running").unwrap();
        for attempt in 1..=2 {
            crash(&world, "SD", 1);
            assert_eq!(
                em.poll(),
                [ExecutionEvent::Restarted {
                    process: "SD".into(),
                    attempt,
                    code: Some(1)
                }]
            );
            assert_eq!(em.running(), ["SD"]);
            clock.advance(Duration::from_secs(1));
        }
        crash(&world, "SD", 1);
        assert!(matches!(
            em.poll().as_slice(),
            [ExecutionEvent::ExecutionError { .. }]
        ));
        assert!(em.running().is_empty(), "the budget is spent");

        // The window slides: after 10 s the budget is back.
        clock.advance(Duration::from_secs(10));
        em.set_state("MachineFG", "Starting-up").unwrap();
        crash(&world, "SD", 2);
        assert!(matches!(
            em.poll().as_slice(),
            [ExecutionEvent::Restarted { attempt: 1, .. }]
        ));

        em.set_state("MachineFG", "off").unwrap();
        assert_eq!(
            world.borrow().graces.last(),
            Some(&("SD".to_owned(), Duration::from_millis(250))),
            "the process's termination timeout is used"
        );
    }

    #[test]
    fn inconsistent_manifests_are_rejected_up_front() {
        let world = Rc::new(RefCell::new(World::default()));
        let result = ExecutionManager::new(
            MachineManifest::parse(MACHINE).unwrap(),
            ExecutionManifest::parse(&EXEC.replace("FG_1", "FG_7")).unwrap(),
            FakeLauncher(world),
        );
        assert!(matches!(result, Err(ExecError::Manifest(_))));
    }
}
