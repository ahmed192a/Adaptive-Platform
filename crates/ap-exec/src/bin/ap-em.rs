//! `ap-em`: the execution manager process.
//!
//! Accepts function-group requests from two sources and starts or stops processes accordingly:
//!
//! * standard input, one `FunctionGroup/mode` per line (handy from a shell or a FIFO);
//! * the control socket given with `--control` (see `ap_exec::control`), used by `ap-sm`.
//!
//! With `--dlt 0.0.0.0:3490` its log is also served to DLT Viewer, which can change its log
//! levels at run time. With `--cgroup DIR` (a
//! delegated cgroup v2 directory) memory and CPU quotas of the manifest are applied through
//! cgroups; without it memory limits fall back to the address-space limit.
//!
//! It exits when `MachineFG` returns to `off` after having been started, or when standard input
//! closes and no control socket is configured.
//!
//! ```text
//! ap-em [--root DIR] [--manifests DIR] [--control SOCKET] [--dlt ADDR] [--cgroup DIR] [--autostart]
//! ```

use std::io::{self, BufRead};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use ap_exec::control::{Command, ControlServer, Notification, Reply, Request};
use ap_exec::{ExecutionEvent, ExecutionManager, ExecutionManifest, MachineManifest, OsLauncher};
use ap_log::dlt::DltSink;
use ap_log::{ConsoleSink, Level, LevelControl, Logger, TeeSink};

struct Args {
    root: PathBuf,
    manifests: Option<PathBuf>,
    control: Option<PathBuf>,
    dlt: Option<String>,
    cgroup: Option<PathBuf>,
    autostart: bool,
}

const USAGE: &str = "usage: ap-em [--root DIR] [--manifests DIR] [--control SOCKET] [--dlt ADDR] [--cgroup DIR] [--autostart]";

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        root: PathBuf::from("."),
        manifests: None,
        control: None,
        dlt: None,
        cgroup: None,
        autostart: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--root" => args.root = value("--root")?.into(),
            "--manifests" => args.manifests = Some(value("--manifests")?.into()),
            "--control" => args.control = Some(value("--control")?.into()),
            "--dlt" => args.dlt = Some(value("--dlt")?),
            "--cgroup" => args.cgroup = Some(value("--cgroup")?.into()),
            "--autostart" => args.autostart = true,
            "-h" | "--help" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }
    Ok(args)
}

type Em = ExecutionManager<OsLauncher>;

fn set_state(
    em: &mut Em,
    log: &Logger,
    control: Option<&ControlServer>,
    fg: &str,
    mode: &str,
) -> Reply {
    match em.set_state(fg, mode) {
        Ok(t) => {
            log.info(format_args!(
                "{fg} -> {mode}: started {:?}, stopped {:?}",
                t.started, t.stopped
            ));
            for (name, why) in &t.failed {
                log.error(format_args!("cannot start {name}: {why}"));
            }
            if let Some(c) = control {
                c.broadcast(&Notification::StateChanged {
                    function_group: fg.into(),
                    mode: mode.into(),
                });
            }
            Reply::Ok
        }
        Err(e) => {
            log.warn(format_args!("rejected request {fg}/{mode}: {e}"));
            Reply::Err(e.to_string())
        }
    }
}

fn handle(em: &mut Em, log: &Logger, control: Option<&ControlServer>, request: Request) -> Reply {
    match request {
        Request::SetState {
            function_group,
            mode,
        } => set_state(em, log, control, &function_group, &mode),
        Request::GetState { function_group } => em.state(&function_group).map_or_else(
            || Reply::Err(format!("unknown function group `{function_group}`")),
            |m| Reply::State(m.to_owned()),
        ),
        Request::Running => Reply::Running(em.running().into_iter().map(str::to_owned).collect()),
        Request::ReportRunning { process } => match em.report_running(&process) {
            Ok(()) => {
                log.info(format_args!("{process} reported Running"));
                Reply::Ok
            }
            Err(e) => Reply::Err(e.to_string()),
        },
        Request::Subscribe => Reply::Ok,
    }
}

fn report_events(em: &mut Em, log: &Logger, control: Option<&ControlServer>) {
    for event in em.poll() {
        match event {
            ExecutionEvent::ProcessExited { process } => {
                log.info(format_args!("{process} exited on its own"));
            }
            ExecutionEvent::StartupTimeout {
                process,
                function_group,
            } => {
                log.error(format_args!(
                    "{process} did not report Running in time in {function_group}; terminated"
                ));
            }
            ExecutionEvent::Restarted {
                process,
                attempt,
                code,
            } => {
                log.warn(format_args!(
                    "{process} ended (code {code:?}); restarted under its restart policy (attempt {attempt})"
                ));
                if let Some(c) = control {
                    c.broadcast(&Notification::Restarted { process, attempt });
                }
            }
            ExecutionEvent::ExecutionError {
                process,
                function_group,
                code,
            } => {
                log.error(format_args!(
                    "{process} terminated unexpectedly (code {code:?}) in {function_group}"
                ));
                if let Some(c) = control {
                    c.broadcast(&Notification::ExecutionError {
                        process,
                        function_group,
                        code,
                    });
                }
            }
        }
    }
}

