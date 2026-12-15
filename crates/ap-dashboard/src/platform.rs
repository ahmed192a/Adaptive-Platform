//! The demo platform hosted by the dashboard and its HTTP API.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ap_core::Clock;
use ap_core::json::Json;
use ap_crypto::keyslot::{
    Algorithm, KeyStorageProvider, SlotPrototype, SlotState, Usage, wrapping_key_from_passphrase,
};
use ap_diag::{DiagnosticServer, demo, status};
use ap_exec::control::StateClient;
use ap_http::{Request, Response};
use ap_log::{Level, Logger, MemorySink};
use ap_nm::{Config as NmConfig, NetworkManager, NmPdu, State as NmState};
use ap_per::{KeyValueStorage, Value};
use ap_phm::{CheckpointId, Status, Supervision, SupervisionId, Supervisor};
use ap_tsync::{Config as TsConfig, TimeBase};

use crate::canids::CanIdsDemo;
use crate::canreplay::CanReplayDemo;
use crate::rds::RdsDemo;
use crate::security::{CAN_ANOMALY, RDS_INTEGRITY, Security, UDS_INVALID_KEY};

const ALIVE: CheckpointId = CheckpointId(1);
const FUNCTION_GROUPS: [&str; 3] = ["MachineFG", "FG_1", "FG_2"];

/// Everything the dashboard shows.
pub(crate) struct Platform {
    clock: Arc<dyn Clock>,
    log: Logger,
    phm: Supervisor,
    alive: SupervisionId,
    heartbeat: bool,
    diag: DiagnosticServer,
    kv: KeyValueStorage,
    keys: KeyStorageProvider,
    nodes: Vec<NetworkManager>,
    time: TimeBase,
    last_sync: Duration,
    em_control: Option<PathBuf>,
    ucm: Option<PathBuf>,
    phm_service: Option<PathBuf>,
    security: Security,
    rds: Option<RdsDemo>,
    canids: Option<CanIdsDemo>,
    canreplay: Option<CanReplayDemo>,
}

fn nm_state(s: NmState) -> &'static str {
    match s {
        NmState::BusSleep => "BusSleep",
        NmState::PrepareBusSleep => "PrepareBusSleep",
        NmState::ReadySleep => "ReadySleep",
        NmState::NormalOperation => "NormalOperation",
        NmState::RepeatMessage => "RepeatMessage",
    }
}

fn phm_status(s: Status) -> &'static str {
    match s {
        Status::Ok => "ok",
        Status::Failed => "failed",
        Status::Expired => "expired",
    }
}

