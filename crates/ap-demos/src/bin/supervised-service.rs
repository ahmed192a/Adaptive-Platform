//! `supervised-service`: a process under alive supervision.
//!
//! Reports a checkpoint every 100 ms. With `--fail-after N` it stops after N reports.
//!
//! * By default it supervises itself: the supervision expires and the process exits with status
//!   3, which execution management reports to state management as an execution error.
//! * With `--phm SOCKET` it reports to the health management daemon as entity `--entity NAME`
//!   (default `supervised`) and keeps running when it stops reporting, like a hung process; the
//!   daemon notices and state management restarts its function group.
//!
//! ```text
//! supervised-service [--fail-after N] [--phm SOCKET [--entity NAME]]
//! ```

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use ap_core::SystemClock;
use ap_phm::platform::CheckpointReporter;
use ap_phm::{CheckpointId, Status, Supervision, Supervisor};

const ALIVE: CheckpointId = CheckpointId(1);

/// Reports to the daemon, then hangs once the reports run out.
fn remote(socket: &str, entity: &str, fail_after: Option<u32>) -> ExitCode {
    let reporter = match CheckpointReporter::connect(socket, entity) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("supervised-service: health management at {socket}: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("supervised-service: reporting checkpoints to {socket} as `{entity}`");
    ap_demos::report_running();
    let mut reports = 0u32;
    loop {
        if fail_after.is_none_or(|n| reports < n) {
            if let Err(e) = reporter.report(ALIVE) {
                eprintln!("supervised-service: report failed: {e}");
            }
            reports += 1;
            if fail_after == Some(reports) {
                println!("supervised-service: stuck after {reports} checkpoints");
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn main() -> ExitCode {
    let args = ap_demos::parse_args(std::env::args().skip(1));
    let fail_after = ap_demos::arg(&args, "fail-after").and_then(|v| v.parse::<u32>().ok());
    if let Some(socket) = ap_demos::arg(&args, "phm") {
        let entity = ap_demos::arg(&args, "entity").unwrap_or("supervised");
        return remote(socket, entity, fail_after);
    }
    ap_demos::report_running();
    let mut phm = Supervisor::new(Arc::new(SystemClock::new()));
    let alive = ALIVE;
    let id = phm.add(
        "worker_alive",
        Supervision::Alive {
            checkpoint: alive,
            cycle: Duration::from_millis(500),
            min: 3,
            max: 8,
        },
        1,
    );
    let expired = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&expired);
    phm.set_recovery(move |e| {
        eprintln!("supervised-service: supervision `{}` expired", e.name);
        flag.store(true, Ordering::Release);
    });
    let mut reports = 0u32;
    loop {
        if fail_after.is_none_or(|n| reports < n) {
            phm.report(alive);
            reports += 1;
        }
        phm.tick();
        if expired.load(Ordering::Acquire) {
            return ExitCode::from(3);
        }
        if reports % 10 == 0 && phm.status(id) == Some(Status::Ok) {
            println!("supervised-service: {reports} checkpoints, supervision ok");
        }
        thread::sleep(Duration::from_millis(100));
    }
}
