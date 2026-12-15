//! `ap-diag-ecu`: the demo ECU, reachable over DoIP and over ISO-TP on a virtual CAN bus.
//!
//! ```text
//! ap-diag-ecu [--bind ADDR]                    DoIP on ADDR (default 0.0.0.0:13400)
//!             [--can ADDR --can-peer ADDR...]  ISO-TP on a UDP virtual CAN bus (ids 0x7E0/0x7E8, 0x7DF)
//!             [--dtc-store FILE]               keep the fault memory in a persistency file
//! ```
//!
//! An `ECUReset` starts a new operation cycle of the fault memory.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use ap_core::SystemClock;
use ap_diag::demo;
use ap_diag::doip::{DOIP_PORT, DoipServer};
use ap_diag::isotp::{self, Config, IsoTpSocket, UdpCan};
use ap_log::{ConsoleSink, Level, Logger};

struct Options {
    bind: String,
    can: Option<String>,
    can_peers: Vec<SocketAddr>,
    dtc_store: Option<PathBuf>,
}

fn parse() -> Result<Options, String> {
    let mut o = Options {
        bind: format!("0.0.0.0:{DOIP_PORT}"),
        can: None,
        can_peers: Vec::new(),
        dtc_store: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let value = args.next().ok_or_else(|| format!("{a} needs a value"))?;
        match a.as_str() {
            "--bind" => o.bind = value,
            "--can" => o.can = Some(value),
            "--can-peer" => o.can_peers.push(
                value
                    .parse()
                    .map_err(|e| format!("--can-peer {value}: {e}"))?,
            ),
            "--dtc-store" => o.dtc_store = Some(value.into()),
            _ => return Err(format!("unknown option {a}")),
        }
    }
    Ok(o)
}

fn main() -> ExitCode {
    let log = Logger::new("DIAG", "ecu", Level::Info, Arc::new(ConsoleSink));
    let o = match parse() {
        Ok(o) => o,
        Err(e) => {
            log.error(format_args!(
                "{e}\nusage: ap-diag-ecu [--bind ADDR] [--can ADDR --can-peer ADDR...] [--dtc-store FILE]"
            ));
            return ExitCode::from(2);
        }
    };
    let clock = Arc::new(SystemClock::new());
    let server = match &o.dtc_store {
        Some(path) => match demo::persistent_server(clock, path) {
            Ok(s) => s,
            Err(e) => {
                log.fatal(format_args!("fault memory {}: {e}", path.display()));
                return ExitCode::FAILURE;
            }
        },
        None => demo::server(clock),
    };
    let diag = Arc::new(Mutex::new(server));
    let doip = match DoipServer::bind(&o.bind, demo::entity(), Arc::clone(&diag)) {
        Ok(s) => s,
        Err(e) => {
            log.fatal(format_args!("cannot bind {}: {e}", o.bind));
            return ExitCode::FAILURE;
        }
    };
    log.info(format_args!(
        "DoIP entity {:#06x} listening on {} (TCP and UDP)",
        demo::ECU_ADDRESS,
        doip.local_addr()
    ));
    if let Some(addr) = &o.can {
        let can = match UdpCan::bind(addr, o.can_peers.clone()) {
            Ok(c) => c,
            Err(e) => {
                log.fatal(format_args!("cannot bind the CAN bus on {addr}: {e}"));
                return ExitCode::FAILURE;
            }
        };
        log.info(format_args!(
            "ISO-TP on virtual CAN {addr}: requests {:#05x} (functional {:#05x}), responses {:#05x}",
            demo::CAN_REQUEST_ID,
            demo::CAN_FUNCTIONAL_ID,
            demo::CAN_RESPONSE_ID
        ));
        let diag = Arc::clone(&diag);
        let can_log = log.clone();
        thread::spawn(move || {
            let mut socket = IsoTpSocket::new(can, demo::ecu_can_addressing(), Config::default());
            if let Err(e) = isotp::serve(&mut socket, &diag, &AtomicBool::new(false)) {
                can_log.error(format_args!("CAN bus failed: {e}"));
            }
        });
    }
    let mut store_error = String::new();
    loop {
        thread::sleep(Duration::from_millis(200));
        let mut d = diag.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(kind) = d.take_reset() {
            log.warn(format_args!(
                "ECU reset requested (type {kind:#04x}): new operation cycle"
            ));
            d.dtcs().start_operation_cycle();
        }
        if let Some(rate) = d.take_link_transition() {
            log.info(format_args!("link switched to {rate} bit/s"));
        }
        let error = d
            .dtcs()
            .store_error()
            .map(ToString::to_string)
            .unwrap_or_default();
        if error != store_error {
            if !error.is_empty() {
                log.error(format_args!("saving the fault memory failed: {error}"));
            }
            store_error = error;
        }
    }
}
