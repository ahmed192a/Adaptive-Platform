//! The execution manager's control socket: the `StateClient` side of AUTOSAR execution management.
//!
//! A line protocol over a Unix domain socket:
//!
//! | request | reply |
//! |---|---|
//! | `SET <fg> <mode>` | `OK` or `ERR <reason>` |
//! | `GET <fg>` | `STATE <mode>` or `ERR <reason>` |
//! | `RUNNING` | `RUNNING <p1> <p2> ...` |
//! | `REPORT <process> running` | `OK` or `ERR <reason>` (the execution client of a process) |
//! | `SUBSCRIBE` | `OK`, then a stream of notifications |
//!
//! Notifications are `ERROR <process> <fg> <code>` (code `-` when killed by a signal),
//! `RESTARTED <process> <attempt>` and `STATE <fg> <mode>`. A connection that sent `SUBSCRIBE`
//! only receives notifications.
//!
//! Processes started by execution management find the socket and their name in the environment
//! variables [`ENV_CONTROL`] and [`ENV_PROCESS`]; [`report_running`] uses them.

use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

/// Environment variable with the control socket path, set for every started process.
pub const ENV_CONTROL: &str = "AP_EM_CONTROL";
/// Environment variable with the process name from the execution manifest.
pub const ENV_PROCESS: &str = "AP_PROCESS_NAME";

/// Reports `Running` for this process (`ExecutionClient::ReportExecutionState(kRunning)`), using
/// the environment set by execution management. `None` when the process was not started by an
/// execution manager with a control socket.
#[must_use]
pub fn report_running() -> Option<Result<(), String>> {
    let path = std::env::var_os(ENV_CONTROL)?;
    let process = std::env::var(ENV_PROCESS).ok()?;
    Some(
        StateClient::connect(path)
            .map_err(|e| e.to_string())
            .and_then(|mut c| c.report_running(&process)),
    )
}

/// A request to the execution manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Switch a function group to a mode.
    SetState {
        /// Function group.
        function_group: String,
        /// Target mode.
        mode: String,
    },
    /// Read the mode of a function group.
    GetState {
        /// Function group.
        function_group: String,
    },
    /// List running processes.
    Running,
    /// A process reports that it is running.
    ReportRunning {
        /// Process name.
        process: String,
    },
    /// Turn this connection into a notification stream.
    Subscribe,
}

fn is_token(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(char::is_whitespace)
}

impl Request {
    /// Parses one request line.
    pub fn parse(line: &str) -> Result<Self, String> {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["SET", fg, mode] => Ok(Self::SetState {
                function_group: (*fg).into(),
                mode: (*mode).into(),
            }),
            ["GET", fg] => Ok(Self::GetState {
                function_group: (*fg).into(),
            }),
            ["RUNNING"] => Ok(Self::Running),
            ["REPORT", process, "running"] => Ok(Self::ReportRunning {
                process: (*process).into(),
            }),
            ["SUBSCRIBE"] => Ok(Self::Subscribe),
            _ => Err(format!("malformed request `{}`", line.trim())),
        }
    }

    fn to_line(&self) -> Result<String, String> {
        Ok(match self {
            Self::SetState {
                function_group,
                mode,
            } if is_token(function_group) && is_token(mode) => {
                format!("SET {function_group} {mode}\n")
            }
            Self::GetState { function_group } if is_token(function_group) => {
                format!("GET {function_group}\n")
            }
            Self::Running => "RUNNING\n".into(),
            Self::ReportRunning { process } if is_token(process) => {
                format!("REPORT {process} running\n")
            }
            Self::Subscribe => "SUBSCRIBE\n".into(),
            _ => return Err("names must be non-empty and contain no whitespace".into()),
        })
    }
}

/// A reply to a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// Done.
    Ok,
    /// The requested mode.
    State(String),
    /// Running processes.
    Running(Vec<String>),
    /// The request failed.
    Err(String),
}

impl fmt::Display for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ok => f.write_str("OK"),
            Self::State(m) => write!(f, "STATE {m}"),
            Self::Running(p) => write!(f, "RUNNING {}", p.join(" ")),
            Self::Err(e) => write!(f, "ERR {}", e.replace('\n', " ")),
        }
    }
}

impl Reply {
    fn parse(line: &str) -> Self {
        let line = line.trim_end();
        match line.split_once(' ').unwrap_or((line, "")) {
            ("OK", _) => Self::Ok,
            ("STATE", m) => Self::State(m.to_owned()),
            ("RUNNING", p) => Self::Running(p.split_whitespace().map(str::to_owned).collect()),
            ("ERR", e) => Self::Err(e.to_owned()),
            _ => Self::Err(format!("unexpected reply `{line}`")),
        }
    }
}

