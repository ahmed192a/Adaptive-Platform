//! `ap-sm`: the state management process.
//!
//! Connects to the execution manager's control socket, brings the machine up, restarts what
//! fails according to the recovery policy and offers the state management service on a Unix
//! socket. Exits when execution management goes away.
//!
//! ```text
//! ap-sm --control EM_SOCKET [--service SM_SOCKET] [--max-recoveries N] [--no-startup]
//! ```

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};

use ap_core::SystemClock;
use ap_exec::control::{Notification, StateClient};
use ap_log::{ConsoleSink, Level, Logger};
use ap_sm::service::{SmProvider, sm_service};
use ap_sm::{Outcome, RecoveryPolicy, StateManager};

struct Args {
    control: PathBuf,
    service: Option<PathBuf>,
    max_recoveries: u32,
    startup: bool,
}

const USAGE: &str =
    "usage: ap-sm --control EM_SOCKET [--service SM_SOCKET] [--max-recoveries N] [--no-startup]";

fn parse_args() -> Result<Args, String> {
    let mut control = None;
    let mut args = Args {
        control: PathBuf::new(),
        service: None,
        max_recoveries: 3,
        startup: true,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--control" => control = Some(PathBuf::from(value("--control")?)),
            "--service" => args.service = Some(value("--service")?.into()),
            "--max-recoveries" => {
                args.max_recoveries = value("--max-recoveries")?
                    .parse()
                    .map_err(|e| format!("--max-recoveries: {e}"))?;
            }
            "--no-startup" => args.startup = false,
            "-h" | "--help" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }
    args.control = control.ok_or(USAGE)?;
    Ok(args)
}

fn run(args: &Args, log: &Logger) -> Result<(), String> {
    let connect = || {
        StateClient::connect(&args.control).map_err(|e| format!("{}: {e}", args.control.display()))
    };
    let mut notifications = connect()?.subscribe()?;
    let policy = RecoveryPolicy {
        max_recoveries: args.max_recoveries,
        ..RecoveryPolicy::default()
    };
    let sm = Arc::new(Mutex::new(StateManager::new(
        connect()?,
        Arc::new(SystemClock::new()),
        policy,
    )));
    let lock = || sm.lock().unwrap_or_else(PoisonError::into_inner);

    if args.startup {
        lock().startup().map_err(|e| e.to_string())?;
        log.info(format_args!("machine started"));
    }
    let _skeleton = match &args.service {
        Some(path) => {
            let s = sm_service::Skeleton::offer_unix(path, SmProvider(Arc::clone(&sm)))
                .map_err(|e| e.to_string())?;
            log.info(format_args!(
                "state management service offered at {}",
                path.display()
            ));
            Some(s)
        }
        None => None,
    };

    report_running(log);
    while let Some(n) = notifications.next_notification() {
        match n {
            Notification::ExecutionError {
                process,
                function_group,
                code,
            } => {
                log.warn(format_args!(
                    "{process} failed in {function_group} (code {code:?})"
                ));
                match lock().on_execution_error(&process, &function_group) {
                    Outcome::Recovered {
                        function_group,
                        action,
                    } => {
                        log.info(format_args!("recovered {function_group} with {action:?}"));
                    }
                    Outcome::Escalated {
                        function_group,
                        action,
                    } => {
                        log.error(format_args!(
                            "recovery budget of {function_group} exhausted: {action:?}"
                        ));
                    }
                    Outcome::Skipped(why) => log.info(format_args!("no recovery: {why}")),
                    Outcome::Failed(why) => log.error(format_args!("recovery failed: {why}")),
                }
            }
            Notification::StateChanged {
                function_group,
                mode,
            } => {
                log.debug(format_args!("{function_group} is now {mode}"));
            }
            Notification::Restarted { process, attempt } => {
                log.info(format_args!(
                    "{process} was restarted by execution management (attempt {attempt})"
                ));
            }
        }
    }
    log.info(format_args!("execution management closed the connection"));
    Ok(())
}

/// Reports `Running` to execution management when started by it.
fn report_running(log: &Logger) {
    if let Some(Err(e)) = ap_exec::control::report_running() {
        log.warn(format_args!("cannot report Running: {e}"));
    }
}

fn main() -> ExitCode {
    let log = Logger::new("SM", "main", Level::Info, Arc::new(ConsoleSink));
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
