//! `ap-phm`: the platform health management daemon.
//!
//! Supervises the processes declared in a PHM manifest from the checkpoints they report on the
//! socket (see `ap_phm::platform`) and hands expired supervisions to state management, which
//! restarts the function group or escalates. The status is offered as a SOME/IP service.
//!
//! ```text
//! ap-phm --manifest FILE --socket SOCKET [--sm SOCKET] [--service SOCKET]
//! ```

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ap_com::message::ReturnCode;
use ap_com::transport::LocalAddr;
use ap_core::json::Json;
use ap_core::{Clock, SystemClock};
use ap_log::{ConsoleSink, Level, Logger};
use ap_phm::Status;
use ap_phm::platform::{Expiry, HealthMonitor, HealthSocket, parse_manifest};
use ap_phm::service::phm_service;
use ap_sm::service::sm_service;

const TICK: Duration = Duration::from_millis(20);

struct Args {
    manifest: PathBuf,
    socket: PathBuf,
    sm: Option<PathBuf>,
    service: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let (mut manifest, mut socket, mut sm, mut service) = (None, None, None, None);
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
        match a.as_str() {
            "--manifest" => manifest = Some(v.into()),
            "--socket" => socket = Some(v.into()),
            "--sm" => sm = Some(v.into()),
            "--service" => service = Some(v.into()),
            _ => return Err(format!("unknown argument `{a}`")),
        }
    }
    Ok(Args {
        manifest: manifest.ok_or("--manifest is required")?,
        socket: socket.ok_or("--socket is required")?,
        sm,
        service,
    })
}

fn status_json(monitor: &HealthMonitor) -> String {
    Json::Array(
        monitor
            .status()
            .into_iter()
            .map(|e| {
                Json::object([
                    ("entity", Json::from(e.entity)),
                    ("active", Json::from(e.active)),
                    (
                        "supervisions",
                        Json::Array(
                            e.supervisions
                                .into_iter()
                                .map(|(name, s)| {
                                    let s = match s {
                                        Status::Ok => "ok",
                                        Status::Failed => "failed",
                                        Status::Expired => "expired",
                                    };
                                    Json::object([
                                        ("name", Json::from(name)),
                                        ("status", Json::from(s)),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                ])
            })
            .collect(),
    )
    .to_string()
}

/// Serves `status()` from the shared monitor.
struct Provider(Arc<Mutex<HealthMonitor>>);

impl phm_service::Service for Provider {
    fn status(&mut self) -> Result<String, ReturnCode> {
        Ok(status_json(
            &self.0.lock().unwrap_or_else(PoisonError::into_inner),
        ))
    }
}

/// Asks state management to recover; returns what it did.
fn recover(sm: Option<&PathBuf>, e: &Expiry) -> String {
    let Some(path) = sm else {
        return "no state management configured".into();
    };
    sm_service::Proxy::connect(&LocalAddr::Unix(path.clone()))
        .and_then(|p| p.supervision_expired(e.supervision.clone(), e.function_group.clone()))
        .unwrap_or_else(|err| format!("state management unreachable: {err}"))
}

fn run(args: &Args, log: &Logger) -> Result<(), String> {
    let text = std::fs::read_to_string(&args.manifest)
        .map_err(|e| format!("{}: {e}", args.manifest.display()))?;
    let entities = parse_manifest(&text)?;
    log.info(format_args!(
        "supervising {} entities: {}",
        entities.len(),
        entities
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ));
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let monitor = Arc::new(Mutex::new(HealthMonitor::new(entities, &clock)));
    let socket =
        HealthSocket::bind(&args.socket).map_err(|e| format!("{}: {e}", args.socket.display()))?;
    let skeleton = match &args.service {
        Some(path) => Some(
            phm_service::Skeleton::offer_unix(path, Provider(Arc::clone(&monitor)))
                .map_err(|e| format!("{}: {e}", path.display()))?,
        ),
        None => None,
    };
    log.info(format_args!(
        "checkpoints are reported to {}",
        args.socket.display()
    ));
    if let Some(Err(e)) = ap_exec::control::report_running() {
        log.warn(format_args!("cannot report Running: {e}"));
    }
    loop {
        if let Some(report) = socket.recv(TICK).map_err(|e| e.to_string())? {
            let outcome = report.and_then(|m| {
                let mut monitor = monitor.lock().unwrap_or_else(PoisonError::into_inner);
                monitor.handle(&m).map(|()| m)
            });
            match outcome {
                Ok(ap_phm::platform::Message::Start(e)) => {
                    log.info(format_args!("{e} started, supervision active"));
                }
                Ok(ap_phm::platform::Message::Stop(e)) => {
                    log.info(format_args!("{e} stopped, supervision suspended"));
                }
                Ok(ap_phm::platform::Message::Checkpoint(..)) => {}
                Err(e) => log.warn(format_args!("ignored report: {e}")),
            }
        }
        let expired = monitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tick();
        for e in expired {
            log.error(format_args!(
                "supervision {} of {} expired (function group {})",
                e.supervision, e.entity, e.function_group
            ));
            let outcome = recover(args.sm.as_ref(), &e);
            log.info(format_args!("state management: {outcome}"));
            if let Some(s) = &skeleton {
                let _ = s.expired(&format!(
                    "supervision {} of {} expired; {outcome}",
                    e.supervision, e.entity
                ));
            }
        }
    }
}

fn main() -> ExitCode {
    let log = Logger::new("PHM", "main", Level::Info, Arc::new(ConsoleSink));
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            log.error(format_args!(
                "{e}\nusage: ap-phm --manifest FILE --socket SOCKET [--sm SOCKET] [--service SOCKET]"
            ));
            return ExitCode::from(2);
        }
    };
    match run(&args, &log) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log.fatal(format_args!("{e}"));
            ExitCode::FAILURE
        }
    }
}
