//! Logging for the Adaptive Platform.
//!
//! A [`Logger`] belongs to an application id and a context id (as in DLT). It filters by
//! [`Level`] and hands each [`Record`] to a [`Sink`]. Sinks are plain trait objects so tests can
//! capture records ([`MemorySink`]) and the platform can write to the console or a file.
//!
//! [`dlt::DltSink`] sends records to DLT Viewer over TCP; [`TeeSink`] writes to several sinks.
//! Thresholds can change at run time through a shared [`LevelControl`], which the DLT sink
//! updates from the viewer's `SetLogLevel` and `SetDefaultLogLevel` control messages.
//!
//! ```
//! use std::sync::Arc;
//! use ap_log::{Level, Logger, MemorySink};
//!
//! let sink = Arc::new(MemorySink::default());
//! let log = Logger::new("EM", "main", Level::Info, sink.clone());
//! log.info(format_args!("started {} processes", 3));
//! log.debug(format_args!("filtered out"));
//! assert_eq!(sink.records().len(), 1);
//! ```

pub mod dlt;

use std::collections::BTreeMap;
use std::fmt::{self, Arguments, Write as _};
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use ap_core::{AutosarError, DomainId};

/// Severity of a log record, ordered from least to most severe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Very detailed diagnostic output.
    Verbose,
    /// Debugging output.
    Debug,
    /// Normal operation.
    Info,
    /// Something unexpected that does not affect operation.
    Warn,
    /// An operation failed.
    Error,
    /// The process cannot continue.
    Fatal,
}

impl Level {
    /// Short upper case name, as printed by the console sink.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verbose => "VERB",
            Self::Debug => "DEBG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERRO",
            Self::Fatal => "FATL",
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Run-time log thresholds shared by loggers: a default, and overrides per application and
/// context (`None` switches logging off).
///
/// An empty context in an override means every context of the application; an empty
/// application means every application. The most specific override wins.
#[derive(Debug)]
pub struct LevelControl {
    default: RwLock<Option<Level>>,
    overrides: RwLock<BTreeMap<(String, String), Option<Level>>>,
}

impl LevelControl {
    /// A control with `default` as threshold for everything.
    #[must_use]
    pub fn new(default: Level) -> Arc<Self> {
        Arc::new(Self {
            default: RwLock::new(Some(default)),
            overrides: RwLock::new(BTreeMap::new()),
        })
    }

    /// The default threshold (`None`: off).
    #[must_use]
    pub fn default_level(&self) -> Option<Level> {
        *self.default.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets the default threshold.
    pub fn set_default(&self, level: Option<Level>) {
        *self.default.write().unwrap_or_else(PoisonError::into_inner) = level;
    }

    /// Overrides the threshold of `app`/`context` (empty strings are wildcards).
    pub fn set(&self, app: &str, context: &str, level: Option<Level>) {
        self.overrides
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((app.to_owned(), context.to_owned()), level);
    }

    /// Removes the override of `app`/`context`, so the default applies again.
    pub fn clear(&self, app: &str, context: &str) {
        self.overrides
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(app.to_owned(), context.to_owned()));
    }

    /// The threshold for `app`/`context` (`None`: off).
    #[must_use]
    pub fn threshold(&self, app: &str, context: &str) -> Option<Level> {
        let overrides = self
            .overrides
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if !overrides.is_empty() {
            for (a, c) in [(app, context), (app, ""), ("", context), ("", "")] {
                if let Some(level) = overrides.get(&(a.to_owned(), c.to_owned())) {
                    return *level;
                }
            }
        }
        drop(overrides);
        self.default_level()
    }
}

/// One log message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Application id (up to 4 characters by DLT convention; not enforced).
    pub app: String,
    /// Context id within the application.
    pub context: String,
    /// Severity.
    pub level: Level,
    /// The formatted message.
    pub message: String,
}

impl fmt::Display for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}/{}: {}",
            self.level, self.app, self.context, self.message
        )
    }
}

/// Errors reported by logging set-up.
#[derive(Debug)]
pub enum LogError {
    /// The log file could not be opened.
    Io(io::Error),
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "log I/O error: {e}"),
        }
    }
}

impl std::error::Error for LogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
        }
    }
}

