//! `ap-dashboard`: the platform's web console.
//!
//! Hosts demo instances of health management, diagnostics, network management, time
//! synchronization, persistency and key storage in one process, streams the log to the browser
//! with server-sent events, and can switch function groups through the execution manager's control
//! socket. A demo and test harness, not part of the AUTOSAR scope: no authentication, so it binds
//! to loopback unless told otherwise.
//!
//! ```text
//! ap-dashboard [--bind ADDR] [--data DIR] [--em-control SOCKET]     (default 127.0.0.1:8080)
//! ```

mod platform;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ap_core::SystemClock;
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

fn main() -> ExitCode {
    let (mut bind, mut data, mut em) = (
        "127.0.0.1:8080".to_owned(),
        PathBuf::from("dashboard-data"),
        None,
    );
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match (a.as_str(), args.next()) {
            ("--bind", Some(v)) => bind = v,
            ("--data", Some(v)) => data = v.into(),
            ("--em-control", Some(v)) => em = Some(PathBuf::from(v)),
            _ => {
                eprintln!("usage: ap-dashboard [--bind ADDR] [--data DIR] [--em-control SOCKET]");
                return ExitCode::from(2);
            }
        }
    }
    let sink = Arc::new(MemorySink::default());
    let log = logger(Arc::clone(&sink));
    let platform = match Platform::new(Arc::new(SystemClock::new()), log.clone(), &data, em) {
        Ok(p) => Arc::new(Mutex::new(p)),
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
