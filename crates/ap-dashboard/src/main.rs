//! `ap-dashboard`: the platform's web console.
//!
//! Hosts demo instances of health management, diagnostics, network management, time
//! synchronization, persistency and key storage in one process, streams the log to the browser
//! with server-sent events, and can switch function groups through the execution manager's control
//! socket. A demo and test harness, not part of the AUTOSAR scope: no authentication, so it binds
//! to loopback unless told otherwise.
//!
//! ```text
//! ap-dashboard [--bind ADDR] [--data DIR] [--em-control SOCKET] [--ucm SOCKET] [--phm SOCKET]
//!              [--canids-model FILE] [--replay-model FILE] [--replay-dir DIR]
//! ```
//!
//! The console binds to 127.0.0.1:8080 by default. The CAN IDS card watches a simulated bus with
//! the bundled model; the recorded-traffic card replays the labelled ROAD excerpts of
//! `crates/ap-canids/data/road` through `crates/ap-canids/models/road-tiny.json` when both exist.

mod canids;
mod canreplay;
mod platform;
mod rds;
mod security;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ap_core::SystemClock;
use ap_exec::control::{Notification, StateClient};
use ap_http::{Request, Response, Server};
use ap_log::MemorySink;

use crate::platform::{Platform, lock, logger};

const PAGE: &str = include_str!("page.html");

fn log_stream(sink: Arc<MemorySink>) -> Response {
    Response::event_stream(move |w: &mut dyn Write| {
        let mut sent = sink.records().len().saturating_sub(50);
        loop {
            let records = sink.records();
            for r in records.iter().skip(sent) {
                write!(w, "data: {}\n\n", r.to_string().replace('\n', " "))?;
            }
            sent = records.len();
            w.flush()?;
            thread::sleep(Duration::from_millis(250));
        }
    })
}

/// Copies execution-management notifications into the console log, reconnecting as needed.
fn follow_em(path: PathBuf, log: ap_log::Logger) {
    thread::spawn(move || {
        loop {
            if let Ok(mut events) = StateClient::connect(&path)
                .map_err(|e| e.to_string())
                .and_then(StateClient::subscribe)
            {
                while let Some(n) = events.next_notification() {
                    match n {
                        Notification::ExecutionError {
                            process,
                            function_group,
                            code,
                        } => log.error(format_args!(
                            "{process} terminated unexpectedly in {function_group} (exit {})",
                            code.map_or_else(|| "signal".to_owned(), |c| c.to_string())
                        )),
                        Notification::StateChanged {
                            function_group,
                            mode,
                        } => {
                            log.info(format_args!("{function_group} is now {mode}"));
                        }
                        Notification::Restarted { process, attempt } => log.warn(format_args!(
                            "{process} restarted by execution management (attempt {attempt})"
                        )),
                    }
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}

/// Copies expired supervisions reported by the health management daemon into the console log.
fn follow_phm(path: PathBuf, log: ap_log::Logger) {
    thread::spawn(move || {
        loop {
            let addr = ap_com::transport::LocalAddr::Unix(path.clone());
            if let Ok(events) = ap_phm::service::phm_service::Proxy::connect(&addr)
                .and_then(|p| p.expired().map(|e| (p, e)))
            {
                let (_proxy, events) = events;
                loop {
                    match events.recv_timeout(Duration::from_secs(3600)) {
                        Ok(text) => log.error(format_args!("{text}")),
                        Err(ap_com::ComError::Timeout) => {}
                        Err(_) => break,
                    }
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}

fn main() -> ExitCode {
    let (mut bind, mut data, mut em, mut ucm, mut phm) = (
        "127.0.0.1:8080".to_owned(),
        PathBuf::from("dashboard-data"),
        None,
        None,
        None,
    );
    let mut canids_model: Option<PathBuf> = None;
    // The recorded ROAD excerpts and the model pre-trained on ROAD, from the source tree by default.
    let canids_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ap-canids");
    let mut replay_model = canids_dir.join("models/road-tiny.json");
    let mut replay_dir = canids_dir.join("data/road");
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match (a.as_str(), args.next()) {
            ("--bind", Some(v)) => bind = v,
            ("--data", Some(v)) => data = v.into(),
            ("--em-control", Some(v)) => em = Some(PathBuf::from(v)),
            ("--ucm", Some(v)) => ucm = Some(PathBuf::from(v)),
            ("--phm", Some(v)) => phm = Some(PathBuf::from(v)),
            ("--canids-model", Some(v)) => canids_model = Some(PathBuf::from(v)),
            ("--replay-model", Some(v)) => replay_model = PathBuf::from(v),
            ("--replay-dir", Some(v)) => replay_dir = PathBuf::from(v),
            _ => {
                eprintln!(
                    "usage: ap-dashboard [--bind ADDR] [--data DIR] [--em-control SOCKET] [--ucm SOCKET] [--phm SOCKET] [--canids-model FILE] [--replay-model FILE] [--replay-dir DIR]"
                );
                return ExitCode::from(2);
            }
        }
    }
    let sink = Arc::new(MemorySink::default());
    let log = logger(Arc::clone(&sink));
    if let Some(path) = em.clone() {
        follow_em(path, log.with_context("em"));
    }
    if let Some(path) = phm.clone() {
        follow_phm(path, log.with_context("phm"));
    }
    let platform = match Platform::new(Arc::new(SystemClock::new()), log.clone(), &data, em, ucm) {
        Ok(mut p) => {
            if let Some(path) = phm {
                p.connect_phm(path);
            }
            if let Err(e) = p.start_rds() {
                log.warn(format_args!("raw data stream demo not started: {e}"));
            }
            if let Err(e) = p.start_canids(canids_model.as_deref()) {
                log.warn(format_args!(
                    "CAN intrusion detection demo not started: {e}"
                ));
            }
            if replay_model.exists() && replay_dir.exists() {
                if let Err(e) = p.start_canreplay(&replay_model, &replay_dir) {
                    log.warn(format_args!("recorded CAN traffic replay not started: {e}"));
                }
            }
            if let Some(Err(e)) = ap_exec::control::report_running() {
                log.warn(format_args!("cannot report Running: {e}"));
            }
            Arc::new(Mutex::new(p))
        }
        Err(e) => {
            eprintln!("cannot start the platform: {e}");
            return ExitCode::FAILURE;
        }
    };
    let p = Arc::clone(&platform);
    thread::spawn(move || {
        loop {
            lock(&p).tick();
            thread::sleep(Duration::from_millis(100));
        }
    });
    let p = Arc::clone(&platform);
    let handler = Arc::new(move |req: &Request| match req.path.as_str() {
        "/" => Response::html(PAGE),
        "/api/log" => log_stream(Arc::clone(&sink)),
        path if path.starts_with("/api/") => lock(&p).api(req),
        _ => Response::error(404, "not found"),
    });
    let server = match Server::bind(&bind, handler) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cannot bind {bind}: {e}");
            return ExitCode::FAILURE;
        }
    };
    log.info(format_args!("console at http://{}", server.local_addr()));
    println!("console at http://{}", server.local_addr());
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}
