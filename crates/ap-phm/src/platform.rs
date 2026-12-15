//! Health monitoring across processes.
//!
//! Applications report checkpoints to the platform health management daemon (`ap-phm`) with a
//! [`CheckpointReporter`]; the daemon supervises each *supervised entity* (one process) with the
//! supervisions of a PHM manifest and reports expiries, which it forwards to state management.
//!
//! Reports are text datagrams on a Unix socket: `START <entity>` when a process comes up (its
//! supervisions restart from scratch), `CP <entity> <checkpoint>` and `STOP <entity>` on a clean
//! exit (its supervisions are suspended). An entity is only supervised between `START` and
//! `STOP`, so a process that is not running is not reported as failing.
//!
//! The PHM manifest:
//!
//! ```json
//! {"Phm_manifest": {"Supervised_entities": [
//!   {"Name": "worker", "Function_group": "FG_2",
//!    "Alive": [{"Name": "worker_alive", "Checkpoint": 1, "Cycle_ms": 500, "Min": 3, "Max": 8,
//!               "Tolerance": 1}],
//!    "Deadline": [{"Name": "job", "Start": 2, "End": 3, "Min_ms": 0, "Max_ms": 100}],
//!    "Logical": [{"Name": "flow", "Initial": 2, "Transitions": [[2, 3], [3, 2]]}]}
//! ]}}
//! ```

use std::fmt;
use std::io;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ap_core::Clock;
use ap_core::json::Json;

use crate::{CheckpointId, Status, Supervision, SupervisionId, Supervisor};

/// One supervision of an entity.
#[derive(Debug, Clone)]
pub struct SupervisionConfig {
    /// Name, unique within the entity.
    pub name: String,
    /// What is checked.
    pub spec: Supervision,
    /// Consecutive failed evaluations tolerated before expiry.
    pub tolerance: u32,
}

/// A supervised entity: one process and the function group it belongs to.
#[derive(Debug, Clone)]
pub struct EntityConfig {
    /// Entity name, as used by the process in its reports.
    pub name: String,
    /// Function group that state management recovers when a supervision expires.
    pub function_group: String,
    /// Its supervisions.
    pub supervisions: Vec<SupervisionConfig>,
}

fn member<'a>(j: &'a Json, key: &str, what: &str) -> Result<&'a Json, String> {
    j.get(key)
        .ok_or_else(|| format!("{what}: `{key}` is missing"))
}

fn text(j: &Json, key: &str, what: &str) -> Result<String, String> {
    member(j, key, what)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{what}: `{key}` must be a string"))
}

fn number(j: &Json, key: &str, what: &str) -> Result<u64, String> {
    member(j, key, what)?
        .as_u64()
        .ok_or_else(|| format!("{what}: `{key}` must be a non-negative integer"))
}

fn small(j: &Json, key: &str, what: &str) -> Result<u32, String> {
    u32::try_from(number(j, key, what)?).map_err(|_| format!("{what}: `{key}` is too large"))
}

fn optional_small(j: &Json, key: &str, what: &str) -> Result<u32, String> {
    if j.get(key).is_some() {
        small(j, key, what)
    } else {
        Ok(0)
    }
}

fn millis(j: &Json, key: &str, what: &str) -> Result<Duration, String> {
    number(j, key, what).map(Duration::from_millis)
}

fn list<'a>(j: &'a Json, key: &str, what: &str) -> Result<&'a [Json], String> {
    match j.get(key) {
        None => Ok(&[]),
        Some(v) => v
            .as_array()
            .ok_or_else(|| format!("{what}: `{key}` must be an array")),
    }
}

