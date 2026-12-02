//! `ap-em`: the execution manager process.
//!
//! Reads `FunctionGroup/mode` requests, one per line, from standard input (for example from a
//! FIFO or a pipe written by State Management) and starts or stops processes accordingly. It
//! exits when `MachineFG` reaches `off` or when standard input is closed.
//!
//! ```text
//! ap-em [--root DIR] [--manifests DIR] [--autostart]
//! ```

use std::io::{self, BufRead};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use ap_exec::{ExecutionEvent, ExecutionManager, ExecutionManifest, MachineManifest, OsLauncher};
use ap_log::{ConsoleSink, Level, Logger};

struct Args {
    root: PathBuf,
    manifests: Option<PathBuf>,
    autostart: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        root: PathBuf::from("."),
        manifests: None,
        autostart: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--root" => args.root = it.next().ok_or("--root needs a directory")?.into(),
            "--manifests" => {
                args.manifests = Some(it.next().ok_or("--manifests needs a directory")?.into());
            }
            "--autostart" => args.autostart = true,
            "-h" | "--help" => {
                return Err("usage: ap-em [--root DIR] [--manifests DIR] [--autostart]".into());
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok(args)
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
    let mut em = ExecutionManager::new(machine, exec, OsLauncher::new(&args.root))
        .map_err(|e| e.to_string())?;

    let apply = |em: &mut ExecutionManager<OsLauncher>, fg: &str, mode: &str| match em
        .set_state(fg, mode)
    {
        Ok(t) => {
            log.info(format_args!(
                "{fg} -> {mode}: started {:?}, stopped {:?}",
                t.started, t.stopped
            ));
            for (name, why) in t.failed {
                log.error(format_args!("cannot start {name}: {why}"));
            }
        }
        Err(e) => log.warn(format_args!("ignoring request {fg}/{mode}: {e}")),
    };

    if args.autostart {
        apply(&mut em, "MachineFG", "Starting-up");
        apply(&mut em, "MachineFG", "Running");
    }

    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    // The machine starts `off`; run until it has been brought up and is `off` again.
    let mut was_up = !em.is_machine_off();
    while !(was_up && em.is_machine_off()) {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(line) => match line.trim().split_once('/') {
                Some((fg, mode)) => apply(&mut em, fg, mode),
                None if line.trim().is_empty() => {}
                None => log.warn(format_args!("ignoring malformed request `{}`", line.trim())),
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        was_up |= !em.is_machine_off();
        for event in em.poll() {
            match event {
                ExecutionEvent::ProcessExited { process } => {
                    log.info(format_args!("{process} exited on its own"));
                }
                ExecutionEvent::ExecutionError {
                    process,
                    function_group,
                    code,
                } => {
                    log.error(format_args!(
                        "{process} terminated unexpectedly (code {code:?}) in {function_group}"
                    ));
                }
            }
        }
    }
    let stopped = em.shutdown();
    log.info(format_args!("terminated; stopped {stopped:?}"));
    Ok(())
}

fn main() -> ExitCode {
    let log = Logger::new("EM", "main", Level::Info, Arc::new(ConsoleSink));
    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            log.error(format_args!("{msg}"));
            return ExitCode::from(2);
        }
    };
    match run(&args, &log) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            log.fatal(format_args!("{msg}"));
            ExitCode::FAILURE
        }
    }
}
