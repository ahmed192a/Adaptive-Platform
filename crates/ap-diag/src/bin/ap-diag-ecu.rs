//! `ap-diag-ecu`: the demo ECU reachable over DoIP.
//!
//! ```text
//! ap-diag-ecu [--bind ADDR]        (default 0.0.0.0:13400)
//! ```

use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use ap_core::SystemClock;
use ap_diag::demo;
use ap_diag::doip::{DOIP_PORT, DoipServer};
use ap_log::{ConsoleSink, Level, Logger};

fn main() -> ExitCode {
    let log = Logger::new("DIAG", "ecu", Level::Info, Arc::new(ConsoleSink));
    let mut bind = format!("0.0.0.0:{DOIP_PORT}");
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if let ("--bind", Some(v)) = (a.as_str(), args.next()) {
            bind = v;
        } else {
            log.error(format_args!("usage: ap-diag-ecu [--bind ADDR]"));
            return ExitCode::from(2);
        }
    }
    let diag = Arc::new(Mutex::new(demo::server(Arc::new(SystemClock::new()))));
    let server = match DoipServer::bind(&bind, demo::entity(), Arc::clone(&diag)) {
        Ok(s) => s,
        Err(e) => {
            log.fatal(format_args!("cannot bind {bind}: {e}"));
            return ExitCode::FAILURE;
        }
    };
    log.info(format_args!(
        "DoIP entity {:#06x} listening on {} (TCP and UDP)",
        demo::ECU_ADDRESS,
        server.local_addr()
    ));
    loop {
        thread::sleep(Duration::from_millis(200));
        if let Some(kind) = diag
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take_reset()
        {
            log.warn(format_args!("ECU reset requested (type {kind:#04x})"));
        }
    }
}