fn supervision(kind: &str, s: &Json, entity: &str) -> Result<SupervisionConfig, String> {
    let name = text(s, "Name", &format!("{kind} supervision of {entity}"))?;
    let what = format!("supervision {entity}/{name}");
    let cp = |key: &str| small(s, key, &what).map(CheckpointId);
    let spec = match kind {
        "Alive" => {
            let (min, max) = (small(s, "Min", &what)?, small(s, "Max", &what)?);
            let cycle = millis(s, "Cycle_ms", &what)?;
            if min > max || cycle.is_zero() {
                return Err(format!("{what}: needs Min <= Max and a non-zero Cycle_ms"));
            }
            Supervision::Alive {
                checkpoint: cp("Checkpoint")?,
                cycle,
                min,
                max,
            }
        }
        "Deadline" => {
            let (min, max) = (millis(s, "Min_ms", &what)?, millis(s, "Max_ms", &what)?);
            if min > max {
                return Err(format!("{what}: Min_ms is above Max_ms"));
            }
            Supervision::Deadline {
                start: cp("Start")?,
                end: cp("End")?,
                min,
                max,
            }
        }
        _ => {
            let mut transitions = Vec::new();
            for t in list(s, "Transitions", &what)? {
                let pair = t.as_array().and_then(|p| match p {
                    [a, b] => Some((a.as_u64()?, b.as_u64()?)),
                    _ => None,
                });
                let (a, b) = pair.ok_or_else(|| format!("{what}: transitions are [from, to]"))?;
                let id = |v: u64| u32::try_from(v).map(CheckpointId).map_err(|_| what.clone());
                transitions.push((id(a)?, id(b)?));
            }
            Supervision::Logical {
                initial: cp("Initial")?,
                transitions,
            }
        }
    };
    Ok(SupervisionConfig {
        name,
        spec,
        tolerance: optional_small(s, "Tolerance", &what)?,
    })
}

/// Parses a PHM manifest.
pub fn parse_manifest(text_in: &str) -> Result<Vec<EntityConfig>, String> {
    let root = Json::parse(text_in).map_err(|e| e.to_string())?;
    let m = member(&root, "Phm_manifest", "PHM manifest")?;
    let mut entities: Vec<EntityConfig> = Vec::new();
    for e in list(m, "Supervised_entities", "PHM manifest")? {
        let name = text(e, "Name", "supervised entity")?;
        if entities.iter().any(|x| x.name == name) {
            return Err(format!("entity `{name}` is declared twice"));
        }
        let function_group = text(e, "Function_group", &format!("entity {name}"))?;
        let mut supervisions: Vec<SupervisionConfig> = Vec::new();
        for kind in ["Alive", "Deadline", "Logical"] {
            for s in list(e, kind, &format!("entity {name}"))? {
                let s = supervision(kind, s, &name)?;
                if supervisions.iter().any(|x| x.name == s.name) {
                    return Err(format!("supervision {name}/{} is declared twice", s.name));
                }
                supervisions.push(s);
            }
        }
        entities.push(EntityConfig {
            name,
            function_group,
            supervisions,
        });
    }
    Ok(entities)
}

/// A report from an application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// The process started: its supervisions restart.
    Start(String),
    /// The process is shutting down cleanly: its supervisions are suspended.
    Stop(String),
    /// A checkpoint was reached.
    Checkpoint(String, CheckpointId),
}

impl Message {
    /// Parses one datagram.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["START", e] => Some(Self::Start((*e).to_owned())),
            ["STOP", e] => Some(Self::Stop((*e).to_owned())),
            ["CP", e, id] => Some(Self::Checkpoint(
                (*e).to_owned(),
                CheckpointId(id.parse().ok()?),
            )),
            _ => None,
        }
    }
}

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start(e) => write!(f, "START {e}"),
            Self::Stop(e) => write!(f, "STOP {e}"),
            Self::Checkpoint(e, id) => write!(f, "CP {e} {}", id.0),
        }
    }
}

/// An expired supervision, to be recovered by state management.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expiry {
    /// The supervised entity.
    pub entity: String,
    /// The supervision that expired.
    pub supervision: String,
    /// The entity's function group.
    pub function_group: String,
}

/// Health of one entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityStatus {
    /// Entity name.
    pub entity: String,
    /// Whether the entity is supervised (between `START` and `STOP`).
    pub active: bool,
    /// Every supervision and its status.
    pub supervisions: Vec<(String, Status)>,
}

struct Monitored {
    config: EntityConfig,
    supervisor: Supervisor,
    ids: Vec<SupervisionId>,
    active: bool,
}

