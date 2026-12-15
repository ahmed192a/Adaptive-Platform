//! Launching real processes with `std::process`.
//!
//! Resource limits are applied without `unsafe` code by starting the process through the usual
//! tools, outermost first: a cgroup v2 entry (`sh` writes its own PID to `cgroup.procs` and then
//! `exec`s, so the process is in the cgroup before it runs), `prlimit` (address-space limit when
//! no cgroup is available), `nice`, `taskset` and `chrt`.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::control::{ENV_CONTROL, ENV_PROCESS};
use crate::manager::{ExitInfo, ProcessHandle, ProcessLauncher};
use crate::manifest::{ProcessSpec, SchedulingPolicy};

/// Starts `<root>/processes/<name>/<name>` (or the manifest's `Executable`) with its output
/// redirected to `<root>/processes/redirected/<name>.txt`.
#[derive(Debug, Clone)]
pub struct OsLauncher {
    root: PathBuf,
    control: Option<PathBuf>,
    cgroup_root: Option<PathBuf>,
}

impl OsLauncher {
    /// A launcher for the process tree under `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            control: None,
            cgroup_root: None,
        }
    }

    /// Tells started processes where the control socket is, so they can report their
    /// execution state ([`crate::control::report_running`]).
    #[must_use]
    pub fn with_control(mut self, socket: impl AsRef<Path>) -> Self {
        let socket = socket.as_ref();
        self.control = Some(std::path::absolute(socket).unwrap_or_else(|_| socket.to_owned()));
        self
    }

    /// Applies memory and CPU quotas through cgroup v2 below `dir` (one child cgroup per
    /// process). `dir` must be a cgroup delegated to this user with the `memory` and `cpu`
    /// controllers enabled for its children.
    #[must_use]
    pub fn with_cgroup_root(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cgroup_root = Some(dir.into());
        self
    }
}

fn os(s: impl Into<OsString>) -> OsString {
    s.into()
}

/// The command line that starts `spec` (`program` with its arguments) under its resource limits.
/// Writes the cgroup files when a cgroup is needed.
pub(crate) fn command_line(
    program: PathBuf,
    spec: &ProcessSpec,
    cgroup_root: Option<&Path>,
) -> io::Result<Vec<OsString>> {
    let r = &spec.resources;
    let mut argv: Vec<OsString> = std::iter::once(program.into_os_string())
        .chain(spec.arguments.iter().map(OsString::from))
        .collect();
    let mut wrap = |prefix: Vec<OsString>| {
        argv.splice(0..0, prefix);
    };
    if let Some(s) = r.scheduling {
        let flag = match s.policy {
            SchedulingPolicy::Other => "-o",
            SchedulingPolicy::Fifo => "-f",
            SchedulingPolicy::RoundRobin => "-r",
            SchedulingPolicy::Batch => "-b",
            SchedulingPolicy::Idle => "-i",
        };
        wrap(vec![os("chrt"), os(flag), os(s.priority.to_string())]);
    }
    if !r.cpu_affinity.is_empty() {
        let cpus: Vec<String> = r.cpu_affinity.iter().map(u16::to_string).collect();
        wrap(vec![os("taskset"), os("-c"), os(cpus.join(","))]);
    }
    if let Some(n) = r.nice {
        wrap(vec![os("nice"), os("-n"), os(n.to_string())]);
    }
    if r.memory_limit.is_none() && r.cpu_quota_percent.is_none() {
        return Ok(argv);
    }
    if let Some(root) = cgroup_root {
        let dir = root.join(&spec.name);
        fs::create_dir_all(&dir)?;
        if let Some(bytes) = r.memory_limit {
            fs::write(dir.join("memory.max"), bytes.to_string())?;
        }
        if let Some(percent) = r.cpu_quota_percent {
            // Quota per 100 ms period, in microseconds.
            fs::write(
                dir.join("cpu.max"),
                format!("{} 100000", u64::from(percent) * 1000),
            )?;
        }
        wrap(vec![
            os("sh"),
            os("-c"),
            os("echo $$ > \"$0\" && exec \"$@\""),
            dir.join("cgroup.procs").into_os_string(),
        ]);
    } else {
        if r.cpu_quota_percent.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "a CPU quota needs a cgroup root (ap-em --cgroup DIR)",
            ));
        }
        if let Some(bytes) = r.memory_limit {
            wrap(vec![os("prlimit"), os(format!("--as={bytes}")), os("--")]);
        }
    }
    Ok(argv)
}

