//! Launching real processes with `std::process`.

use std::fs::{self, File};
use std::io;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::manager::{ExitInfo, ProcessHandle, ProcessLauncher};
use crate::manifest::ProcessSpec;

/// Starts `<root>/processes/<name>/<name>` with its output redirected to
/// `<root>/processes/redirected/<name>.txt`.
#[derive(Debug, Clone)]
pub struct OsLauncher {
    root: PathBuf,
}

impl OsLauncher {
    /// A launcher for the process tree under `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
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
        let child = Command::new(program)
            .args(&spec.arguments)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        Ok(OsProcess { child })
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
    fn missing_executable_is_an_error() {
        let root = tree("missing", "");
        let err = OsLauncher::new(&root)
            .launch(&ProcessSpec::new("nope"))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        fs::remove_dir_all(root).unwrap();
    }
}
