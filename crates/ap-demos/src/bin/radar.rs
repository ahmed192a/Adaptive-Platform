//! `radar`: the reference vehicle sensor as a SOME/IP service.
//!
//! ```text
//! radar                     run sensor and client in one process (default)
//! radar --serve SOCKET      offer the service on a Unix socket and emit brake events
//! radar --client SOCKET     call the methods and print five brake events
//! ```

use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use ap_com::message::ReturnCode;
use ap_com::transport::LocalAddr;
use ap_demos::radar;

struct Radar {
    position: i32,
    range: f64,
}

impl radar::Service for Radar {
    fn calibrate(&mut self, config: String) -> Result<bool, ReturnCode> {
        match config.as_str() {
            "long" => self.range = 250.0,
            "short" => self.range = 60.0,
            _ => return Ok(false),
        }
        Ok(true)
    }
    fn adjust(&mut self, position: i32, speed: u32) -> Result<(bool, i32), ReturnCode> {
        if speed == 0 || !(-45..=45).contains(&position) {
            return Ok((false, self.position));
        }
        self.position = position;
        Ok((true, position))
    }
    fn range(&mut self) -> Result<f64, ReturnCode> {
        Ok(self.range)
    }
}

fn emit(skeleton: &radar::Skeleton, rounds: u32) {
    for i in 0..rounds {
        let distance = 30.0 - f64::from(i % 8) * 3.5;
        if let Ok(n) = skeleton.brake_event(&distance) {
            println!("sensor: obstacle at {distance:.1} m -> {n} subscriber(s)");
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn client(addr: &LocalAddr) -> Result<(), ap_com::ComError> {
    let proxy = radar::Proxy::connect(addr)?;
    println!(
        "client: calibrate(\"long\") = {}",
        proxy.calibrate("long".into())?
    );
    println!(
        "client: calibrate(\"warp\") = {}",
        proxy.calibrate("warp".into())?
    );
    println!("client: adjust(30, 5)     = {:?}", proxy.adjust(30, 5)?);
    println!("client: adjust(90, 5)     = {:?}", proxy.adjust(90, 5)?);
    println!("client: range()           = {} m", proxy.range()?);
    let brakes = proxy.brake_event()?;
    for _ in 0..5 {
        println!(
            "client: BRAKE, obstacle at {:.1} m",
            brakes.recv_timeout(Duration::from_secs(5))?
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    let args = ap_demos::parse_args(std::env::args().skip(1));
    let sensor = Radar {
        position: 0,
        range: 120.0,
    };
    let result = if let Some(path) = ap_demos::arg(&args, "serve") {
        radar::Skeleton::offer_unix(path, sensor).map(|s| {
            println!("sensor: offering radar service at {path}");
            ap_demos::report_running();
            emit(&s, u32::MAX);
        })
    } else if let Some(path) = ap_demos::arg(&args, "client") {
        client(&LocalAddr::Unix(path.into()))
    } else {
        radar::Skeleton::offer_tcp("127.0.0.1:0", sensor).and_then(|s| {
            let addr = s.local_addr().clone();
            let c = thread::spawn(move || client(&addr));
            thread::sleep(Duration::from_millis(300));
            emit(&s, 8);
            c.join().unwrap_or(Err(ap_com::ComError::Disconnected))
        })
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("radar: {e}");
            ExitCode::FAILURE
        }
    }
}
