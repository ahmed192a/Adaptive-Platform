//! `ap-uds-tester`: a DoIP tester that runs a scripted UDS session against an ECU and reports
//! every check, or sends single requests.
//!
//! ```text
//! ap-uds-tester [--ecu HOST:PORT] [--target ADDR]     scripted session (default 127.0.0.1:13400)
//! ap-uds-tester --self-test                           start the demo ECU in-process and test it
//! ap-uds-tester [--ecu HOST:PORT] --send 22F190       one request, response printed as hex
//! ```

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ap_core::SystemClock;
use ap_diag::demo;
use ap_diag::doip::{ClientError, DoipClient, DoipServer};

const QUIET: Duration = Duration::from_millis(300);

fn hex(b: &[u8]) -> String {
    ap_log::hex(b)
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    (0..s.len())
        .step_by(2)
        .map(|i| s.get(i..i + 2).and_then(|p| u8::from_str_radix(p, 16).ok()))
        .collect()
}

struct Session {
    client: DoipClient,
    target: u16,
    passed: usize,
    failed: usize,
}

impl Session {
    fn send(&mut self, req: &[u8]) -> Result<Option<Vec<u8>>, ClientError> {
        self.client.request(self.target, req, QUIET)
    }

    /// Sends `req` and checks the response against `expect` (`None`: no response expected).
    fn check(&mut self, name: &str, req: &str, expect: Option<&str>) -> Option<Vec<u8>> {
        let req = unhex(req).unwrap_or_default();
        let got = self.send(&req);
        let ok = match (&got, expect) {
            (Ok(Some(resp)), Some(prefix)) => hex(resp).starts_with(&prefix.to_lowercase()),
            (Ok(None), None) => true,
            _ => false,
        };
        let shown = match &got {
            Ok(Some(r)) => hex(r),
            Ok(None) => "(no response)".into(),
            Err(e) => format!("error: {e}"),
        };
        println!(
            "{} {name:<44} {} -> {shown}",
            if ok { "PASS" } else { "FAIL" },
            hex(&req)
        );
        if ok {
            self.passed += 1;
        } else {
            self.failed += 1;
        }
        got.ok().flatten()
    }

    fn unlock(&mut self, name: &str, good_key: bool) {
        let Some(resp) = self.check(&format!("{name}: request seed"), "2701", Some("6701")) else {
            return;
        };
        let seed = resp.get(2..).unwrap_or_default();
        let mut key = demo::key_for(seed);
        if !good_key {
            for b in &mut key {
                *b ^= 0xFF;
            }
        }
        let req = format!("2702{}", hex(&key));
        if good_key {
            self.check(&format!("{name}: send key"), &req, Some("6702"));
        } else {
            self.check(
                &format!("{name}: wrong key is refused"),
                &req,
                Some("7f2735"),
            );
        }
    }
}

