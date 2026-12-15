//! `ap-cloud`: the update server. Serves `/index.json` and `/packages/<file>` from a directory of
//! signed `.apkg` files; the index is rebuilt on every request, so dropping a file in publishes it.
//!
//! ```text
//! ap-cloud --dir DIR [--bind ADDR]       (default 0.0.0.0:8888)
//! ```

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use ap_http::{Request, Response, Server};
use ap_log::{ConsoleSink, Level, Logger};
use ap_ota::cloud_response;

fn handle(dir: &Path, req: &Request, log: &Logger) -> Response {
    let response = cloud_response(dir, req);
    log.info(format_args!(
        "{} {} -> {}",
        req.method, req.path, response.status
    ));
    response
}

fn main() -> ExitCode {
    let log = Logger::new("CLD", "http", Level::Info, Arc::new(ConsoleSink));
    let mut dir = None;
    let mut bind = "0.0.0.0:8888".to_owned();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match (a.as_str(), args.next()) {
            ("--dir", Some(v)) => dir = Some(PathBuf::from(v)),
            ("--bind", Some(v)) => bind = v,
            _ => dir = None,
        }
    }
    let Some(dir) = dir else {
        log.error(format_args!("usage: ap-cloud --dir DIR [--bind ADDR]"));
        return ExitCode::from(2);
    };
    let l = log.clone();
    let d = dir.clone();
    let server = match Server::bind(&bind, Arc::new(move |req: &Request| handle(&d, req, &l))) {
        Ok(s) => s,
        Err(e) => {
            log.fatal(format_args!("cannot bind {bind}: {e}"));
            return ExitCode::FAILURE;
        }
    };
    log.info(format_args!(
        "serving {} at http://{}",
        dir.display(),
        server.local_addr()
    ));
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}
