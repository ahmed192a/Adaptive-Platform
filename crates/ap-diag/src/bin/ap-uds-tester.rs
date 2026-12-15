//! `ap-uds-tester`: a tester that runs a scripted UDS session against an ECU and reports every
//! check, or sends single requests. It talks DoIP, or ISO-TP on a UDP virtual CAN bus.
//!
//! ```text
//! ap-uds-tester [--ecu HOST:PORT] [--target ADDR]     scripted session over DoIP (default 127.0.0.1:13400)
//! ap-uds-tester --can ADDR --can-peer ADDR            scripted session over ISO-TP (ids 0x7E0/0x7E8)
//! ap-uds-tester --self-test                           both transports against in-process ECUs
//! ap-uds-tester [transport options] --send 22F190     one request, response printed as hex
//! ```

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ap_core::SystemClock;
use ap_diag::doip::{DoipClient, DoipServer};
use ap_diag::isotp::{self, Config, IsoTpSocket, UdpCan};
use ap_diag::{DiagnosticServer, demo};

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

/// The connection to the ECU.
enum Link {
    Doip { client: DoipClient, target: u16 },
    Can(IsoTpSocket<UdpCan>),
}

impl Link {
    fn doip(addr: SocketAddr, target: u16) -> Result<Self, String> {
        let client = DoipClient::connect(addr, demo::TESTER_ADDRESS).map_err(|e| e.to_string())?;
        Ok(Self::Doip { client, target })
    }

    fn can(bind: &str, peer: SocketAddr) -> Result<Self, String> {
        let can = UdpCan::bind(bind, vec![peer]).map_err(|e| format!("--can {bind}: {e}"))?;
        Ok(Self::Can(IsoTpSocket::new(
            can,
            demo::tester_can_addressing(),
            Config::default(),
        )))
    }

    fn request(&mut self, req: &[u8]) -> Result<Option<Vec<u8>>, String> {
        match self {
            Self::Doip { client, target } => client
                .request(*target, req, QUIET)
                .map_err(|e| e.to_string()),
            Self::Can(socket) => socket.request(req, QUIET).map_err(|e| e.to_string()),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Doip { .. } => "DoIP",
            Self::Can(_) => "ISO-TP on virtual CAN",
        }
    }
}

struct Session {
    link: Link,
    passed: usize,
    failed: usize,
}

impl Session {
    fn tally(&mut self, ok: bool) {
        if ok {
            self.passed += 1;
        } else {
            self.failed += 1;
        }
    }

