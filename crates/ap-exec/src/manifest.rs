//! Machine and execution manifests.

use std::collections::BTreeMap;
use std::fmt;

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
        }
    }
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