impl Platform {
    /// Creates the demo platform with persistent data under `data_dir`.
    pub(crate) fn new(
        clock: Arc<dyn Clock>,
        log: Logger,
        data_dir: &Path,
        em_control: Option<PathBuf>,
        ucm: Option<PathBuf>,
    ) -> Result<Self, String> {
        std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        let mut phm = Supervisor::new(Arc::clone(&clock));
        let alive = phm.add(
            "heartbeat",
            Supervision::Alive {
                checkpoint: ALIVE,
                cycle: Duration::from_millis(500),
                min: 2,
                max: 10,
            },
            2,
        );
        let l = log.with_context("phm");
        phm.set_recovery(move |e| l.error(format_args!("supervision `{}` expired", e.name)));

        let mut kv = KeyValueStorage::open(
            data_dir.join("dashboard.db"),
            KeyValueStorage::DEFAULT_QUOTA,
        )
        .map_err(|e| e.to_string())?;
        let boots = kv.get_u64("boot_count").unwrap_or(0) + 1;
        kv.set("boot_count", Value::U64(boots))
            .map_err(|e| e.to_string())?;
        kv.sync().map_err(|e| e.to_string())?;

        // Demonstration only: a real platform provisions the wrapping key from an HSM or TPM.
        let wrap = wrapping_key_from_passphrase("dashboard-demo", b"ap-dashboard")
            .map_err(|e| e.to_string())?;
        let mut keys =
            KeyStorageProvider::open(data_dir.join("keys"), wrap).map_err(|e| e.to_string())?;
        let signer = SlotPrototype {
            algorithm: Algorithm::Ed25519,
            usage: Usage::SIGN | Usage::VERIFY,
            exportable: false,
            persistent: true,
        };
        let session = SlotPrototype {
            algorithm: Algorithm::ChaCha20Poly1305,
            usage: Usage::ENCRYPT | Usage::DECRYPT,
            exportable: false,
            persistent: false,
        };
        keys.define_slot("package_signer", signer)
            .map_err(|e| e.to_string())?;
        keys.define_slot("session_key", session)
            .map_err(|e| e.to_string())?;

        let nodes = (1..=3)
            .map(|id| {
                NetworkManager::new(
                    NmConfig {
                        node_id: id,
                        ..NmConfig::default()
                    },
                    Arc::clone(&clock),
                )
            })
            .collect();
        let time = TimeBase::new(TsConfig::default(), Arc::clone(&clock));
        let diag = demo::persistent_server(Arc::clone(&clock), &data_dir.join("dtc.kv"))
            .map_err(|e| format!("fault memory: {e}"))?;
        let security = Security::new(Arc::clone(&clock), log.with_context("sec"))?;
        log.info(format_args!("dashboard platform started (boot #{boots})"));
        Ok(Self {
            diag,
            clock,
            log,
            phm,
            alive,
            heartbeat: true,
            kv,
            keys,
            nodes,
            time,
            last_sync: Duration::ZERO,
            em_control,
            phm_service: None,
            security,
            rds: None,
            canids: None,
            canreplay: None,
            ucm,
        })
    }

    /// Starts the raw data stream demo (two threads and a loopback TCP connection).
    pub(crate) fn start_rds(&mut self) -> Result<(), String> {
        self.rds = Some(RdsDemo::start(&self.log.with_context("rds"))?);
        Ok(())
    }

    /// Starts the CAN intrusion detection demo with the model file at `path`, or the bundled one.
    pub(crate) fn start_canids(&mut self, path: Option<&Path>) -> Result<(), String> {
        let model = match path {
            Some(p) => {
                let text =
                    std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
                ap_canids::Model::from_json(&text).map_err(|e| format!("{}: {e}", p.display()))?
            }
            None => ap_canids::demo_model().map_err(|e| e.to_string())?,
        };
        self.canids = Some(CanIdsDemo::start(model, &self.log.with_context("can"))?);
        Ok(())
    }

    /// Starts the replay of recorded vehicle traffic: the labelled captures of `dir` through the
    /// pre-trained model file at `model`.
    pub(crate) fn start_canreplay(&mut self, model: &Path, dir: &Path) -> Result<(), String> {
        let text =
            std::fs::read_to_string(model).map_err(|e| format!("{}: {e}", model.display()))?;
        let m =
            ap_canids::Model::from_json(&text).map_err(|e| format!("{}: {e}", model.display()))?;
        self.canreplay = Some(CanReplayDemo::start(m, dir, &self.log.with_context("can"))?);
        Ok(())
    }

    /// Advances the simulation; call every 100 ms.
    pub(crate) fn tick(&mut self) {
        let can = (self.canids.as_ref().map(CanIdsDemo::take_events))
            .into_iter()
            .chain(self.canreplay.as_ref().map(CanReplayDemo::take_events))
            .flatten();
        for context in can.collect::<Vec<_>>() {
            self.security.report(CAN_ANOMALY, &context);
        }
        if let Some(rds) = &self.rds {
            for frame in rds.take_bad_frames() {
                self.security.report(
                    RDS_INTEGRITY,
                    &format!("lidar frame {frame} failed its CRC"),
                );
            }
        }
        self.security.tick();
        if self.heartbeat {
            self.phm.report(ALIVE);
        }
        self.phm.tick();

        let mut sent: Vec<NmPdu> = Vec::new();
        for n in &mut self.nodes {
            sent.extend(n.poll());
        }
        for pdu in &sent {
            for n in &mut self.nodes {
                if n.state() != NmState::BusSleep || pdu.repeat_message_request {
                    n.on_pdu(pdu);
                }
            }
        }
        let now = self.clock.now();
        if now.saturating_sub(self.last_sync) >= Duration::from_secs(1) || self.last_sync.is_zero()
        {
            // Simulated grandmaster running 50 ppm fast, 1 h ahead of the local clock.
            let drift = now / 20_000;
            self.time
                .update(Duration::from_secs(1_767_225_600) + now + drift);
            self.last_sync = now;
        }
    }

