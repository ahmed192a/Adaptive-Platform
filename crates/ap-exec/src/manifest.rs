//! Machine and execution manifests.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use ap_core::json::{Json, JsonError};

/// Why a manifest could not be loaded.
#[derive(Debug, Clone, PartialEq)]
pub enum ManifestError {
    /// The file is not valid JSON.
    Json(JsonError),
    /// A required member is absent or has the wrong JSON type.
    Missing(&'static str),
    /// A name appears twice where names must be unique.
    Duplicate(String),
    /// A dependency names a function group the machine manifest does not declare.
    UnknownFunctionGroup(String),
    /// A dependency names a mode its function group does not declare.
    UnknownMode {
        /// The function group.
        function_group: String,
        /// The undeclared mode.
        mode: String,
    },
    /// A value is out of range or inconsistent.
    Invalid(String),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(e) => e.fmt(f),
            Self::Missing(what) => write!(f, "manifest is missing `{what}`"),
            Self::Duplicate(n) => write!(f, "`{n}` is declared more than once"),
            Self::UnknownFunctionGroup(g) => write!(f, "unknown function group `{g}`"),
            Self::UnknownMode {
                function_group,
                mode,
            } => {
                write!(f, "function group `{function_group}` has no mode `{mode}`")
            }
            Self::Invalid(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for ManifestError {}

impl From<JsonError> for ManifestError {
    fn from(e: JsonError) -> Self {
        Self::Json(e)
    }
}

fn str_member<'a>(j: &'a Json, key: &'static str) -> Result<&'a str, ManifestError> {
    j.get(key)
        .and_then(Json::as_str)
        .ok_or(ManifestError::Missing(key))
}

fn array_member<'a>(j: &'a Json, key: &'static str) -> Result<&'a [Json], ManifestError> {
    j.get(key)
        .and_then(Json::as_array)
        .ok_or(ManifestError::Missing(key))
}

/// Function groups and their declared modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineManifest {
    /// Manifest id.
    pub id: String,
    /// Function group name to its modes, in declaration order. The first mode is the initial one.
    pub function_groups: BTreeMap<String, Vec<String>>,
}

impl MachineManifest {
    /// Parses a machine manifest from JSON text.
    pub fn parse(text: &str) -> Result<Self, ManifestError> {
        let root = Json::parse(text)?;
        let m = root
            .get("Machine_manifest")
            .ok_or(ManifestError::Missing("Machine_manifest"))?;
        let id = str_member(m, "Machine_manifest_id")?.to_owned();
        let mut function_groups = BTreeMap::new();
        for g in array_member(m, "Mode_declaration_group")? {
            let name = str_member(g, "Function_group_name")?.to_owned();
            let modes = array_member(g, "Mode_declarations")?
                .iter()
                .map(|d| str_member(d, "Mode").map(str::to_owned))
                .collect::<Result<Vec<_>, _>>()?;
            if function_groups.insert(name.clone(), modes).is_some() {
                return Err(ManifestError::Duplicate(name));
            }
        }
        Ok(Self {
            id,
            function_groups,
        })
    }
}

/// A condition on one function group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    /// The function group.
    pub function_group: String,
    /// The modes in which the condition holds.
    pub modes: Vec<String>,
}

/// One way a process may be started: all its dependencies must hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupConfig {
    /// Conditions that must all hold (logical AND).
    pub dependencies: Vec<Dependency>,
}

/// Linux scheduling policies (`chrt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulingPolicy {
    /// `SCHED_OTHER`, the default time-sharing policy.
    Other,
    /// `SCHED_FIFO` real-time.
    Fifo,
    /// `SCHED_RR` real-time.
    RoundRobin,
    /// `SCHED_BATCH`.
    Batch,
    /// `SCHED_IDLE`.
    Idle,
}

/// A scheduling policy and its priority (1-99 for the real-time policies, 0 otherwise).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scheduling {
    /// The policy.
    pub policy: SchedulingPolicy,
    /// The static priority.
    pub priority: u8,
}

