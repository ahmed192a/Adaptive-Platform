//! Shared pieces of the demo applications.
//!
//! | binary | shows |
//! |---|---|
//! | `radar` | a typed SOME/IP service from the `service!` macro: methods and events |
//! | `supervised-service` | alive supervision; exits on expiry so EM reports an execution error |
//! | `nm-bus-monitor` | three NM nodes, simulated or as separate processes on a UDP bus |
//! | `time-sync-clock` | a synchronized time base following a drifting provider |
//! | `persist-logger` | boot counter in key-value storage and a file log |
//! | `secure-vault` | passphrase-protected key slots: generate, sign, verify |

ap_com::service! {
    /// The radar sensor service of the reference vehicle application.
    pub mod radar {
        id = 0x1234, major = 1;
        methods {
            /// Applies a configuration string; returns whether it was accepted.
            1 => fn calibrate(config: String) -> bool;
            /// Moves the antenna; returns success and the new position in degrees.
            2 => fn adjust(position: i32, speed: u32) -> (bool, i32);
            /// Current detection range in metres.
            3 => fn range() -> f64;
        }
        events {
            /// Distance to the nearest obstacle when it is closer than the brake threshold.
            0x8001 => brake_event: f64;
        }
    }
}

/// Parses `--name value` style arguments into pairs; flags without a value get an empty string.
#[must_use]
pub fn parse_args(args: impl Iterator<Item = String>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut args = args.peekable();
    while let Some(a) = args.next() {
        if let Some(name) = a.strip_prefix("--") {
            let value = match args.peek() {
                Some(v) if !v.starts_with("--") => args.next().unwrap_or_default(),
                _ => String::new(),
            };
            out.push((name.to_owned(), value));
        } else {
            out.push((String::new(), a));
        }
    }
    out
}

/// Reports `Running` to execution management when the process was started by it, and prints
/// why not if that fails.
pub fn report_running() {
    if let Some(Err(e)) = ap_exec::control::report_running() {
        eprintln!("cannot report Running to execution management: {e}");
    }
}

/// The value of `--name`, if given.
#[must_use]
pub fn arg<'a>(args: &'a [(String, String)], name: &str) -> Option<&'a str> {
    args.iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argument_parsing() {
        let a = parse_args(
            ["--n", "3", "pos", "--x", "-1", "--once"]
                .into_iter()
                .map(String::from),
        );
        assert_eq!(arg(&a, "n"), Some("3"));
        assert_eq!(arg(&a, "once"), Some(""));
        assert_eq!(arg(&a, "x"), Some("-1"));
        assert_eq!(arg(&a, "missing"), None);
        assert_eq!(arg(&a, ""), Some("pos"));
    }
}