fn scripted(addr: SocketAddr, target: u16) -> Result<(usize, usize), ClientError> {
    let mut s = Session {
        client: DoipClient::connect(addr, demo::TESTER_ADDRESS)?,
        target,
        passed: 0,
        failed: 0,
    };
    s.check("tester present", "3E00", Some("7e00"));
    s.check(
        "read VIN",
        "22F190",
        Some(&format!("62f190{}", hex(demo::VIN))),
    );
    s.check("read part number", "22F187", Some("62f187"));
    s.check("read two DIDs at once", "22F190F18C", Some("62f190"));
    s.check("unknown DID is out of range", "22FFFF", Some("7f2231"));
    s.check(
        "write refused in default session",
        "2E01001234",
        Some("7f2e7f"),
    );
    s.check("security access refused in default", "2701", Some("7f277f"));
    s.check("enter extended session", "1003", Some("5003"));
    s.check("write configuration DID", "2E01001234", Some("6e0100"));
    s.check("read configuration back", "220100", Some("6201001234"));
    s.check("write with wrong length", "2E010012", Some("7f2e13"));
    s.check("protected write needs security", "2E020042", Some("7f2e33"));
    s.check("key without seed", "270200000000", Some("7f2724"));
    s.unlock("level 1 (bad)", false);
    s.unlock("level 1", true);
    s.check("protected write after unlock", "2E020042", Some("6e0200"));
    s.check("read protected DID", "220200", Some("62020042"));
    s.check("start self-test routine", "31010301", Some("7101030100"));
    s.check("self-test results", "31030301", Some("710303010000000"));
    s.check("unsupported routine operation", "31020301", Some("7f3112"));
    s.check("unknown routine", "31019999", Some("7f3131"));
    s.check("read confirmed DTCs", "190208", Some("59020f12345609"));
    s.check("read pending DTCs", "190204", Some("59020f0abcde04"));
    s.check("clear one DTC", "14123456", Some("54"));
    s.check("cleared DTC is gone", "190208", Some("59020f"));
    s.check("clear all DTCs", "14FFFFFF", Some("54"));
    s.check("tester present, response suppressed", "3E80", None);
    s.check("invalid session", "1009", Some("7f1012"));
    s.check("unsupported service", "8500", Some("7f8511"));
    s.check("request too short", "10", Some("7f1013"));
    s.check("ECU hard reset", "1101", Some("5101"));
    s.check("back to default session", "1001", Some("5001"));
    s.check(
        "security dropped with the session",
        "2E020042",
        Some("7f2e7f"),
    );
    let source = s.client.alive_check()?;
    let alive = source == target;
    println!(
        "{} {:<44} -> {source:#06x}",
        if alive { "PASS" } else { "FAIL" },
        "DoIP alive check"
    );
    if alive {
        s.passed += 1;
    } else {
        s.failed += 1;
    }
    Ok((s.passed, s.failed))
}

fn main() -> ExitCode {
    let mut ecu = "127.0.0.1:13400".to_owned();
    let mut target = demo::ECU_ADDRESS;
    let mut send: Option<String> = None;
    let mut self_test = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--ecu" => ecu = args.next().unwrap_or_default(),
            "--target" => {
                target = args
                    .next()
                    .and_then(|v| u16::from_str_radix(v.trim_start_matches("0x"), 16).ok())
                    .unwrap_or(target);
            }
            "--send" => send = args.next(),
            "--self-test" => self_test = true,
            _ => {
                eprintln!(
                    "usage: ap-uds-tester [--ecu HOST:PORT] [--target HEX] [--send HEX | --self-test]"
                );
                return ExitCode::from(2);
            }
        }
    }
    let _local;
    let addr: SocketAddr = if self_test {
        let diag = Arc::new(Mutex::new(demo::server(Arc::new(SystemClock::new()))));
        match DoipServer::bind("127.0.0.1:0", demo::entity(), diag) {
            Ok(s) => {
                let a = s.local_addr();
                _local = s;
                a
            }
            Err(e) => {
                eprintln!("cannot start the in-process ECU: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        match ecu.parse() {
            Ok(a) => a,
            Err(e) => {
                eprintln!("--ecu {ecu}: {e}");
                return ExitCode::from(2);
            }
        }
    };

    if let Some(req) = send {
        let Some(bytes) = unhex(&req) else {
            eprintln!("--send expects hex");
            return ExitCode::from(2);
        };
        return match DoipClient::connect(addr, demo::TESTER_ADDRESS)
            .and_then(|mut c| c.request(target, &bytes, QUIET))
        {
            Ok(Some(r)) => {
                println!("{}", hex(&r));
                ExitCode::SUCCESS
            }
            Ok(None) => {
                println!("(no response)");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }

    match scripted(addr, target) {
        Ok((passed, 0)) => {
            println!("\n{passed} checks passed");
            ExitCode::SUCCESS
        }
        Ok((passed, failed)) => {
            println!("\n{passed} passed, {failed} FAILED");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("session aborted: {e}");
            ExitCode::FAILURE
        }
    }
}