impl From<io::Error> for LogError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl AutosarError for LogError {
    const DOMAIN: DomainId = DomainId(0x8000_0000_0000_0101);
    fn value(&self) -> i32 {
        match self {
            Self::Io(_) => 1,
        }
    }
}

/// Destination of log records.
pub trait Sink: Send + Sync {
    /// Delivers one record. Sinks must not panic; I/O failures are dropped because a logger has
    /// nowhere left to report them.
    fn write(&self, record: &Record);
}

/// Writes records to standard error.
#[derive(Debug, Default, Clone, Copy)]
pub struct ConsoleSink;

impl Sink for ConsoleSink {
    fn write(&self, record: &Record) {
        eprintln!("{record}");
    }
}

/// Appends records to a file, one per line.
#[derive(Debug)]
pub struct FileSink {
    file: Mutex<File>,
}

impl FileSink {
    /// Opens (creating if needed) `path` for appending.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LogError> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            file: Mutex::new(file),
        })
    }
}

impl Sink for FileSink {
    fn write(&self, record: &Record) {
        let mut line = String::new();
        // Writing to a String cannot fail.
        let _ = writeln!(line, "{record}");
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = file.write_all(line.as_bytes());
    }
}

/// Keeps records in memory; used by tests and by the dashboard's live log.
#[derive(Debug, Default)]
pub struct MemorySink {
    records: Mutex<Vec<Record>>,
}

impl MemorySink {
    /// A snapshot of all records received so far.
    pub fn records(&self) -> Vec<Record> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Sink for MemorySink {
    fn write(&self, record: &Record) {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record.clone());
    }
}

/// Forwards every record to several sinks.
#[derive(Default)]
pub struct TeeSink(pub Vec<Arc<dyn Sink>>);

impl fmt::Debug for TeeSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TeeSink({} sinks)", self.0.len())
    }
}

impl Sink for TeeSink {
    fn write(&self, record: &Record) {
        for s in &self.0 {
            s.write(record);
        }
    }
}

/// A logger for one application and context.
#[derive(Clone)]
pub struct Logger {
    app: Arc<str>,
    context: Arc<str>,
    threshold: Level,
    sink: Arc<dyn Sink>,
    control: Option<Arc<LevelControl>>,
}

impl fmt::Debug for Logger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logger")
            .field("app", &self.app)
            .field("context", &self.context)
            .field("threshold", &self.threshold)
            .finish_non_exhaustive()
    }
}

impl Logger {
    /// Creates a logger that forwards records at or above `threshold` to `sink`.
    pub fn new(app: &str, context: &str, threshold: Level, sink: Arc<dyn Sink>) -> Self {
        Self {
            app: app.into(),
            context: context.into(),
            threshold,
            sink,
            control: None,
        }
    }

    /// Takes the threshold from `control` from now on (for this logger and the loggers made
    /// from it with [`with_context`](Self::with_context)).
    #[must_use]
    pub fn with_control(mut self, control: Arc<LevelControl>) -> Self {
        self.control = Some(control);
        self
    }

    /// A logger for another context of the same application, sharing sink and threshold.
    #[must_use]
    pub fn with_context(&self, context: &str) -> Self {
        Self {
            context: context.into(),
            ..self.clone()
        }
    }

    /// Whether a record at `level` would be emitted.
    #[must_use]
    pub fn is_enabled(&self, level: Level) -> bool {
        match &self.control {
            Some(c) => c
                .threshold(&self.app, &self.context)
                .is_some_and(|t| level >= t),
            None => level >= self.threshold,
        }
    }

    /// Emits a record if `level` passes the threshold. The message is only formatted when it is
    /// emitted.
    pub fn log(&self, level: Level, args: Arguments<'_>) {
        if !self.is_enabled(level) {
            return;
        }
        self.sink.write(&Record {
            app: self.app.to_string(),
            context: self.context.to_string(),
            level,
            message: args.to_string(),
        });
    }