    fn em(&self) -> Option<StateClient> {
        self.em_control
            .as_ref()
            .and_then(|p| StateClient::connect(p).ok())
    }

    /// Persistency entries for the status snapshot.
    fn per_json(&self) -> Vec<Json> {
        self.kv
            .keys()
            .map(|k| {
                let v = match self.kv.get(k) {
                    Ok(Value::Str(s)) => s.clone(),
                    Ok(Value::U64(n)) => n.to_string(),
                    Ok(other) => format!("{other:?}"),
                    Err(e) => e.to_string(),
                };
                Json::object([("key", Json::from(k)), ("value", Json::from(v))])
            })
            .collect()
    }

    /// Key slots for the status snapshot.
    fn keys_json(&self) -> Vec<Json> {
        self.keys
            .slot_names()
            .map(|name| {
                let state = match self.keys.state(name) {
                    Ok(SlotState::Empty) => "empty",
                    Ok(SlotState::Loaded) => "loaded",
                    Ok(SlotState::Corrupted) => "corrupted",
                    Err(_) => "unknown",
                };
                let public = self
                    .keys
                    .public_key(name)
                    .map(|k| ap_crypto::hex(&k))
                    .unwrap_or_default();
                Json::object([
                    ("slot", Json::from(name)),
                    ("state", Json::from(state)),
                    ("public", Json::from(public)),
                ])
            })
            .collect()
    }

    /// The JSON snapshot behind `/api/status`.
    pub(crate) fn status(&mut self) -> Json {
        let dtcs = self.dtc_json();
        let (kv, slots) = (self.per_json(), self.keys_json());
        let nodes: Vec<Json> = self
            .nodes
            .iter()
            .map(|n| Json::from(nm_state(n.state())))
            .collect();
        let ts = self.time.status();
        #[allow(clippy::cast_precision_loss)]
        let now = self
            .time
            .now()
            .map_or(Json::Null, |t| Json::from(t.as_secs_f64()));
        let em = match self.em() {
            Some(mut c) => Json::object([
                (
                    "groups",
                    Json::object(
                        FUNCTION_GROUPS
                            .map(|g| (g, Json::from(c.get_state(g).unwrap_or_else(|e| e)))),
                    ),
                ),
                ("running", Json::from(c.running().unwrap_or_default())),
            ]),
            None => Json::Null,
        };
        Json::object([
            (
                "phm",
                Json::object([
                    ("global", Json::from(phm_status(self.phm.global_status()))),
                    (
                        "heartbeat",
                        Json::from(self.phm.status(self.alive).map_or("unknown", phm_status)),
                    ),
                    ("reporting", Json::from(self.heartbeat)),
                ]),
            ),
            ("diag", Json::object([("dtcs", Json::Array(dtcs))])),
            ("per", Json::Array(kv)),
            ("keys", Json::Array(slots)),
            ("nm", Json::Array(nodes)),
            (
                "tsync",
                Json::object([
                    ("time", now),
                    ("synchronized", Json::from(ts.synchronized)),
                    ("timeout", Json::from(ts.timeout)),
                    ("leap", Json::from(ts.time_leap)),
                    ("rate_ppm", Json::from(self.time.rate_deviation() * 1e6)),
                ]),
            ),
            ("em", em),
            ("ucm", self.ucm_status()),
            ("phm_daemon", self.phm_daemon_status()),
            ("fw", self.security.firewall_json()),
            ("idsm", self.security.idsm_json()),
            ("rds", self.rds.as_ref().map_or(Json::Null, RdsDemo::json)),
            (
                "canids",
                self.canids.as_ref().map_or(Json::Null, CanIdsDemo::json),
            ),
            (
                "canreplay",
                self.canreplay
                    .as_ref()
                    .map_or(Json::Null, CanReplayDemo::json),
            ),
        ])
    }

