//! `supervised-service`: a process under alive supervision.
//!
//! Reports a checkpoint every 100 ms. With `--fail-after N` it stops after N reports, the
//! supervision expires and the process exits with status 3, which execution management reports to
//! state management as an execution error.
//!
//! ```text
//! supervised-service [--fail-after N]
//! ```

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use ap_core::SystemClock;
use ap_phm::{CheckpointId, Status, Supervision, Supervisor};

fn main() -> ExitCode {
    let args = ap_demos::parse_args(std::env::args().skip(1));
    let fail_after = ap_demos::arg(&args, "fail-after").and_then(|v| v.parse::<u32>().ok());
    let mut phm = Supervisor::new(Arc::new(SystemClock::new()));
    let alive = CheckpointId(1);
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
