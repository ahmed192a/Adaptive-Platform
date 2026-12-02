//! `nm-bus-monitor`: network management on a shared bus.
//!
//! ```text
//! nm-bus-monitor                                      three simulated nodes on a virtual clock
//! nm-bus-monitor --node N --listen ADDR --peer ADDR [--peer ADDR] [--request-for SECS]
//!                                                     one node as a process on a UDP bus
//! ```

use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ap_core::{ManualClock, SystemClock};
use ap_nm::udp::UdpBus;
use ap_nm::{Config, NetworkManager, State};

fn simulate() {
    let clock = Arc::new(ManualClock::new());
    let mut nodes: Vec<NetworkManager> = (1..=3)
        .map(|id| {
            NetworkManager::new(
                Config {
                    node_id: id,
                    ..Config::default()
                },
                clock.clone(),
            )
        })
        .collect();
    let mut last: Vec<State> = nodes.iter().map(NetworkManager::state).collect();
    let script: &[(u64, usize, bool)] = &[
        (500, 0, true),
        (4000, 1, true),
        (6000, 0, false),
        (8000, 1, false),
    ];
    for t in (0..=14_000u64).step_by(50) {
        for &(at, node, request) in script.iter().filter(|(at, _, _)| *at == t) {
            println!(
                "{:>6} ms  node {} {}",
                at,
                node + 1,
                if request {
                    "requests the network"
                } else {
                    "releases the network"
                }
            );
            if let Some(n) = nodes.get_mut(node) {
                if request {
                    n.network_request();
                } else {
                    n.network_release();
                }
            }
        }
        let sent: Vec<_> = nodes.iter_mut().filter_map(NetworkManager::poll).collect();
        for pdu in &sent {
            for n in &mut nodes {
                n.on_pdu(pdu);
            }
        }
        for (i, n) in nodes.iter().enumerate() {
            if last.get(i) != Some(&n.state()) {
                println!("{t:>6} ms  node {} -> {:?}", i + 1, n.state());
                if let Some(l) = last.get_mut(i) {
                    *l = n.state();
                }
            }
        }
        clock.advance(Duration::from_millis(50));
    }
}

fn real(args: &[(String, String)]) -> Result<(), String> {
    let node: u8 = ap_demos::arg(args, "node")
        .and_then(|v| v.parse().ok())
        .ok_or("--node N is required")?;
    let listen = ap_demos::arg(args, "listen").ok_or("--listen ADDR is required")?;
    let peers = args
        .iter()
        .filter(|(n, _)| n == "peer")
        .map(|(_, v)| v.parse().map_err(|e| format!("--peer {v}: {e}")))
        .collect::<Result<Vec<_>, _>>()?;
    let request_for = ap_demos::arg(args, "request-for").and_then(|v| v.parse::<u64>().ok());
    let bus = UdpBus::bind(listen, peers).map_err(|e| e.to_string())?;
    let mut nm = NetworkManager::new(
        Config {
            node_id: node,
            ..Config::default()
        },
        Arc::new(SystemClock::new()),
    );
    let start = Instant::now();
    if request_for.is_some() {
        nm.network_request();
    }
    let mut last = None;
    loop {
        if request_for.is_some_and(|s| start.elapsed() >= Duration::from_secs(s))
            && nm.state() == State::NormalOperation
        {
            nm.network_release();
        }
        while let Some(pdu) = bus.try_recv().map_err(|e| e.to_string())? {
            nm.on_pdu(&pdu);
        }
        if let Some(pdu) = nm.poll() {
            bus.send(&pdu).map_err(|e| e.to_string())?;
        }
        if last != Some(nm.state()) {
            println!(
                "{:>6} ms  node {node} -> {:?}",
                start.elapsed().as_millis(),
                nm.state()
            );
            last = Some(nm.state());
            if nm.state() == State::BusSleep && start.elapsed() > Duration::from_secs(1) {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn main() -> ExitCode {
    let args = ap_demos::parse_args(std::env::args().skip(1));
    if ap_demos::arg(&args, "node").is_none() {
        simulate();
        return ExitCode::SUCCESS;
    }
    match real(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nm-bus-monitor: {e}");
            ExitCode::FAILURE
        }
    }
}
