//! `ap-ota`: the OTA client. Polls the update server and installs newer packages through UCM.
//!
//! ```text
//! ap-ota --server http://HOST:PORT (--ucm SOCKET | --ucm-tcp ADDR) [--cache DIR] [--interval SECS] [--once]
//! ```

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use ap_com::transport::LocalAddr;
use ap_log::{ConsoleSink, Level, Logger};
use ap_ucm::service::ucm_service;

const USAGE: &str = "usage: ap-ota --server URL (--ucm SOCKET | --ucm-tcp ADDR) [--cache DIR] [--interval SECS] [--once]";

fn main() -> ExitCode {
    let log = Logger::new("OTA", "main", Level::Info, Arc::new(ConsoleSink));
    let (mut server, mut ucm, mut cache, mut interval, mut once) =
        (None, None, PathBuf::from("ota-cache"), 60u64, false);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--server" => server = args.next(),
            "--ucm" => ucm = args.next().map(|p| LocalAddr::Unix(p.into())),
            "--ucm-tcp" => ucm = args.next().and_then(|a| a.parse().ok()).map(LocalAddr::Tcp),
            "--cache" => cache = args.next().map_or(cache, PathBuf::from),
            "--interval" => interval = args.next().and_then(|v| v.parse().ok()).unwrap_or(interval),
            "--once" => once = true,
            _ => server = None,
        }
    }
    let (Some(server), Some(ucm)) = (server, ucm) else {
        log.error(format_args!("{USAGE}"));
        return ExitCode::from(2);
    };
    loop {
        let round = ucm_service::Proxy::connect(&ucm)
            .map_err(|e| ap_ota::OtaError::Ucm(e.to_string()))
            .and_then(|proxy| {
                ap_ota::update_once(&server, &proxy, &cache, Duration::from_secs(30))
            });
        let failed = match round {
            Ok(installed) if installed.is_empty() => {
                log.info(format_args!("up to date"));
                false
            }
            Ok(installed) => {
                for e in &installed {
                    log.info(format_args!("installed {} {}", e.name, e.version));
                }
                false
            }
            Err(e) => {
                log.error(format_args!("update failed: {e}"));
                true
            }
        };
        if once {
            return if failed {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
        }
        thread::sleep(Duration::from_secs(interval));
    }
}