fn run(args: &Args, log: &Logger) -> Result<(), String> {
    let dir = args
        .manifests
        .clone()
        .unwrap_or_else(|| args.root.join("App/Manifests"));
    let read = |name: &str| {
        std::fs::read_to_string(dir.join(name))
            .map_err(|e| format!("{}: {e}", dir.join(name).display()))
    };
    let machine =
        MachineManifest::parse(&read("machine_manifest.json")?).map_err(|e| e.to_string())?;
    let exec =
        ExecutionManifest::parse(&read("execution_manifest.json")?).map_err(|e| e.to_string())?;
    log.info(format_args!(
        "machine manifest `{}` ({} function groups), execution manifest `{}` ({} processes)",
        machine.id,
        machine.function_groups.len(),
        exec.id,
        exec.processes.len()
    ));
    let mut launcher = OsLauncher::new(&args.root);
    if let Some(control) = &args.control {
        launcher = launcher.with_control(control);
    }
    if let Some(cgroup) = &args.cgroup {
        launcher = launcher.with_cgroup_root(cgroup);
    }
    let mut em = ExecutionManager::new(machine, exec, launcher).map_err(|e| e.to_string())?;

    let (tx, rx) = mpsc::channel::<Command>();
    let control = match &args.control {
        Some(path) => {
            let (server, commands) =
                ControlServer::bind(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let tx = tx.clone();
            thread::spawn(move || commands.into_iter().try_for_each(|c| tx.send(c)));
            log.info(format_args!("control socket at {}", path.display()));
            Some(server)
        }
        None => None,
    };
    let stdin_tx = tx;
    let stdin_log = log.clone();
    thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((fg, mode)) = line.split_once('/') else {
                stdin_log.warn(format_args!("ignoring malformed request `{line}`"));
                continue;
            };
            let request = Request::SetState {
                function_group: fg.into(),
                mode: mode.into(),
            };
            if stdin_tx
                .send(Command {
                    request,
                    reply: None,
                })
                .is_err()
            {
                break;
            }
        }
    });

    if args.autostart {
        set_state(&mut em, log, control.as_ref(), "MachineFG", "Starting-up");
        set_state(&mut em, log, control.as_ref(), "MachineFG", "Running");
    }

    let mut was_up = !em.is_machine_off();
    while !(was_up && em.is_machine_off()) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(cmd) => {
                let reply = handle(&mut em, log, control.as_ref(), cmd.request);
                if let Some(r) = cmd.reply {
                    let _ = r.send(reply);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        was_up |= !em.is_machine_off();
        report_events(&mut em, log, control.as_ref());
    }
    // Refuse requests that arrive from now on, so they are answered at once ("execution manager
    // did not answer") instead of holding the control server's drop for its grace period.
    drop(rx);
    let stopped = em.shutdown();
    log.info(format_args!("terminated; stopped {stopped:?}"));
    // Lets the reply to the request that turned the machine off reach its client.
    drop(control);
    Ok(())
}

fn main() -> ExitCode {
    let console = Logger::new("EM", "main", Level::Info, Arc::new(ConsoleSink));
    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            console.error(format_args!("{msg}"));
            return ExitCode::from(2);
        }
    };
    let levels = LevelControl::new(Level::Info);
    let log = match &args.dlt {
        Some(addr) => match DltSink::listen_with_control(addr, "AP01", Arc::clone(&levels)) {
            Ok(dlt) => {
                console.info(format_args!(
                    "DLT viewers can connect to {} and change log levels",
                    dlt.local_addr()
                ));
                Logger::new(
                    "EM",
                    "main",
                    Level::Info,
                    Arc::new(TeeSink(vec![Arc::new(ConsoleSink), Arc::new(dlt)])),
                )
                .with_control(levels)
            }
            Err(e) => {
                console.fatal(format_args!("cannot listen for DLT on {addr}: {e}"));
                return ExitCode::FAILURE;
            }
        },
        None => console,
    };
    match run(&args, &log) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            log.fatal(format_args!("{msg}"));
            ExitCode::FAILURE
        }
    }
}
