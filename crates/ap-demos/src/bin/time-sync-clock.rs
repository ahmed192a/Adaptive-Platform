//! `time-sync-clock`: time synchronization.
//!
//! ```text
//! time-sync-clock [--seconds N]          a time base following a simulated provider that runs fast
//!                                        and jumps once (virtual clock)
//! time-sync-clock --serve ADDR           an SNTP server handing out the system time (stratum 2)
//! time-sync-clock --sntp ADDR [--seconds N]   a time base following an SNTP server
//! ```

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use ap_core::{Clock, ManualClock, SystemClock};
use ap_tsync::provider::{SntpClient, SntpServer, SystemProvider, TimeProvider, TimeSource};
use ap_tsync::{Config, TimeBase};

fn serve(addr: &str) {
    let source: TimeSource = Arc::new(|| SystemProvider.sample().ok().map(|s| s.time));
    match SntpServer::bind(addr, 2, *b"LOCL", source) {
        Ok(server) => {
            println!("SNTP server on {}", server.local_addr());
            ap_demos::report_running();
            loop {
                thread::sleep(Duration::from_secs(3600));
            }
        }
        Err(e) => eprintln!("time-sync-clock: {addr}: {e}"),
    }
}

fn follow(addr: &str, seconds: u64) {
    let mut client = match SntpClient::new(addr, Duration::from_secs(1)) {
        Ok(c) => c,
        Err(e) => return eprintln!("time-sync-clock: {addr}: {e}"),
    };
    let mut tb = TimeBase::new(Config::default(), Arc::new(SystemClock::new()));
    for _ in 0..seconds {
        match client.sample() {
            Ok(s) => {
                tb.update(s.time);
                let now = tb.now().unwrap_or_default();
                println!(
                    "global {:.3} s (stratum {}, delay {:.3} ms){}",
                    now.as_secs_f64(),
                    s.stratum,
                    s.delay.as_secs_f64() * 1e3,
                    if tb.status().time_leap { " LEAP" } else { "" }
                );
            }
            Err(e) => println!("no sample: {e}"),
        }
        thread::sleep(Duration::from_secs(1));
    }
}

fn main() {
    let args = ap_demos::parse_args(std::env::args().skip(1));
    let seconds: u64 = ap_demos::arg(&args, "seconds")
        .and_then(|v| v.parse().ok())
        .unwrap_or(12);
    if let Some(addr) = ap_demos::arg(&args, "serve") {
        return serve(addr);
    }
    if let Some(addr) = ap_demos::arg(&args, "sntp") {
        return follow(addr, seconds);
    }
    let clock = Arc::new(ManualClock::new());
    let mut tb = TimeBase::new(Config::default(), clock.clone());
    let epoch = Duration::from_secs(1_767_225_600); // 2026-01-01T00:00:00Z
    println!("  local s   global time (s)    provider - ours   flags");
    for tick in 0..=seconds * 4 {
        let local = clock.now();
        // The provider runs 200 ppm fast and jumps by 2 s once.
        let mut provider = epoch + local + local / 5_000;
        if tick >= seconds * 2 {
            provider += Duration::from_secs(2);
        }
        if tick % 4 == 0 && tick != seconds * 4 - 8 {
            tb.update(provider);
        }
        if let Ok(now) = tb.now() {
            let s = tb.status();
            #[allow(clippy::cast_precision_loss)]
            let diff_ms = (provider.as_nanos() as f64 - now.as_nanos() as f64) / 1e6;
            println!(
                "{:>8.2}   {:>16.3}   {:>+12.3} ms   {}{}{}",
                local.as_secs_f64(),
                now.as_secs_f64(),
                diff_ms,
                if s.synchronized { "SYNC " } else { "" },
                if s.time_leap { "LEAP " } else { "" },
                if s.timeout { "TIMEOUT" } else { "" },
            );
        }
        clock.advance(Duration::from_millis(250));
    }
    println!(
        "rate deviation measured: {:+.1} ppm",
        tb.rate_deviation() * 1e6
    );
}