/// Resources granted to a process (`Resources` in the manifest).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceLimits {
    /// Nice value, -20 to 19.
    pub nice: Option<i8>,
    /// CPUs the process may run on (empty: all).
    pub cpu_affinity: Vec<u16>,
    /// Scheduling policy and priority.
    pub scheduling: Option<Scheduling>,
    /// Memory limit in bytes (cgroup `memory.max`, or the address-space limit without cgroups).
    pub memory_limit: Option<u64>,
    /// CPU time in percent of one CPU (cgroup `cpu.max`).
    pub cpu_quota_percent: Option<u32>,
}

impl ResourceLimits {
    /// Whether any limit is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Restarts execution management performs on its own before it reports an execution error.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestartPolicy {
    /// Restarts allowed within `window`.
    pub attempts: u32,
    /// Window over which restarts are counted.
    pub window: Duration,
}

/// A process and the configurations under which it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpec {
    /// Process (and executable) name.
    pub name: String,
    /// The process runs when at least one configuration holds (logical OR).
    pub configs: Vec<StartupConfig>,
    /// Executable to start, relative to the platform root or absolute (default:
    /// `processes/<name>/<name>`).
    pub executable: Option<String>,
    /// Command-line arguments.
    pub arguments: Vec<String>,
    /// Time the process has to report `Running` through its execution client; `None`: it counts
    /// as running once started.
    pub startup_timeout: Option<Duration>,
    /// Time the process has to exit after `SIGTERM` before it is killed; `None`: the manager's
    /// default.
    pub termination_timeout: Option<Duration>,
    /// Restarts after abnormal termination.
    pub restart: RestartPolicy,
    /// Resource limits.
    pub resources: ResourceLimits,
}

impl ProcessSpec {
    /// A process with no start-up configurations, default executable and no arguments.
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            configs: Vec::new(),
            executable: None,
            arguments: Vec::new(),
            startup_timeout: None,
            termination_timeout: None,
            restart: RestartPolicy::default(),
            resources: ResourceLimits::default(),
        }
    }
}

fn invalid(process: &str, why: impl fmt::Display) -> ManifestError {
    ManifestError::Invalid(format!("process `{process}`: {why}"))
}

fn optional_u64(j: &Json, key: &'static str, process: &str) -> Result<Option<u64>, ManifestError> {
    j.get(key)
        .map(|v| {
            v.as_u64()
                .ok_or_else(|| invalid(process, format!("`{key}` must be a non-negative integer")))
        })
        .transpose()
}

fn optional_ms(
    j: &Json,
    key: &'static str,
    process: &str,
) -> Result<Option<Duration>, ManifestError> {
    Ok(optional_u64(j, key, process)?.map(Duration::from_millis))
}

fn restart_policy(p: &Json, process: &str) -> Result<RestartPolicy, ManifestError> {
    let Some(r) = p.get("Restart") else {
        return Ok(RestartPolicy::default());
    };
    let attempts = optional_u64(r, "Attempts", process)?.unwrap_or(1);
    Ok(RestartPolicy {
        attempts: u32::try_from(attempts)
            .map_err(|_| invalid(process, "`Attempts` is too large"))?,
        window: optional_ms(r, "Window_ms", process)?.unwrap_or(Duration::from_secs(60)),
    })
}