    fn dtc_json(&mut self) -> Vec<Json> {
        self.diag
            .dtcs()
            .matching(0xFF)
            .map(|d| {
                Json::object([
                    ("code", Json::from(format!("{:06X}", d.code))),
                    ("status", Json::from(format!("{:02X}", d.status))),
                    ("occurrences", Json::from(u32::from(d.occurrences))),
                ])
            })
            .collect()
    }

    /// Uses the health management daemon's service at `path` for the status page.
    pub(crate) fn connect_phm(&mut self, path: PathBuf) {
        self.phm_service = Some(path);
    }

    /// Entities supervised by the health management daemon, `null` when not connected.
    fn phm_daemon_status(&self) -> Json {
        let Some(path) = &self.phm_service else {
            return Json::Null;
        };
        ap_phm::service::phm_service::Proxy::connect(&ap_com::transport::LocalAddr::Unix(
            path.clone(),
        ))
        .and_then(|p| p.status())
        .ok()
        .and_then(|text| Json::parse(&text).ok())
        .unwrap_or_else(|| Json::from("unreachable"))
    }

    fn ucm_status(&self) -> Json {
        let Some(path) = &self.ucm else {
            return Json::Null;
        };
        let Ok(proxy) = ap_ucm::service::ucm_service::Proxy::connect(
            &ap_com::transport::LocalAddr::Unix(path.clone()),
        ) else {
            return Json::object([
                ("state", Json::from("unreachable")),
                ("clusters", Json::Array(Vec::new())),
            ]);
        };
        let clusters = proxy
            .get_sw_cluster_info()
            .unwrap_or_default()
            .into_iter()
            .map(|(n, v, st)| {
                Json::object([
                    ("name", Json::from(n)),
                    ("version", Json::from(v)),
                    ("state", Json::from(st)),
                ])
            })
            .collect();
        Json::object([
            (
                "state",
                Json::from(proxy.current_status().unwrap_or_else(|e| e.to_string())),
            ),
            ("clusters", Json::Array(clusters)),
        ])
    }

    /// Starts or stops an attack on the simulated bus of the CAN IDS demo.
    fn can_attack(&self, kind: &str) -> Result<String, String> {
        let c = self
            .canids
            .as_ref()
            .ok_or("the CAN IDS demo is not running")?;
        if kind == "stop" {
            c.inject(None);
            return Ok("attack stopped".into());
        }
        let attack =
            ap_canids::Attack::parse(kind).ok_or_else(|| format!("unknown attack `{kind}`"))?;
        c.inject(Some(attack));
        Ok(format!(
            "{attack} attack injected for {} s",
            crate::canids::ATTACK_SECONDS
        ))
    }

    /// Plays a recorded capture through the pre-trained model, or stops with `None`.
    fn can_replay(&self, name: Option<&str>) -> Result<String, String> {
        self.canreplay
            .as_ref()
            .ok_or("the recorded-traffic replay is not running")?
            .play(name)
    }