/// Process names come from a manifest, so they must not be able to escape the process tree.
fn valid_process_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

impl ProcessLauncher for OsLauncher {
    type Handle = OsProcess;

    fn launch(&mut self, spec: &ProcessSpec) -> io::Result<OsProcess> {
        let name = spec.name.as_str();
        if !valid_process_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid process name `{name}`"),
            ));
        }
        let processes = self.root.join("processes");
        let redirected = processes.join("redirected");
        fs::create_dir_all(&redirected)?;
        let log = File::create(redirected.join(format!("{name}.txt")))?;
        let program = spec
            .executable
            .as_ref()
            .map_or_else(|| processes.join(name).join(name), |e| self.root.join(e));
        if !program.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} does not exist", program.display()),
            ));
        }
        let argv = command_line(program, spec, self.cgroup_root.as_deref())?;
        let (head, tail) = argv
            .split_first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command line"))?;
        let mut command = Command::new(head);
        command
            .args(tail)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        if let Some(control) = &self.control {
            command.env(ENV_CONTROL, control).env(ENV_PROCESS, name);
        }
        Ok(OsProcess {
            child: command.spawn()?,
        })
    }
}

/// A process started by [`OsLauncher`].
#[derive(Debug)]
pub struct OsProcess {
    child: Child,
}

fn exit_info(status: ExitStatus) -> ExitInfo {
    ExitInfo {
        code: status.code(),
        success: status.success(),
    }
}

impl ProcessHandle for OsProcess {
    fn try_wait(&mut self) -> io::Result<Option<ExitInfo>> {
        Ok(self.child.try_wait()?.map(exit_info))
    }