fn resources(p: &Json, process: &str) -> Result<ResourceLimits, ManifestError> {
    let Some(r) = p.get("Resources") else {
        return Ok(ResourceLimits::default());
    };
    let mut limits = ResourceLimits::default();
    if let Some(n) = r.get("Nice") {
        let n = n
            .as_f64()
            .filter(|n| n.fract() == 0.0 && (-20.0..=19.0).contains(n))
            .ok_or_else(|| invalid(process, "`Nice` must be an integer from -20 to 19"))?;
        // In range -20..=19 and integral, so the conversion is exact.
        #[allow(clippy::cast_possible_truncation)]
        let n = n as i8;
        limits.nice = Some(n);
    }
    if let Some(cpus) = r.get("Cpu_affinity") {
        let cpus = cpus
            .as_array()
            .ok_or_else(|| invalid(process, "`Cpu_affinity` must be an array"))?;
        for c in cpus {
            let c = c
                .as_u64()
                .and_then(|c| u16::try_from(c).ok())
                .filter(|&c| c < 1024)
                .ok_or_else(|| invalid(process, "CPU numbers must be from 0 to 1023"))?;
            limits.cpu_affinity.push(c);
        }
        if limits.cpu_affinity.is_empty() {
            return Err(invalid(
                process,
                "`Cpu_affinity` must list at least one CPU",
            ));
        }
    }
    if let Some(s) = r.get("Scheduling") {
        let policy = match s.get("Policy").and_then(Json::as_str) {
            Some("OTHER") => SchedulingPolicy::Other,
            Some("FIFO") => SchedulingPolicy::Fifo,
            Some("RR") => SchedulingPolicy::RoundRobin,
            Some("BATCH") => SchedulingPolicy::Batch,
            Some("IDLE") => SchedulingPolicy::Idle,
            _ => {
                return Err(invalid(
                    process,
                    "`Policy` must be OTHER, FIFO, RR, BATCH or IDLE",
                ));
            }
        };
        let priority = optional_u64(s, "Priority", process)?.unwrap_or(0);
        let realtime = matches!(
            policy,
            SchedulingPolicy::Fifo | SchedulingPolicy::RoundRobin
        );
        let ok = if realtime {
            (1..=99).contains(&priority)
        } else {
            priority == 0
        };
        if !ok {
            return Err(invalid(
                process,
                "`Priority` must be 1-99 for FIFO and RR, 0 otherwise",
            ));
        }
        limits.scheduling = Some(Scheduling {
            policy,
            priority: u8::try_from(priority).unwrap_or(0),
        });
    }
    limits.memory_limit = optional_u64(r, "Memory_limit_bytes", process)?;
    if limits.memory_limit == Some(0) {
        return Err(invalid(process, "`Memory_limit_bytes` must not be 0"));
    }
    if let Some(q) = optional_u64(r, "Cpu_quota_percent", process)? {
        let q = u32::try_from(q)
            .ok()
            .filter(|q| (1..=100_000).contains(q))
            .ok_or_else(|| invalid(process, "`Cpu_quota_percent` must be from 1 to 100000"))?;
        limits.cpu_quota_percent = Some(q);
    }
    Ok(limits)
}

/// The processes of a machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionManifest {
    /// Manifest id.
    pub id: String,
    /// Processes in startup order.
    pub processes: Vec<ProcessSpec>,
}

impl ExecutionManifest {
    /// Parses an execution manifest from JSON text.
    pub fn parse(text: &str) -> Result<Self, ManifestError> {
        let root = Json::parse(text)?;
        let m = root
            .get("Execution_manifest")
            .ok_or(ManifestError::Missing("Execution_manifest"))?;
        let id = str_member(m, "Execution_manifest_id")?.to_owned();
        let mut processes: Vec<ProcessSpec> = Vec::new();
        for p in array_member(m, "Process")? {
            let name = str_member(p, "Process_name")?.to_owned();
            if processes.iter().any(|q| q.name == name) {
                return Err(ManifestError::Duplicate(name));
            }
            let mut configs = Vec::new();
            for c in array_member(p, "Mode_dependent_startup_configs")? {
                let mut dependencies = Vec::new();
                for d in array_member(c, "FunctionGroupDependencies")? {
                    dependencies.push(Dependency {
                        function_group: str_member(d, "Function_group")?.to_owned(),
                        modes: str_member(d, "Modes")?
                            .split(',')
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                            .collect(),
                    });
                }
                configs.push(StartupConfig { dependencies });
            }
            let executable = match p.get("Executable") {
                None => None,
                Some(e) => Some(
                    e.as_str()
                        .ok_or(ManifestError::Missing("Executable"))?
                        .to_owned(),
                ),
            };
            let arguments = match p.get("Arguments") {
                None => Vec::new(),
                Some(a) => a
                    .as_array()
                    .ok_or(ManifestError::Missing("Arguments"))?
                    .iter()
                    .map(|x| {
                        x.as_str()
                            .map(str::to_owned)
                            .ok_or(ManifestError::Missing("Arguments"))
                    })
                    .collect::<Result<_, _>>()?,
            };
            processes.push(ProcessSpec {
                startup_timeout: optional_ms(p, "Startup_timeout_ms", &name)?,
                termination_timeout: optional_ms(p, "Termination_timeout_ms", &name)?,
                restart: restart_policy(p, &name)?,
                resources: resources(p, &name)?,
                name,
                configs,
                executable,
                arguments,
            });
        }
        Ok(Self { id, processes })
    }

