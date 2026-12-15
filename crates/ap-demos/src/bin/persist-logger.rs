//! `persist-logger`: counts its starts in key-value storage and logs to the console and a file.
//!
//! ```text
//! persist-logger [--dir DIR]
//! ```

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use ap_log::{ConsoleSink, FileSink, Level, Logger, TeeSink};
use ap_per::{KeyValueStorage, Value};

fn run(dir: &PathBuf) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let file = FileSink::open(dir.join("persist-logger.log")).map_err(|e| e.to_string())?;
    let log = Logger::new(
        "PLOG",
        "main",
        Level::Info,
        Arc::new(TeeSink(vec![Arc::new(ConsoleSink), Arc::new(file)])),
    );
    let mut kv = KeyValueStorage::open(dir.join("state.db"), 4096).map_err(|e| e.to_string())?;
    let starts = kv.get_u64("starts").unwrap_or(0) + 1;
    kv.set("starts", Value::U64(starts))
        .map_err(|e| e.to_string())?;
    kv.set(
        "last_start",
        Value::Str(format!("{:?}", std::time::SystemTime::now())),
    )
    .map_err(|e| e.to_string())?;
    kv.sync().map_err(|e| e.to_string())?;
    log.info(format_args!(
        "started {starts} time(s); state in {}",
        dir.display()
    ));
    if starts == 1 {
        log.warn(format_args!("first start: storage was empty"));
    }
    Ok(())
}

fn main() -> ExitCode {
    let args = ap_demos::parse_args(std::env::args().skip(1));
    let dir = PathBuf::from(ap_demos::arg(&args, "dir").unwrap_or("persist-logger-data"));
    match run(&dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("persist-logger: {e}");
            ExitCode::FAILURE
        }
    }
}