    /// Logs at [`Level::Verbose`].
    pub fn verbose(&self, args: Arguments<'_>) {
        self.log(Level::Verbose, args);
    }
    /// Logs at [`Level::Debug`].
    pub fn debug(&self, args: Arguments<'_>) {
        self.log(Level::Debug, args);
    }
    /// Logs at [`Level::Info`].
    pub fn info(&self, args: Arguments<'_>) {
        self.log(Level::Info, args);
    }
    /// Logs at [`Level::Warn`].
    pub fn warn(&self, args: Arguments<'_>) {
        self.log(Level::Warn, args);
    }
    /// Logs at [`Level::Error`].
    pub fn error(&self, args: Arguments<'_>) {
        self.log(Level::Error, args);
    }
    /// Logs at [`Level::Fatal`].
    pub fn fatal(&self, args: Arguments<'_>) {
        self.log(Level::Fatal, args);
    }
}

/// Formats bytes as lowercase hex with no separators, for log messages.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(threshold: Level) -> (Logger, Arc<MemorySink>) {
        let sink = Arc::new(MemorySink::default());
        (Logger::new("APP", "ctx", threshold, sink.clone()), sink)
    }

    #[test]
    fn level_control_changes_thresholds_at_run_time() {
        let sink = Arc::new(MemorySink::default());
        let control = LevelControl::new(Level::Info);
        let em =
            Logger::new("EM", "main", Level::Fatal, sink.clone()).with_control(control.clone());
        let em_ctl = em.with_context("ctl");
        let sm =
            Logger::new("SM", "main", Level::Fatal, sink.clone()).with_control(control.clone());
        assert!(em.is_enabled(Level::Info) && !em.is_enabled(Level::Debug));
        control.set("EM", "", Some(Level::Verbose));
        assert!(em.is_enabled(Level::Verbose) && em_ctl.is_enabled(Level::Verbose));
        assert!(
            !sm.is_enabled(Level::Debug),
            "other applications keep the default"
        );
        control.set("EM", "ctl", None);
        assert!(
            !em_ctl.is_enabled(Level::Fatal),
            "the most specific override wins: off"
        );
        assert!(em.is_enabled(Level::Debug));
        control.clear("EM", "ctl");
        control.clear("EM", "");
        control.set_default(Some(Level::Error));
        assert!(!em.is_enabled(Level::Warn) && sm.is_enabled(Level::Error));
        control.set("", "", None);
        assert!(!sm.is_enabled(Level::Fatal));
        assert_eq!(control.default_level(), Some(Level::Error));
    }

    #[test]
    fn threshold_filters() {
        let (log, sink) = setup(Level::Warn);
        log.info(format_args!("no"));
        log.warn(format_args!("yes"));
        log.fatal(format_args!("yes too"));
        let msgs: Vec<_> = sink.records().into_iter().map(|r| r.message).collect();
        assert_eq!(msgs, ["yes", "yes too"]);
    }

    #[test]
    fn disabled_levels_are_not_formatted() {
        struct Boom;
        impl fmt::Display for Boom {
            fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
                panic!("formatted a filtered record");
            }
        }
        let (log, _) = setup(Level::Error);
        log.debug(format_args!("{Boom}"));
    }

    #[test]
    fn contexts_share_the_sink() {
        let (log, sink) = setup(Level::Verbose);
        log.with_context("other").info(format_args!("hi"));
        let r = &sink.records()[0];
        assert_eq!((r.app.as_str(), r.context.as_str()), ("APP", "other"));
        assert_eq!(r.to_string(), "INFO APP/other: hi");
    }

    #[test]
    fn file_sink_appends_lines() {
        let dir = std::env::temp_dir().join(format!("ap-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.log");
        let sink = Arc::new(FileSink::open(&path).unwrap());
        let log = Logger::new("A", "c", Level::Info, sink);
        log.info(format_args!("one"));
        log.error(format_args!("two"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "INFO A/c: one\nERRO A/c: two\n");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tee_sink_fans_out() {
        let (a, b) = (
            Arc::new(MemorySink::default()),
            Arc::new(MemorySink::default()),
        );
        let tee: Arc<dyn Sink> = Arc::new(TeeSink(vec![a.clone(), b.clone()]));
        Logger::new("A", "c", Level::Info, tee).info(format_args!("x"));
        assert_eq!((a.records().len(), b.records().len()), (1, 1));
    }

    #[test]
    fn hex_formats() {
        assert_eq!(hex(&[0x00, 0xab, 0xff]), "00abff");
    }

    #[test]
    fn levels_are_ordered() {
        assert!(Level::Fatal > Level::Error && Level::Verbose < Level::Debug);
    }
}