    /// Checks that every dependency refers to a declared function group and mode.
    pub fn validate(&self, machine: &MachineManifest) -> Result<(), ManifestError> {
        for dep in self
            .processes
            .iter()
            .flat_map(|p| &p.configs)
            .flat_map(|c| &c.dependencies)
        {
            let declared = machine
                .function_groups
                .get(&dep.function_group)
                .ok_or_else(|| ManifestError::UnknownFunctionGroup(dep.function_group.clone()))?;
            if let Some(mode) = dep.modes.iter().find(|m| !declared.contains(m)) {
                return Err(ManifestError::UnknownMode {
                    function_group: dep.function_group.clone(),
                    mode: mode.clone(),
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const MACHINE: &str = r#"{"Machine_manifest": {"Machine_manifest_id": "m",
      "Mode_declaration_group": [
        {"Function_group_name": "MachineFG", "Mode_declarations":
          [{"Mode": "off"}, {"Mode": "Starting-up"}, {"Mode": "Running"}]},
        {"Function_group_name": "FG_1", "Mode_declarations": [{"Mode": "off"}, {"Mode": "on"}]}
      ]}}"#;

    pub(crate) const EXEC: &str = r#"{"Execution_manifest": {"Execution_manifest_id": "e",
      "Process": [
        {"Process_name": "SD", "Mode_dependent_startup_configs": [
          {"FunctionGroupDependencies": [
            {"Function_group": "MachineFG", "Modes": "Starting-up, Running"}]}]},
        {"Process_name": "ota", "Mode_dependent_startup_configs": [
          {"FunctionGroupDependencies": [
            {"Function_group": "MachineFG", "Modes": "Running"},
            {"Function_group": "FG_1", "Modes": "on"}]}]}
      ]}}"#;

    #[test]
    fn parses_both_manifests() {
        let m = MachineManifest::parse(MACHINE).unwrap();
        assert_eq!(m.function_groups["FG_1"], ["off", "on"]);
        let e = ExecutionManifest::parse(EXEC).unwrap();
        assert_eq!(e.processes.len(), 2);
        assert_eq!(
            e.processes[0].configs[0].dependencies[0].modes,
            ["Starting-up", "Running"]
        );
        assert_eq!(e.processes[1].configs[0].dependencies.len(), 2);
        e.validate(&m).unwrap();
    }

    #[test]
    fn parses_the_manifests_shipped_with_the_c_plus_plus_platform() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../App/Manifests/");
        let machine = std::fs::read_to_string(format!("{dir}machine_manifest.json")).unwrap();
        let exec = std::fs::read_to_string(format!("{dir}execution_manifest.json")).unwrap();
        let machine = MachineManifest::parse(&machine).unwrap();
        let exec = ExecutionManifest::parse(&exec).unwrap();
        exec.validate(&machine).unwrap();
        assert!(exec.processes.iter().any(|p| p.name == "UCM_SERVER"));
    }

    #[test]
    fn executable_and_arguments_are_optional() {
        let with = EXEC.replace(
            r#""Process_name": "SD","#,
            r#""Process_name": "SD", "Executable": "bin/sd", "Arguments": ["--port", "30490"],"#,
        );
        let e = ExecutionManifest::parse(&with).unwrap();
        assert_eq!(e.processes[0].executable.as_deref(), Some("bin/sd"));
        assert_eq!(e.processes[0].arguments, ["--port", "30490"]);
        assert_eq!(e.processes[1].executable, None);
        let bad = EXEC.replace(
            r#""Process_name": "SD","#,
            r#""Process_name": "SD", "Arguments": [1],"#,
        );
        assert_eq!(
            ExecutionManifest::parse(&bad),
            Err(ManifestError::Missing("Arguments"))
        );
    }