/// Something the execution manager announces to subscribers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notification {
    /// A process terminated abnormally.
    ExecutionError {
        /// Process name.
        process: String,
        /// Function group it ran in.
        function_group: String,
        /// Exit code, `None` when killed by a signal.
        code: Option<i32>,
    },
    /// Execution management restarted a process under its restart policy.
    Restarted {
        /// Process name.
        process: String,
        /// Restarts within the policy's window, this one included.
        attempt: u32,
    },
    /// A function group changed mode.
    StateChanged {
        /// Function group.
        function_group: String,
        /// New mode.
        mode: String,
    },
}

impl fmt::Display for Notification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExecutionError {
                process,
                function_group,
                code: Some(c),
            } => {
                write!(f, "ERROR {process} {function_group} {c}")
            }
            Self::ExecutionError {
                process,
                function_group,
                code: None,
            } => {
                write!(f, "ERROR {process} {function_group} -")
            }
            Self::Restarted { process, attempt } => write!(f, "RESTARTED {process} {attempt}"),
            Self::StateChanged {
                function_group,
                mode,
            } => write!(f, "STATE {function_group} {mode}"),
        }
    }
}

impl Notification {
    /// Parses a notification line.
    pub fn parse(line: &str) -> Option<Self> {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["ERROR", p, fg, code] => Some(Self::ExecutionError {
                process: (*p).into(),
                function_group: (*fg).into(),
                code: if *code == "-" {
                    None
                } else {
                    Some(code.parse().ok()?)
                },
            }),
            ["RESTARTED", p, attempt] => Some(Self::Restarted {
                process: (*p).into(),
                attempt: attempt.parse().ok()?,
            }),
            ["STATE", fg, mode] => Some(Self::StateChanged {
                function_group: (*fg).into(),
                mode: (*mode).into(),
            }),
            _ => None,
        }
    }
}

/// A request delivered to the execution manager's main loop, with where to send the reply.
#[derive(Debug)]
pub struct Command {
    /// The request.
    pub request: Request,
    /// Reply channel; `None` for requests without a reply (standard input).
    pub reply: Option<Sender<Reply>>,
}

type Subscribers = Arc<Mutex<Vec<UnixStream>>>;

/// Requests whose reply has not been written back to the client yet.
type InFlight = Arc<(Mutex<usize>, Condvar)>;

/// Counts one request as in flight until it is dropped, after its reply is written.
struct InFlightGuard<'a>(&'a InFlight);

impl<'a> InFlightGuard<'a> {
    fn new(in_flight: &'a InFlight) -> Self {
        *in_flight.0.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        Self(in_flight)
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let (count, done) = &**self.0;
        *count.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        done.notify_all();
    }
}

/// How long dropping the server waits for replies that are still being written.
const REPLY_GRACE: Duration = Duration::from_secs(2);

/// The server side: accepts clients and forwards their requests as [`Command`]s.
#[derive(Debug)]
pub struct ControlServer {
    path: PathBuf,
    subscribers: Subscribers,
    in_flight: InFlight,
}

impl ControlServer {
    /// Listens on `path` and returns the server and the stream of commands.
    pub fn bind(path: impl AsRef<Path>) -> io::Result<(Self, Receiver<Command>)> {
        let path = path.as_ref().to_owned();
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        let (tx, rx) = mpsc::channel();
        let subscribers: Subscribers = Arc::default();
        let in_flight: InFlight = Arc::default();
        let (subs, flight) = (Arc::clone(&subscribers), Arc::clone(&in_flight));
        thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (tx, subs, flight) = (tx.clone(), Arc::clone(&subs), Arc::clone(&flight));
                thread::spawn(move || serve(stream, &tx, &subs, &flight));
            }
        });
        Ok((
            Self {
                path,
                subscribers,
                in_flight,
            },
            rx,
        ))
    }

    /// Sends `n` to every subscriber, dropping those that disconnected.
    pub fn broadcast(&self, n: &Notification) {
        let line = format!("{n}\n");
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain_mut(|s| s.write_all(line.as_bytes()).is_ok());
    }
}

impl Drop for ControlServer {
    /// Gives replies that are still being written (such as the one to the request that shut the
    /// machine down) a moment to reach their clients, then removes the socket file.
    ///
    /// Drop the [`Command`] receiver first: a request that arrives later then gets an error reply
    /// at once instead of keeping this wait busy until the grace period ends.
    fn drop(&mut self) {
        let (count, done) = &*self.in_flight;
        let pending = count.lock().unwrap_or_else(PoisonError::into_inner);
        drop(
            done.wait_timeout_while(pending, REPLY_GRACE, |n| *n > 0)
                .unwrap_or_else(PoisonError::into_inner),
        );
        let _ = std::fs::remove_file(&self.path);
    }
}