/// The daemon's logic, free of I/O: feed it [`Message`]s, call [`tick`](Self::tick) regularly.
pub struct HealthMonitor {
    entities: Vec<Monitored>,
    expired: Arc<Mutex<Vec<(usize, String)>>>,
}

impl fmt::Debug for HealthMonitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HealthMonitor")
            .field("entities", &self.entities.len())
            .finish_non_exhaustive()
    }
}

impl HealthMonitor {
    /// A monitor for `entities`, all inactive until they report `START`.
    pub fn new(entities: Vec<EntityConfig>, clock: &Arc<dyn Clock>) -> Self {
        let expired = Arc::new(Mutex::new(Vec::new()));
        let entities = entities
            .into_iter()
            .enumerate()
            .map(|(index, config)| {
                let mut supervisor = Supervisor::new(Arc::clone(clock));
                let ids = config
                    .supervisions
                    .iter()
                    .map(|s| supervisor.add(&s.name, s.spec.clone(), s.tolerance))
                    .collect();
                let sink = Arc::clone(&expired);
                supervisor.set_recovery(move |e| {
                    sink.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push((index, e.name.clone()));
                });
                Monitored {
                    config,
                    supervisor,
                    ids,
                    active: false,
                }
            })
            .collect();
        Self { entities, expired }
    }

    fn entity(&mut self, name: &str) -> Result<&mut Monitored, String> {
        self.entities
            .iter_mut()
            .find(|m| m.config.name == name)
            .ok_or_else(|| format!("unknown supervised entity `{name}`"))
    }

    /// Applies one report. Reports from unknown entities are refused; checkpoints of inactive
    /// entities are ignored.
    pub fn handle(&mut self, message: &Message) -> Result<(), String> {
        match message {
            Message::Start(e) => {
                let m = self.entity(e)?;
                for &id in &m.ids {
                    m.supervisor.reset(id);
                }
                m.active = true;
            }
            Message::Stop(e) => self.entity(e)?.active = false,
            Message::Checkpoint(e, id) => {
                let m = self.entity(e)?;
                if m.active {
                    m.supervisor.report(*id);
                }
            }
        }
        Ok(())
    }

    /// Evaluates the active entities and returns the supervisions that expired since the last
    /// call. Each expiry is reported once, until the entity starts again.
    pub fn tick(&mut self) -> Vec<Expiry> {
        for m in &mut self.entities {
            if m.active {
                m.supervisor.tick();
            }
        }
        let expired =
            std::mem::take(&mut *self.expired.lock().unwrap_or_else(PoisonError::into_inner));
        expired
            .into_iter()
            .filter_map(|(index, supervision)| {
                let m = self.entities.get(index)?;
                Some(Expiry {
                    entity: m.config.name.clone(),
                    supervision,
                    function_group: m.config.function_group.clone(),
                })
            })
            .collect()
    }

    /// Status of every entity.
    #[must_use]
    pub fn status(&self) -> Vec<EntityStatus> {
        self.entities
            .iter()
            .map(|m| EntityStatus {
                entity: m.config.name.clone(),
                active: m.active,
                supervisions: m
                    .config
                    .supervisions
                    .iter()
                    .zip(&m.ids)
                    .map(|(s, &id)| {
                        (
                            s.name.clone(),
                            m.supervisor.status(id).unwrap_or(Status::Ok),
                        )
                    })
                    .collect(),
            })
            .collect()
    }
}

/// Reports checkpoints of one entity to the daemon. Sends `START` on connect and `STOP` on drop.
#[derive(Debug)]
pub struct CheckpointReporter {
    socket: UnixDatagram,
    daemon: PathBuf,
    entity: String,
}

impl CheckpointReporter {
    /// Announces `entity` to the daemon listening at `daemon`.
    pub fn connect(daemon: impl Into<PathBuf>, entity: &str) -> io::Result<Self> {
        if entity.is_empty() || entity.contains(char::is_whitespace) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid entity name",
            ));
        }
        let r = Self {
            socket: UnixDatagram::unbound()?,
            daemon: daemon.into(),
            entity: entity.to_owned(),
        };
        r.send(&Message::Start(r.entity.clone()))?;
        Ok(r)
    }

    fn send(&self, m: &Message) -> io::Result<()> {
        self.socket
            .send_to(m.to_string().as_bytes(), &self.daemon)
            .map(drop)
    }

    /// Reports that `checkpoint` was reached.
    pub fn report(&self, checkpoint: CheckpointId) -> io::Result<()> {
        self.send(&Message::Checkpoint(self.entity.clone(), checkpoint))
    }
}