    #[test]
    fn timeouts_restart_policy_and_resources() {
        let with = EXEC.replace(
            r#""Process_name": "SD","#,
            r#""Process_name": "SD", "Startup_timeout_ms": 1500, "Termination_timeout_ms": 300,
               "Restart": {"Attempts": 2, "Window_ms": 10000},
               "Resources": {"Nice": -5, "Cpu_affinity": [0, 1],
                             "Scheduling": {"Policy": "FIFO", "Priority": 20},
                             "Memory_limit_bytes": 1048576, "Cpu_quota_percent": 50},"#,
        );
        let e = ExecutionManifest::parse(&with).unwrap();
        let sd = &e.processes[0];
        assert_eq!(sd.startup_timeout, Some(Duration::from_millis(1500)));
        assert_eq!(sd.termination_timeout, Some(Duration::from_millis(300)));
        assert_eq!(
            sd.restart,
            RestartPolicy {
                attempts: 2,
                window: Duration::from_secs(10)
            }
        );
        assert_eq!(
            sd.resources,
            ResourceLimits {
                nice: Some(-5),
                cpu_affinity: vec![0, 1],
                scheduling: Some(Scheduling {
                    policy: SchedulingPolicy::Fifo,
                    priority: 20
                }),
                memory_limit: Some(1 << 20),
                cpu_quota_percent: Some(50),
            }
        );
        let ota = &e.processes[1];
        assert_eq!((ota.startup_timeout, ota.restart.attempts), (None, 0));
        assert!(ota.resources.is_empty());

        let restart_default = EXEC.replace(
            r#""Process_name": "SD","#,
            r#""Process_name": "SD", "Restart": {},"#,
        );
        let e = ExecutionManifest::parse(&restart_default).unwrap();
        assert_eq!(e.processes[0].restart.attempts, 1);
        assert_eq!(e.processes[0].restart.window, Duration::from_secs(60));

        for bad in [
            r#""Resources": {"Nice": 20}"#,
            r#""Resources": {"Nice": 1.5}"#,
            r#""Resources": {"Cpu_affinity": []}"#,
            r#""Resources": {"Cpu_affinity": [5000]}"#,
            r#""Resources": {"Scheduling": {"Policy": "FIFO"}}"#,
            r#""Resources": {"Scheduling": {"Policy": "OTHER", "Priority": 3}}"#,
            r#""Resources": {"Scheduling": {"Policy": "EDF"}}"#,
            r#""Resources": {"Memory_limit_bytes": 0}"#,
            r#""Resources": {"Cpu_quota_percent": 0}"#,
            r#""Startup_timeout_ms": -1"#,
            r#""Restart": {"Attempts": "many"}"#,
        ] {
            let text = EXEC.replace(
                r#""Process_name": "SD","#,
                &format!(r#""Process_name": "SD", {bad},"#),
            );
            assert!(
                matches!(
                    ExecutionManifest::parse(&text),
                    Err(ManifestError::Invalid(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn reports_missing_members() {
        assert_eq!(
            MachineManifest::parse("{}"),
            Err(ManifestError::Missing("Machine_manifest"))
        );
        assert_eq!(
            ExecutionManifest::parse(r#"{"Execution_manifest": {"Execution_manifest_id": "e"}}"#),
            Err(ManifestError::Missing("Process"))
        );
        assert!(matches!(
            MachineManifest::parse("{"),
            Err(ManifestError::Json(_))
        ));
    }

    #[test]
    fn rejects_duplicates() {
        let dup = EXEC.replace("\"ota\"", "\"SD\"");
        assert_eq!(
            ExecutionManifest::parse(&dup),
            Err(ManifestError::Duplicate("SD".into()))
        );
    }

    #[test]
    fn validation_finds_unknown_groups_and_modes() {
        let machine = MachineManifest::parse(MACHINE).unwrap();
        let bad_group = ExecutionManifest::parse(&EXEC.replace("FG_1", "FG_9")).unwrap();
        assert_eq!(
            bad_group.validate(&machine),
            Err(ManifestError::UnknownFunctionGroup("FG_9".into()))
        );
        let bad_mode = ExecutionManifest::parse(&EXEC.replace("\"on\"", "\"blink\"")).unwrap();
        assert_eq!(
            bad_mode.validate(&machine),
            Err(ManifestError::UnknownMode {
                function_group: "FG_1".into(),
                mode: "blink".into()
            })
        );
    }
}