fn serve(stream: UnixStream, tx: &Sender<Command>, subs: &Subscribers, in_flight: &InFlight) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    for line in BufReader::new(stream).lines().map_while(Result::ok) {
        // Counted from before the request reaches the execution manager until its reply is written.
        let _in_flight = InFlightGuard::new(in_flight);
        let reply = match Request::parse(&line) {
            Ok(Request::Subscribe) => {
                if writer.write_all(b"OK\n").is_ok() {
                    subs.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(writer);
                }
                return;
            }
            Ok(request) => {
                let (rtx, rrx) = mpsc::channel();
                if tx
                    .send(Command {
                        request,
                        reply: Some(rtx),
                    })
                    .is_err()
                {
                    return;
                }
                rrx.recv_timeout(Duration::from_secs(30))
                    .unwrap_or_else(|_| Reply::Err("execution manager did not answer".into()))
            }
            Err(e) => Reply::Err(e),
        };
        if writer.write_all(format!("{reply}\n").as_bytes()).is_err() {
            return;
        }
    }
}

/// The client side used by State Management and tools.
#[derive(Debug)]
pub struct StateClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl StateClient {
    /// Connects to the control socket.
    pub fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        let s = UnixStream::connect(path)?;
        s.set_read_timeout(Some(Duration::from_secs(30)))?;
        Ok(Self {
            writer: s.try_clone()?,
            reader: BufReader::new(s),
        })
    }

    fn roundtrip(&mut self, request: &Request) -> Result<Reply, String> {
        let line = request.to_line()?;
        self.writer
            .write_all(line.as_bytes())
            .map_err(|e| e.to_string())?;
        let mut reply = String::new();
        match self.reader.read_line(&mut reply) {
            Ok(0) => Err("control connection closed".into()),
            Ok(_) => Ok(Reply::parse(&reply)),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Requests a function-group mode.
    pub fn set_state(&mut self, function_group: &str, mode: &str) -> Result<(), String> {
        let request = Request::SetState {
            function_group: function_group.into(),
            mode: mode.into(),
        };
        match self.roundtrip(&request)? {
            Reply::Ok => Ok(()),
            Reply::Err(e) => Err(e),
            other => Err(format!("unexpected reply {other}")),
        }
    }

    /// Reads a function-group mode.
    pub fn get_state(&mut self, function_group: &str) -> Result<String, String> {
        match self.roundtrip(&Request::GetState {
            function_group: function_group.into(),
        })? {
            Reply::State(m) => Ok(m),
            Reply::Err(e) => Err(e),
            other => Err(format!("unexpected reply {other}")),
        }
    }

    /// Lists the running processes.
    pub fn running(&mut self) -> Result<Vec<String>, String> {
        match self.roundtrip(&Request::Running)? {
            Reply::Running(p) => Ok(p),
            Reply::Err(e) => Err(e),
            other => Err(format!("unexpected reply {other}")),
        }
    }

    /// Reports that `process` is running (normally through [`report_running`]).
    pub fn report_running(&mut self, process: &str) -> Result<(), String> {
        match self.roundtrip(&Request::ReportRunning {
            process: process.into(),
        })? {
            Reply::Ok => Ok(()),
            Reply::Err(e) => Err(e),
            other => Err(format!("unexpected reply {other}")),
        }
    }

    /// Turns this connection into a notification stream.
    pub fn subscribe(mut self) -> Result<NotificationStream, String> {
        match self.roundtrip(&Request::Subscribe)? {
            Reply::Ok => {
                let _ = self.reader.get_ref().set_read_timeout(None);
                Ok(NotificationStream {
                    reader: self.reader,
                })
            }
            other => Err(format!("unexpected reply {other}")),
        }
    }
}

/// Notifications from the execution manager.
#[derive(Debug)]
pub struct NotificationStream {
    reader: BufReader<UnixStream>,
}

impl NotificationStream {
    /// Blocks for the next notification; `None` when the execution manager is gone.
    pub fn next_notification(&mut self) -> Option<Notification> {
        loop {
            let mut line = String::new();
            if self.reader.read_line(&mut line).ok()? == 0 {
                return None;
            }
            if let Some(n) = Notification::parse(&line) {
                return Some(n);
            }
        }
    }

    /// Sets a timeout for [`next_notification`](Self::next_notification).
    pub fn set_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.reader.get_ref().set_read_timeout(timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_roundtrip() {
        for line in [
            "SET FG_1 on",
            "GET MachineFG",
            "RUNNING",
            "REPORT radar running",
            "SUBSCRIBE",
        ] {
            let r = Request::parse(line).unwrap();
            assert_eq!(r.to_line().unwrap(), format!("{line}\n"));
        }
        assert!(Request::parse("SET only_one").is_err());
        assert!(
            Request::SetState {
                function_group: "a b".into(),
                mode: "x".into()
            }
            .to_line()
            .is_err()
        );
        for n in [
            Notification::ExecutionError {
                process: "SD".into(),
                function_group: "MachineFG".into(),
                code: Some(139),
            },
            Notification::ExecutionError {
                process: "SD".into(),
                function_group: "FG".into(),
                code: None,
            },
            Notification::StateChanged {
                function_group: "FG_1".into(),
                mode: "on".into(),
            },
            Notification::Restarted {
                process: "radar".into(),
                attempt: 2,
            },
        ] {
            assert_eq!(Notification::parse(&n.to_string()), Some(n));
        }
        assert_eq!(
            Reply::parse("RUNNING a b"),
            Reply::Running(vec!["a".into(), "b".into()])
        );
        assert_eq!(Reply::parse("ERR no way"), Reply::Err("no way".into()));
    }

    #[test]
    fn dropping_the_server_waits_for_replies_being_written() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let path = std::env::temp_dir().join(format!("ap-exec-drain-{}.sock", std::process::id()));
        let (server, _commands) = ControlServer::bind(&path).unwrap();
        let in_flight = Arc::clone(&server.in_flight);
        let written = Arc::new(AtomicBool::new(false));
        let (held, release) = mpsc::channel();
        let writer = thread::spawn({
            let written = Arc::clone(&written);
            move || {
                let guard = InFlightGuard::new(&in_flight);
                held.send(()).unwrap();
                // Well inside REPLY_GRACE, so the drop below must wait for this reply.
                thread::sleep(Duration::from_millis(50));
                written.store(true, Ordering::SeqCst);
                drop(guard);
            }
        });
        release.recv().unwrap();
        drop(server);
        // The drop returned only after the reply was written, however slow this machine is.
        assert!(written.load(Ordering::SeqCst));
        writer.join().unwrap();
        assert!(!path.exists());

        // With nothing in flight, dropping does not wait for the grace period.
        let (server, _commands) = ControlServer::bind(&path).unwrap();
        let started = std::time::Instant::now();
        drop(server);
        assert!(started.elapsed() < REPLY_GRACE);
    }

    #[test]
    fn requests_after_the_receiver_is_dropped_do_not_delay_the_drop() {
        let path = std::env::temp_dir().join(format!("ap-exec-late-{}.sock", std::process::id()));
        let (server, commands) = ControlServer::bind(&path).unwrap();
        drop(commands);
        let mut client = StateClient::connect(&path).unwrap();
        assert!(client.set_state("MachineFG", "Running").is_err());
        let started = std::time::Instant::now();
        drop(server);
        assert!(started.elapsed() < REPLY_GRACE);
    }

    #[test]
    fn client_and_server_talk_over_a_socket() {
        let path = std::env::temp_dir().join(format!("ap-exec-ctl-{}.sock", std::process::id()));
        let (server, commands) = ControlServer::bind(&path).unwrap();
        // A fake main loop.
        thread::spawn(move || {
            let mut mode = "off".to_owned();
            for cmd in commands {
                let reply = match cmd.request {
                    Request::SetState { mode: m, .. } if m == "bogus" => {
                        Reply::Err("invalid mode".into())
                    }
                    Request::SetState { mode: m, .. } => {
                        mode = m;
                        Reply::Ok
                    }
                    Request::GetState { .. } => Reply::State(mode.clone()),
                    Request::Running => Reply::Running(vec!["SD".into()]),
                    Request::ReportRunning { process } if process == "SD" => Reply::Ok,
                    Request::ReportRunning { process } => {
                        Reply::Err(format!("process `{process}` is not running"))
                    }
                    Request::Subscribe => Reply::Ok,
                };
                if let Some(tx) = cmd.reply {
                    let _ = tx.send(reply);
                }
            }
        });
        let mut events = StateClient::connect(&path).unwrap().subscribe().unwrap();
        let mut client = StateClient::connect(&path).unwrap();
        client.set_state("MachineFG", "Running").unwrap();
        assert_eq!(client.get_state("MachineFG").unwrap(), "Running");
        assert_eq!(
            client.set_state("MachineFG", "bogus"),
            Err("invalid mode".into())
        );
        assert_eq!(client.running().unwrap(), ["SD"]);
        client.report_running("SD").unwrap();
        assert!(client.report_running("ghost").is_err());

        let n = Notification::ExecutionError {
            process: "SD".into(),
            function_group: "MachineFG".into(),
            code: Some(1),
        };
        // The subscription is registered asynchronously; retry until it is seen.
        events.set_timeout(Some(Duration::from_millis(50))).unwrap();
        let received = (0..100).find_map(|_| {
            server.broadcast(&n);
            events.next_notification()
        });
        assert_eq!(received, Some(n));
        drop(server);
        assert!(!path.exists());
    }
}