    fn act(&mut self, req: &Request) -> Result<String, String> {
        let p = |name: &str| {
            req.query_param(name)
                .ok_or(format!("missing parameter `{name}`"))
        };
        let node = || -> Result<usize, String> {
            p("node")?
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=3).contains(n))
                .map(|n| n - 1)
                .ok_or("node must be 1..3".into())
        };
        match req.path.as_str() {
            "/api/diag" => {
                let request = ap_crypto::from_hex(&String::from_utf8_lossy(&req.body))
                    .ok_or("body must be hex")?;
                let response = self.diag.handle(&request);
                if let Some([0x7F, 0x27, nrc @ (0x35 | 0x36)]) = response.as_deref() {
                    self.security.report(
                        UDS_INVALID_KEY,
                        &format!("SecurityAccess key refused (NRC {nrc:#04x})"),
                    );
                }
                Ok(response.map_or_else(|| "(no response)".into(), |r| ap_crypto::hex(&r)))
            }
            "/api/fw/probe" => self.security.probe(&p("kind")?),
            "/api/fw/state" => self.security.set_state(&p("state")?),
            "/api/canids/attack" => self.can_attack(&p("kind")?),
            "/api/canreplay/play" => self.can_replay(Some(&p("name")?)),
            "/api/canreplay/stop" => self.can_replay(None),
            "/api/rds/corrupt" => {
                self.rds
                    .as_ref()
                    .ok_or("the raw data stream is not running")?
                    .corrupt_next();
                Ok("the next frame will be corrupted".into())
            }
            "/api/phm/stop" => {
                self.heartbeat = false;
                self.log
                    .warn(format_args!("heartbeat stopped from the console"));
                Ok("stopped".into())
            }
            "/api/phm/start" => {
                self.heartbeat = true;
                self.phm.reset(self.alive);
                self.log.info(format_args!("heartbeat restarted"));
                Ok("started".into())
            }
            "/api/nm/request" => {
                let n = node()?;
                self.nodes
                    .get_mut(n)
                    .ok_or("no such node")?
                    .network_request();
                Ok("requested".into())
            }
            "/api/nm/release" => {
                let n = node()?;
                self.nodes
                    .get_mut(n)
                    .ok_or("no such node")?
                    .network_release();
                Ok("released".into())
            }
            "/api/per" => {
                let (key, value) = (p("key")?, p("value")?);
                self.kv
                    .set(&key, Value::Str(value))
                    .map_err(|e| e.to_string())?;
                self.kv.sync().map_err(|e| e.to_string())?;
                Ok("stored".into())
            }
            "/api/keys/generate" => {
                let slot = p("slot")?;
                self.keys.generate(&slot).map_err(|e| e.to_string())?;
                self.log
                    .info(format_args!("generated a key in slot {slot}"));
                Ok("generated".into())
            }
            "/api/dtc/report" => {
                let code = u32::from_str_radix(&p("code")?, 16).map_err(|e| e.to_string())?;
                self.diag
                    .dtcs()
                    .report(code, status::TEST_FAILED | status::CONFIRMED);
                Ok("reported".into())
            }
            "/api/em" => {
                let (fg, mode) = (p("fg")?, p("mode")?);
                let mut c = self.em().ok_or("execution management is not connected")?;
                c.set_state(&fg, &mode)?;
                self.log.info(format_args!("requested {fg} -> {mode}"));
                Ok("ok".into())
            }
            _ => Err("unknown action".into()),
        }
    }

    /// Answers one API request (everything except the page and the log stream).
    pub(crate) fn api(&mut self, req: &Request) -> Response {
        if req.path == "/api/status" {
            return Response::json(self.status().to_string());
        }
        if req.method != "POST" {
            return Response::error(405, "use POST");
        }
        match self.act(req) {
            Ok(msg) => Response::json(Json::object([("ok", Json::from(msg))]).to_string()),
            Err(e) => Response::new(
                400,
                "application/json",
                Json::object([("error", Json::from(e))]).to_string(),
            ),
        }
    }
}

/// Locks the shared platform.
pub(crate) fn lock(p: &Mutex<Platform>) -> MutexGuard<'_, Platform> {
    p.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A logger writing to `sink` for the dashboard application.
pub(crate) fn logger(sink: Arc<MemorySink>) -> Logger {
    Logger::new("DASH", "main", Level::Info, sink)
}