impl Drop for CheckpointReporter {
    fn drop(&mut self) {
        // The daemon may already be gone at shutdown; nothing else to do then.
        let _ = self.send(&Message::Stop(self.entity.clone()));
    }
}

/// The daemon's socket.
#[derive(Debug)]
pub struct HealthSocket {
    socket: UnixDatagram,
    path: PathBuf,
}

impl HealthSocket {
    /// Binds `path`, replacing a stale socket file.
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let _ = std::fs::remove_file(&path);
        Ok(Self {
            socket: UnixDatagram::bind(&path)?,
            path,
        })
    }

    /// Waits up to `timeout` for a report. Malformed datagrams are returned as `Err` text.
    pub fn recv(&self, timeout: Duration) -> io::Result<Option<Result<Message, String>>> {
        self.socket
            .set_read_timeout(Some(timeout.max(Duration::from_millis(1))))?;
        let mut buf = [0u8; 256];
        match self.socket.recv(&mut buf) {
            Ok(n) => {
                let text = String::from_utf8_lossy(buf.get(..n).unwrap_or_default()).into_owned();
                Ok(Some(Message::parse(&text).ok_or(text)))
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

impl Drop for HealthSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use ap_core::ManualClock;

    use super::*;

    const MANIFEST: &str = r#"{"Phm_manifest": {"Supervised_entities": [
      {"Name": "worker", "Function_group": "FG_2",
       "Alive": [{"Name": "alive", "Checkpoint": 1, "Cycle_ms": 100, "Min": 1, "Max": 5, "Tolerance": 1}],
       "Deadline": [{"Name": "job", "Start": 2, "End": 3, "Min_ms": 0, "Max_ms": 50}],
       "Logical": [{"Name": "flow", "Initial": 2, "Transitions": [[2, 3], [3, 2]]}]},
      {"Name": "logger", "Function_group": "FG_1",
       "Alive": [{"Name": "alive", "Checkpoint": 1, "Cycle_ms": 200, "Min": 1, "Max": 9}]}
    ]}}"#;

    const MS: Duration = Duration::from_millis(1);

    fn monitor() -> (HealthMonitor, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        let dyn_clock: Arc<dyn Clock> = clock.clone();
        (
            HealthMonitor::new(parse_manifest(MANIFEST).unwrap(), &dyn_clock),
            clock,
        )
    }

    fn cp(e: &str, id: u32) -> Message {
        Message::Checkpoint(e.into(), CheckpointId(id))
    }

    #[test]
    fn manifest_parsing_and_errors() {
        let e = parse_manifest(MANIFEST).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].supervisions.len(), 3);
        assert_eq!(e[0].supervisions[0].tolerance, 1);
        assert_eq!(e[1].supervisions[0].tolerance, 0, "tolerance defaults to 0");
        for (bad, why) in [
            (
                MANIFEST.replace("\"logger\"", "\"worker\""),
                "declared twice",
            ),
            (
                MANIFEST.replace("\"Min\": 1, \"Max\": 5", "\"Min\": 6, \"Max\": 5"),
                "Min <= Max",
            ),
            (
                MANIFEST.replace("\"Max_ms\": 50", "\"Max_ms\": \"x\""),
                "Max_ms",
            ),
            (
                MANIFEST.replace("[[2, 3], [3, 2]]", "[[2, 3, 4]]"),
                "[from, to]",
            ),
            (
                MANIFEST.replace("\"Name\": \"job\"", "\"Name\": \"alive\""),
                "declared twice",
            ),
            ("{}".to_owned(), "Phm_manifest"),
        ] {
            let err = parse_manifest(&bad).unwrap_err();
            assert!(err.contains(why), "{err}");
        }
    }

    #[test]
    fn messages_round_trip() {
        for m in [
            Message::Start("a".into()),
            Message::Stop("a".into()),
            cp("a", 7),
        ] {
            assert_eq!(Message::parse(&m.to_string()), Some(m));
        }
        assert_eq!(Message::parse("CP a x"), None);
        assert_eq!(Message::parse("HELLO"), None);
    }

    #[test]
    fn entities_are_supervised_between_start_and_stop() {
        let (mut m, clock) = monitor();
        clock.advance(500 * MS);
        assert!(m.tick().is_empty(), "inactive entities are not evaluated");

        m.handle(&Message::Start("worker".into())).unwrap();
        for _ in 0..3 {
            m.handle(&cp("worker", 1)).unwrap();
            clock.advance(100 * MS);
            let actions = m.tick();
            assert!(actions.is_empty(), "{actions:?}");
        }
        clock.advance(100 * MS);
        assert!(m.tick().is_empty(), "one failed cycle is tolerated");
        clock.advance(100 * MS);
        assert_eq!(
            m.tick(),
            vec![Expiry {
                entity: "worker".into(),
                supervision: "alive".into(),
                function_group: "FG_2".into()
            }]
        );
        clock.advance(300 * MS);
        assert!(m.tick().is_empty(), "the expiry is reported once");
        let s = &m.status()[0];
        assert!(s.active);
        assert_eq!(s.supervisions[0], ("alive".into(), Status::Expired));

        m.handle(&Message::Start("worker".into())).unwrap();
        assert_eq!(
            m.status()[0].supervisions[0].1,
            Status::Ok,
            "a restart resets the supervisions"
        );
        m.handle(&Message::Stop("worker".into())).unwrap();
        clock.advance(time_large());
        assert!(m.tick().is_empty(), "stopped entities are not evaluated");
        assert!(m.handle(&cp("nobody", 1)).is_err());
    }

    fn time_large() -> Duration {
        Duration::from_secs(10)
    }

    #[test]
    fn deadline_and_logical_supervision_per_entity() {
        let (mut m, clock) = monitor();
        m.handle(&Message::Start("worker".into())).unwrap();
        m.handle(&Message::Start("logger".into())).unwrap();
        m.handle(&cp("worker", 2)).unwrap();
        clock.advance(80 * MS);
        m.handle(&cp("worker", 3)).unwrap(); // too late: deadline 50 ms
        // Checkpoint 1 of the logger does not feed the worker's alive supervision.
        m.handle(&cp("logger", 1)).unwrap();
        let expired: Vec<String> = m.tick().into_iter().map(|e| e.supervision).collect();
        assert_eq!(expired, ["job"]);
        m.handle(&cp("worker", 2)).unwrap();
        m.handle(&cp("worker", 2)).unwrap(); // 2 -> 2 is not an allowed transition
        let expired: Vec<String> = m.tick().into_iter().map(|e| e.supervision).collect();
        assert_eq!(expired, ["flow"]);
    }

    #[test]
    fn reports_over_the_socket() {
        let path = std::env::temp_dir().join(format!("ap-phm-{}.sock", std::process::id()));
        let server = HealthSocket::bind(&path).unwrap();
        {
            let r = CheckpointReporter::connect(&path, "worker").unwrap();
            r.report(CheckpointId(4)).unwrap();
            assert!(CheckpointReporter::connect(&path, "two words").is_err());
        }
        let t = Duration::from_secs(1);
        assert_eq!(
            server.recv(t).unwrap(),
            Some(Ok(Message::Start("worker".into())))
        );
        assert_eq!(server.recv(t).unwrap(), Some(Ok(cp("worker", 4))));
        assert_eq!(
            server.recv(t).unwrap(),
            Some(Ok(Message::Stop("worker".into())))
        );
        assert_eq!(server.recv(Duration::from_millis(10)).unwrap(), None);
        UnixDatagram::unbound()
            .unwrap()
            .send_to(b"junk", &path)
            .unwrap();
        assert_eq!(server.recv(t).unwrap(), Some(Err("junk".into())));
        drop(server);
        assert!(!path.exists());
    }
}