    /// Sends `req` and checks the response against `expect` (`None`: no response expected).
    fn check(&mut self, name: &str, req: &str, expect: Option<&str>) -> Option<Vec<u8>> {
        let req = unhex(req).unwrap_or_default();
        let got = self.link.request(&req);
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
        self.tally(ok);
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

/// The scripted session; expects the demo ECU in its start-up state.
fn scripted(link: Link) -> (usize, usize) {
    println!("UDS session over {}\n", link.name());
    let mut s = Session {
        link,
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
    s.check(
        "communication control refused in default",
        "280301",
        Some("7f287f"),
    );
    s.check("DTC setting refused in default", "8502", Some("7f857f"));
    s.check(
        "define DID F300 from VIN and serial number",
        "2C01F300F1900104F18C0108",
        Some("6c01f300"),
    );
    s.check(
        "read dynamically defined DID",
        "22F300",
        Some(&format!("62f300{}{}", hex(b"APRU"), hex(b"SN000042"))),
    );
    s.check("clear DID F300", "2C03F300", Some("6c03f300"));
    s.check("cleared DID is gone", "22F300", Some("7f2231"));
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
    s.check("disable normal transmission", "280101", Some("6801"));
    s.check("invalid communication type", "280100", Some("7f2831"));
    s.check("DTC setting off", "8502", Some("c502"));
    s.check("DTC setting on", "8501", Some("c501"));
    s.check("link control: verify 500 kbit/s", "870112", Some("c701"));
    s.check("link control: transition", "8703", Some("c703"));
    s.check("transition without verification", "8703", Some("7f8724"));
    s.check("count confirmed DTCs", "190108", Some("59010f010001"));
    s.check("supported DTCs", "190A", Some("590a0f123456090abcde04"));
    s.check(
        "occurrence counter of DTC 123456",
        "1906123456FF",
        Some("5906123456090101"),
    );
    s.check("read confirmed DTCs", "190208", Some("59020f12345609"));
    s.check("read pending DTCs", "190204", Some("59020f0abcde04"));
    s.check("clear one DTC", "14123456", Some("54"));
    s.check("cleared DTC is gone", "190208", Some("59020f"));
    s.check("clear all DTCs", "14FFFFFF", Some("54"));
    s.check("tester present, response suppressed", "3E80", None);
    s.check("invalid session", "1009", Some("7f1012"));
    s.check("unsupported service", "8300", Some("7f8311"));
    s.check("request too short", "10", Some("7f1013"));
    s.check("ECU hard reset", "1101", Some("5101"));
    s.check("back to default session", "1001", Some("5001"));
    s.check(
        "security dropped with the session",
        "2E020042",
        Some("7f2e7f"),
    );
    if let Link::Doip { client, target } = &mut s.link {
        let target = *target;
        let (ok, shown) = match client.alive_check() {
            Ok(source) => (source == target, format!("{source:#06x}")),
            Err(e) => (false, format!("error: {e}")),
        };
        println!(
            "{} {:<44} -> {shown}",
            if ok { "PASS" } else { "FAIL" },
            "DoIP alive check"
        );
        s.tally(ok);
    }
    println!();
    (s.passed, s.failed)
}

/// A demo ECU on DoIP in this process; the server lives as long as the returned value.
fn local_doip_ecu() -> Result<(DoipServer, SocketAddr), String> {
    let diag = Arc::new(Mutex::new(demo::server(Arc::new(SystemClock::new()))));
    let server = DoipServer::bind("127.0.0.1:0", demo::entity(), diag)
        .map_err(|e| format!("cannot start the in-process ECU: {e}"))?;
    let addr = server.local_addr();
    Ok((server, addr))
}

/// A demo ECU on a virtual CAN bus in this process; returns its bus address and a stop flag.
fn local_can_ecu(tester: SocketAddr) -> Result<(SocketAddr, Arc<AtomicBool>), String> {
    let can = UdpCan::bind("127.0.0.1:0", vec![tester]).map_err(|e| e.to_string())?;
    let addr = can.local_addr().map_err(|e| e.to_string())?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let diag: Mutex<DiagnosticServer> = Mutex::new(demo::server(Arc::new(SystemClock::new())));
    thread::spawn(move || {
        let mut socket = IsoTpSocket::new(can, demo::ecu_can_addressing(), Config::default());
        isotp::serve(&mut socket, &diag, &flag)
    });
    Ok((addr, stop))
}

fn self_test() -> Result<(usize, usize), String> {
    let (_server, addr) = local_doip_ecu()?;
    let (p1, f1) = scripted(Link::doip(addr, demo::ECU_ADDRESS)?);

    let mut tester = UdpCan::bind("127.0.0.1:0", vec![]).map_err(|e| e.to_string())?;
    let (ecu, stop) = local_can_ecu(tester.local_addr().map_err(|e| e.to_string())?)?;
    tester.add_peer(ecu);
    let socket = IsoTpSocket::new(tester, demo::tester_can_addressing(), Config::default());
    let (p2, f2) = scripted(Link::Can(socket));
    stop.store(true, Ordering::Relaxed);
    Ok((p1 + p2, f1 + f2))
}

struct Options {
    ecu: String,
    target: u16,
    can: Option<String>,
    can_peer: Option<SocketAddr>,
    send: Option<String>,
    self_test: bool,
}

fn parse() -> Result<Options, String> {
    let mut o = Options {
        ecu: "127.0.0.1:13400".into(),
        target: demo::ECU_ADDRESS,
        can: None,
        can_peer: None,
        send: None,
        self_test: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--self-test" {
            o.self_test = true;
            continue;
        }
        let v = args.next().ok_or_else(|| format!("{a} needs a value"))?;
        match a.as_str() {
            "--ecu" => o.ecu = v,
            "--target" => {
                o.target = u16::from_str_radix(v.trim_start_matches("0x"), 16)
                    .map_err(|e| format!("--target {v}: {e}"))?;
            }
            "--can" => o.can = Some(v),
            "--can-peer" => {
                o.can_peer = Some(v.parse().map_err(|e| format!("--can-peer {v}: {e}"))?);
            }
            "--send" => o.send = Some(v),
            _ => return Err(format!("unknown option {a}")),
        }
    }
    Ok(o)
}

fn link(o: &Options) -> Result<Link, String> {
    match (&o.can, o.can_peer) {
        (Some(bind), Some(peer)) => Link::can(bind, peer),
        (None, None) => {
            let addr = o.ecu.parse().map_err(|e| format!("--ecu {}: {e}", o.ecu))?;
            Link::doip(addr, o.target)
        }
        _ => Err("--can and --can-peer go together".into()),
    }
}

fn run(o: &Options) -> Result<(usize, usize), String> {
    if o.self_test {
        return self_test();
    }
    let mut link = link(o)?;
    if let Some(req) = &o.send {
        let bytes = unhex(req).ok_or("--send expects hex")?;
        match link.request(&bytes)? {
            Some(r) => println!("{}", hex(&r)),
            None => println!("(no response)"),
        }
        return Ok((0, 0));
    }
    Ok(scripted(link))
}

fn main() -> ExitCode {
    let o = match parse() {
        Ok(o) => o,
        Err(e) => {
            eprintln!(
                "{e}\nusage: ap-uds-tester [--ecu HOST:PORT] [--target HEX] [--can ADDR --can-peer ADDR] [--send HEX | --self-test]"
            );
            return ExitCode::from(2);
        }
    };
    match run(&o) {
        Ok((0, 0)) => ExitCode::SUCCESS,
        Ok((passed, 0)) => {
            println!("{passed} checks passed");
            ExitCode::SUCCESS
        }
        Ok((passed, failed)) => {
            println!("{passed} passed, {failed} FAILED");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
