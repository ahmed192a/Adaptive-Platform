//! `time-sync-clock`: a time base following a provider that runs fast and occasionally jumps.
//!
//! ```text
//! time-sync-clock [--seconds N]
//! ```

use std::sync::Arc;
use std::time::Duration;

use ap_core::{Clock, ManualClock};
use ap_tsync::{Config, TimeBase};

fn main() {
    let args = ap_demos::parse_args(std::env::args().skip(1));
    let seconds: u64 = ap_demos::arg(&args, "seconds")
        .and_then(|v| v.parse().ok())
        .unwrap_or(12);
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