    fn terminate(&mut self, grace: Duration) -> io::Result<ExitInfo> {
        if let Some(status) = self.child.try_wait()? {
            return Ok(exit_info(status));
        }
        // The standard library can only send SIGKILL, so the polite SIGTERM goes through kill(1).
        // That keeps this crate free of `unsafe` and of a libc dependency.
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(self.child.id().to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                return Ok(exit_info(status));
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.child.kill()?;
        Ok(exit_info(self.child.wait()?))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn tree(tag: &str, script: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ap-exec-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("processes/app");
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("app");
        fs::write(&exe, script).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        root
    }

    #[test]
    fn names_cannot_escape_the_process_tree() {
        for bad in ["", "../x", "a/b", ".hidden", "a b"] {
            assert!(!valid_process_name(bad), "{bad}");
        }
        assert!(valid_process_name("UCM_SERVER"));
        let mut l = OsLauncher::new(std::env::temp_dir());
        assert_eq!(
            l.launch(&ProcessSpec::new("../evil")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn runs_a_process_and_captures_its_output() {
        let root = tree("run", "#!/bin/sh\necho hello\nexit 3\n");
        let mut p = OsLauncher::new(&root)
            .launch(&ProcessSpec::new("app"))
            .unwrap();
        let exit = loop {
            if let Some(e) = p.try_wait().unwrap() {
                break e;
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            exit,
            ExitInfo {
                code: Some(3),
                success: false
            }
        );
        let out = fs::read_to_string(root.join("processes/redirected/app.txt")).unwrap();
        assert_eq!(out, "hello\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn terminate_stops_a_running_process() {
        let root = tree("term", "#!/bin/sh\nexec sleep 30\n");
        let mut p = OsLauncher::new(&root)
            .launch(&ProcessSpec::new("app"))
            .unwrap();
        assert_eq!(p.try_wait().unwrap(), None);
        let started = Instant::now();
        let exit = p.terminate(Duration::from_secs(5)).unwrap();
        assert!(!exit.success);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "SIGTERM should end it promptly"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explicit_executable_and_arguments() {
        let root = tree("args", "#!/bin/sh\necho \"$@\"\n");
        let spec = ProcessSpec {
            executable: Some("processes/app/app".into()),
            arguments: vec!["--mode".into(), "fast".into()],
            ..ProcessSpec::new("tool")
        };
        let mut p = OsLauncher::new(&root).launch(&spec).unwrap();
        while p.try_wait().unwrap().is_none() {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            fs::read_to_string(root.join("processes/redirected/tool.txt")).unwrap(),
            "--mode fast\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn command_lines_apply_resource_limits() {
        use crate::manifest::{ResourceLimits, Scheduling};

        let cgroups = std::env::temp_dir().join(format!("ap-exec-cg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&cgroups);
        let spec = ProcessSpec {
            arguments: vec!["--fast".into()],
            resources: ResourceLimits {
                nice: Some(5),
                cpu_affinity: vec![0, 2],
                scheduling: Some(Scheduling {
                    policy: SchedulingPolicy::RoundRobin,
                    priority: 10,
                }),
                memory_limit: Some(1 << 20),
                cpu_quota_percent: Some(25),
            },
            ..ProcessSpec::new("app")
        };
        let argv = command_line("/bin/app".into(), &spec, Some(&cgroups)).unwrap();
        let procs = cgroups.join("app/cgroup.procs");
        let expected: Vec<OsString> = [
            "sh",
            "-c",
            "echo $$ > \"$0\" && exec \"$@\"",
            procs.to_str().unwrap(),
            "nice",
            "-n",
            "5",
            "taskset",
            "-c",
            "0,2",
            "chrt",
            "-r",
            "10",
            "/bin/app",
            "--fast",
        ]
        .map(OsString::from)
        .to_vec();
        assert_eq!(argv, expected);
        assert_eq!(
            fs::read_to_string(cgroups.join("app/memory.max")).unwrap(),
            "1048576"
        );
        assert_eq!(
            fs::read_to_string(cgroups.join("app/cpu.max")).unwrap(),
            "25000 100000"
        );

        let no_cgroup = command_line("/bin/app".into(), &spec, None).unwrap_err();
        assert_eq!(no_cgroup.kind(), io::ErrorKind::Unsupported);
        let memory_only = ProcessSpec {
            resources: ResourceLimits {
                memory_limit: Some(4096),
                ..ResourceLimits::default()
            },
            ..ProcessSpec::new("app")
        };
        assert_eq!(
            command_line("/bin/app".into(), &memory_only, None).unwrap(),
            ["prlimit", "--as=4096", "--", "/bin/app"]
                .map(OsString::from)
                .to_vec()
        );
        assert_eq!(
            command_line("/bin/app".into(), &ProcessSpec::new("app"), None).unwrap(),
            [OsString::from("/bin/app")]
        );
        fs::remove_dir_all(cgroups).unwrap();
    }

    #[test]
    fn limits_and_environment_reach_the_process() {
        use crate::manifest::ResourceLimits;

        let root = tree(
            "limits",
            "#!/bin/sh\nnice\ntaskset -cp $$ | sed 's/.*: //'\necho \"$AP_PROCESS_NAME\"\n",
        );
        let cgroups = root.join("cgroups");
        let spec = ProcessSpec {
            resources: ResourceLimits {
                nice: Some(7),
                cpu_affinity: vec![0],
                memory_limit: Some(1 << 30),
                ..ResourceLimits::default()
            },
            ..ProcessSpec::new("app")
        };
        let mut p = OsLauncher::new(&root)
            .with_control(root.join("em.sock"))
            .with_cgroup_root(&cgroups)
            .launch(&spec)
            .unwrap();
        let exit = loop {
            if let Some(e) = p.try_wait().unwrap() {
                break e;
            }
            thread::sleep(Duration::from_millis(5));
        };
        let out = fs::read_to_string(root.join("processes/redirected/app.txt")).unwrap();
        assert!(exit.success, "{out}");
        assert_eq!(out, "7\n0\napp\n");
        let pid = fs::read_to_string(cgroups.join("app/cgroup.procs")).unwrap();
        assert!(
            pid.trim().parse::<u32>().is_ok(),
            "the process wrote its PID: {pid:?}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_executable_is_an_error() {
        let root = tree("missing", "");
        let err = OsLauncher::new(&root)
            .launch(&ProcessSpec::new("nope"))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        fs::remove_dir_all(root).unwrap();
    }
}