#[cfg(test)]
mod tests {
    use ap_core::ManualClock;

    use super::*;
    use std::fmt::Write as _;

    fn platform(tag: &str) -> (Platform, Arc<ManualClock>, Arc<MemorySink>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ap-dash-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let clock = Arc::new(ManualClock::new());
        let sink = Arc::new(MemorySink::default());
        let p = Platform::new(clock.clone(), logger(sink.clone()), &dir, None, None).unwrap();
        (p, clock, sink, dir)
    }

    fn post(p: &mut Platform, path_and_query: &str, body: &str) -> (u16, String) {
        let (path, query) = path_and_query
            .split_once('?')
            .unwrap_or((path_and_query, ""));
        let req = Request {
            method: "POST".into(),
            path: path.into(),
            query: query.into(),
            headers: ap_http::Headers::new(),
            body: body.as_bytes().to_vec(),
        };
        let r = p.api(&req);
        let ap_http::Body::Bytes(b) = r.body else {
            panic!("expected bytes")
        };
        (r.status, String::from_utf8(b).unwrap())
    }

    #[test]
    fn status_reflects_the_simulation() {
        let (mut p, clock, _, dir) = platform("status");
        for _ in 0..30 {
            clock.advance(Duration::from_millis(100));
            p.tick();
        }
        let s = p.status();
        assert_eq!(
            s.get("phm").unwrap().get("global").unwrap().as_str(),
            Some("ok")
        );
        assert_eq!(
            s.get("tsync")
                .unwrap()
                .get("synchronized")
                .unwrap()
                .as_bool(),
            Some(true)
        );
        assert_eq!(s.get("nm").unwrap().as_array().unwrap().len(), 3);
        assert_eq!(
            s.get("diag")
                .unwrap()
                .get("dtcs")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(
            s.get("per").unwrap().as_array().unwrap().iter().any(|e| e
                .get("key")
                .unwrap()
                .as_str()
                == Some("boot_count"))
        );
        assert_eq!(s.get("em"), Some(&Json::Null));
        assert_eq!(s.get("ucm"), Some(&Json::Null));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stopping_the_heartbeat_expires_the_supervision() {
        let (mut p, clock, sink, dir) = platform("phm");
        post(&mut p, "/api/phm/stop", "");
        for _ in 0..20 {
            clock.advance(Duration::from_millis(100));
            p.tick();
        }
        assert_eq!(
            p.status()
                .get("phm")
                .unwrap()
                .get("global")
                .unwrap()
                .as_str(),
            Some("expired")
        );
        assert!(sink.records().iter().any(|r| r.message.contains("expired")));
        post(&mut p, "/api/phm/start", "");
        assert_eq!(
            p.status()
                .get("phm")
                .unwrap()
                .get("global")
                .unwrap()
                .as_str(),
            Some("ok")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn actions_drive_the_clusters() {
        let (mut p, clock, _, dir) = platform("actions");
        assert_eq!(
            post(&mut p, "/api/diag", "22F190").1,
            format!("{{\"ok\":\"62f190{}\"}}", ap_crypto::hex(demo::VIN))
        );
        assert_eq!(post(&mut p, "/api/diag", "zz").0, 400);
        post(&mut p, "/api/nm/request?node=2", "");
        clock.advance(Duration::from_millis(100));
        p.tick();
        let nm = p.status();
        assert_eq!(
            nm.get("nm").unwrap().as_array().unwrap()[1].as_str(),
            Some("RepeatMessage")
        );
        assert_eq!(
            nm.get("nm").unwrap().as_array().unwrap()[0].as_str(),
            Some("RepeatMessage"),
            "woken by the PDU"
        );
        assert_eq!(post(&mut p, "/api/nm/request?node=9", "").0, 400);
        assert_eq!(post(&mut p, "/api/per?key=driver&value=Ahmed", "").0, 200);
        assert_eq!(
            post(&mut p, "/api/keys/generate?slot=package_signer", "").0,
            200
        );
        let s = p.status();
        let slot = &s.get("keys").unwrap().as_array().unwrap()[0];
        assert_eq!(slot.get("state").unwrap().as_str(), Some("loaded"));
        assert_eq!(slot.get("public").unwrap().as_str().unwrap().len(), 64);
        assert_eq!(post(&mut p, "/api/dtc/report?code=C0FFEE", "").0, 200);
        assert_eq!(
            post(&mut p, "/api/em?fg=FG_1&mode=on", "").0,
            400,
            "no EM connected"
        );
        assert_eq!(post(&mut p, "/api/unknown", "").0, 400);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn firewall_probes_become_qualified_security_events() {
        let (mut p, clock, sink, dir) = platform("security");
        let (code, body) = post(&mut p, "/api/fw/probe?kind=telnet", "");
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("rejected by rule telnet"), "{body}");
        assert!(
            post(&mut p, "/api/fw/probe?kind=scan", "")
                .1
                .contains("20 of 20")
        );
        assert!(
            post(&mut p, "/api/fw/probe?kind=doip", "")
                .1
                .contains("dropped")
        );
        p.tick(); // the forbidden-service event qualifies at once
        clock.advance(Duration::from_secs(1));
        p.tick(); // the aggregated drops close their interval
        let idsm = p.status().get("idsm").unwrap().clone();
        let names: Vec<String> = idsm
            .get("events")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e.get("name").unwrap().as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["FW_PACKET_DROPPED", "FW_FORBIDDEN_SERVICE"]);
        let records = sink.records();
        assert!(
            records
                .iter()
                .any(|r| r.message.contains("FW_PACKET_DROPPED x21"))
        );

        assert_eq!(post(&mut p, "/api/fw/state?state=Workshop", "").0, 200);
        assert!(
            post(&mut p, "/api/fw/probe?kind=doip", "")
                .1
                .contains("accepted by rule doip")
        );
        assert_eq!(post(&mut p, "/api/fw/probe?kind=bogus", "").0, 400);
        assert!(
            p.status()
                .get("fw")
                .unwrap()
                .get("nft")
                .unwrap()
                .as_str()
                .unwrap()
                .contains("tcp dport 13400 accept")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wrong_keys_qualify_after_the_threshold() {
        let (mut p, _clock, _, dir) = platform("keys");
        post(&mut p, "/api/diag", "1003");
        for _ in 0..2 {
            post(&mut p, "/api/diag", "2701");
            assert_eq!(
                post(&mut p, "/api/diag", "270200000000").1,
                "{\"ok\":\"7f2735\"}"
            );
        }
        p.tick();
        let idsm = p.status().get("idsm").unwrap().clone();
        let events = idsm.get("events").unwrap().as_array().unwrap();
        assert_eq!(
            events.len(),
            1,
            "the first wrong key is below the threshold"
        );
        assert_eq!(
            events[0].get("name").unwrap().as_str(),
            Some("UDS_INVALID_KEY")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn raw_data_stream_detects_corrupted_frames() {
        let (mut p, _clock, _, dir) = platform("rds");
        p.start_rds().unwrap();
        assert_eq!(post(&mut p, "/api/rds/corrupt", "").0, 200);
        let mut seen = false;
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(20));
            p.tick();
            let idsm = p.status().get("idsm").unwrap().clone();
            if idsm
                .get("events")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e.get("name").unwrap().as_str() == Some("RDS_INTEGRITY"))
            {
                seen = true;
                break;
            }
        }
        assert!(seen, "the corrupted frame became a security event");
        let rds = p.status().get("rds").unwrap().clone();
        assert_eq!(rds.get("errors").unwrap().as_u64(), Some(1));
        assert!(rds.get("frames").unwrap().as_u64().unwrap() >= 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recorded_traffic_replay_reports_to_idsm() {
        let (mut p, clock, sink, dir) = platform("canreplay");
        // A short labelled capture with a gear spoofing burst, as the ROAD excerpts are stored.
        let caps = dir.join("captures");
        std::fs::create_dir_all(&caps).unwrap();
        let mut sim = ap_canids::Simulator::new(3);
        let mut csv = String::new();
        for t in 0..30 {
            #[allow(clippy::cast_precision_loss)]
            let until = f64::from(t) * 0.1;
            if t == 12 {
                sim.start_attack(ap_canids::Attack::GearSpoofing);
            }
            for f in sim.run_until(until) {
                let bytes: Vec<String> = f
                    .frame
                    .data
                    .iter()
                    .take(usize::from(f.frame.dlc))
                    .map(|b| format!("{b:02X}"))
                    .collect();
                let _ = writeln!(
                    csv,
                    "{:.6},{:03X},{},{},{}",
                    f.frame.time,
                    f.frame.id,
                    f.frame.dlc,
                    bytes.join(","),
                    if f.attack == Some(true) { 'T' } else { 'R' }
                );
            }
        }
        std::fs::write(caps.join("road_fabrication_gear.csv"), csv).unwrap();
        let model = dir.join("model.json");
        std::fs::write(&model, ap_canids::DEMO_MODEL).unwrap();
        p.start_canreplay(&model, &caps).unwrap();
        let replay = p.status().get("canreplay").unwrap().clone();
        assert_eq!(replay.get("captures").unwrap().as_array().unwrap().len(), 1);
        assert_eq!(replay.get("playing").unwrap().as_bool(), Some(false));
        assert_eq!(post(&mut p, "/api/canreplay/play?name=nope", "").0, 400);
        assert!(
            post(&mut p, "/api/canreplay/play?name=road_fabrication_gear", "")
                .1
                .contains("replaying fabrication: gear")
        );
        let mut seen = false;
        for _ in 0..120 {
            std::thread::sleep(Duration::from_millis(50));
            clock.advance(Duration::from_millis(100));
            p.tick();
            let idsm = p.status().get("idsm").unwrap().clone();
            if idsm
                .get("events")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .any(|e| {
                    e.get("name").unwrap().as_str() == Some("CAN_ANOMALY")
                        && e.get("context")
                            .unwrap()
                            .as_str()
                            .unwrap_or("")
                            .contains("recorded traffic")
                })
            {
                seen = true;
                break;
            }
        }
        assert!(seen, "the replayed spoofing burst was reported to IdsM");
        let replay = p.status().get("canreplay").unwrap().clone();
        assert!(replay.get("hits").unwrap().as_u64().unwrap() > 0);
        assert!(
            sink.records()
                .iter()
                .any(|r| r.message.contains("CAN replay"))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn can_ids_alarms_become_security_events() {
        let (mut p, clock, sink, dir) = platform("canids");
        p.start_canids(None).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        p.tick();
        let can = p.status().get("canids").unwrap().clone();
        assert_eq!(
            can.get("alarm").unwrap().as_bool(),
            Some(false),
            "normal traffic"
        );
        assert!(can.get("frames").unwrap().as_u64().unwrap() > 300);
        assert!(
            post(&mut p, "/api/canids/attack?kind=gear", "")
                .1
                .contains("gear attack injected")
        );
        assert_eq!(post(&mut p, "/api/canids/attack?kind=nope", "").0, 400);
        let mut seen = false;
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(50));
            clock.advance(Duration::from_millis(100)); // IdsM aggregation runs on the platform clock
            p.tick();
            let idsm = p.status().get("idsm").unwrap().clone();
            if idsm
                .get("events")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e.get("name").unwrap().as_str() == Some("CAN_ANOMALY"))
            {
                seen = true;
                break;
            }
        }
        assert!(seen, "the alarm was reported to IdsM");
        assert!(
            sink.records()
                .iter()
                .any(|r| r.message.contains("CAN IDS: anomaly"))
        );
        assert!(
            post(&mut p, "/api/canids/attack?kind=stop", "")
                .1
                .contains("stopped")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
