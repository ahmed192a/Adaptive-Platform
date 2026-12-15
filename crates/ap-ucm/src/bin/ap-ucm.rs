//! `ap-ucm`: the update and configuration management process.
//!
//! ```text
//! ap-ucm --root DIR --trust HEX_PUBKEY[,HEX...] (--service SOCKET | --tcp ADDR)
//!        [--sm SM_SOCKET] [--max-boot-attempts N]
//! ```
//!
//! With `--sm` the affected function groups are switched through state management during an
//! update; without it packages are installed without touching running software.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ap_com::transport::LocalAddr;
use ap_log::{ConsoleSink, Level, Logger};
use ap_sm::service::sm_service;
use ap_ucm::manager::{NoHooks, PackageManager, UpdateHooks};
use ap_ucm::service::{SmHooks, UcmProvider, ucm_service};

const USAGE: &str = "usage: ap-ucm --root DIR --trust HEX[,HEX] (--service SOCKET | --tcp ADDR) [--sm SM_SOCKET] [--max-boot-attempts N]";

struct Args {
    root: PathBuf,
    trust: Vec<[u8; 32]>,
    service: Option<PathBuf>,
    tcp: Option<String>,
    sm: Option<PathBuf>,
    max_boot_attempts: u64,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        root: PathBuf::new(),
        trust: Vec::new(),
        service: None,
        tcp: None,
        sm: None,
        max_boot_attempts: 3,
    };
    let mut root = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--root" => root = Some(PathBuf::from(value("--root")?)),
            "--trust" => {
                for hex in value("--trust")?.split(',') {
                    let key = ap_crypto::from_hex(hex)
                        .and_then(|k| <[u8; 32]>::try_from(k).ok())
                        .ok_or(format!("--trust: `{hex}` is not a 32-byte hex key"))?;
                    a.trust.push(key);
                }
            }
            "--service" => a.service = Some(value("--service")?.into()),
            "--tcp" => a.tcp = Some(value("--tcp")?),
            "--sm" => a.sm = Some(value("--sm")?.into()),
            "--max-boot-attempts" => {
                a.max_boot_attempts = value("--max-boot-attempts")?
                    .parse()
                    .map_err(|e| format!("{e}"))?;
            }
            _ => return Err(USAGE.into()),
        }
    }
    a.root = root.ok_or(USAGE)?;
    if a.trust.is_empty() || (a.service.is_none() && a.tcp.is_none()) {
        return Err(USAGE.into());
    }
    Ok(a)
}

fn serve<H: UpdateHooks + 'static>(args: &Args, hooks: H, log: &Logger) -> Result<(), String> {
    let mut pm =
        PackageManager::open(&args.root, args.trust.clone(), hooks).map_err(|e| e.to_string())?;
    pm.set_max_boot_attempts(args.max_boot_attempts);
    if pm.on_startup().map_err(|e| e.to_string())? {
        log.warn(format_args!(
            "an unfinished update failed {} starts and was rolled back",
            args.max_boot_attempts
        ));
    }
    for c in pm.sw_cluster_info() {
        log.info(format_args!(
            "installed: {} {} ({})",
            c.name, c.version, c.state
        ));
    }
    let provider = UcmProvider(Arc::new(Mutex::new(pm)));
    let skeleton = match (&args.service, &args.tcp) {
        (Some(path), _) => ucm_service::Skeleton::offer_unix(path, provider),
        (None, Some(addr)) => ucm_service::Skeleton::offer_tcp(addr, provider),
        (None, None) => return Err(USAGE.into()),
    }
    .map_err(|e| e.to_string())?;
    log.info(format_args!(
        "package management offered at {:?}",
        skeleton.local_addr()
    ));
    if let Some(Err(e)) = ap_exec::control::report_running() {
        log.warn(format_args!("cannot report Running: {e}"));
    }
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

fn main() -> ExitCode {
    let log = Logger::new("UCM", "main", Level::Info, Arc::new(ConsoleSink));
    let result = parse_args().and_then(|args| match &args.sm {
        Some(path) => {
            // State management may still be starting: retry for a few seconds.
            let addr = LocalAddr::Unix(path.clone());
            let mut attempt = 0;
            let proxy = loop {
                match sm_service::Proxy::connect(&addr) {
                    Ok(p) => break p,
                    Err(e) if attempt >= 50 => {
                        return Err(format!("state management at {}: {e}", path.display()));
                    }
                    Err(_) => {
                        attempt += 1;
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            };
            serve(&args, SmHooks::new(proxy), &log)
        }
        None => serve(&args, NoHooks, &log),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            log.fatal(format_args!("{msg}"));
            ExitCode::FAILURE
        }
    }
}
