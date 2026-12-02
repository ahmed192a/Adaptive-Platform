//! `apctl`: one command-line tool for the platform. It replaces the C++ tree's `ap_per_tool` and
//! the Java Manifest Builder; the Java Service Generator is replaced by the `ap_com::service!`
//! macro.
//!
//! ```text
//! apctl manifest validate DIR
//! apctl keygen SEED_FILE                 write a new Ed25519 seed (hex), print the public key
//! apctl pubkey SEED_FILE
//! apctl pkg build --name N --version X.Y.Z [--fg FG,...] --key SEED_FILE --out FILE INPUT...
//! apctl pkg inspect FILE [--trust PUBKEY_HEX]
//! apctl per list|get|set|remove DB_FILE [KEY] [VALUE]
//! apctl em get FG | set FG MODE | running            --control SOCKET
//! apctl ucm info | install FILE                       --ucm SOCKET | --ucm-tcp ADDR
//! apctl diag send HEX [--ecu HOST:PORT] [--target HEX]
//! apctl sd listen [--bind ADDR] [--seconds N]
//! ```
//!
//! [`run`] does the work and returns the text to print, so every command is unit-testable.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use ap_com::transport::LocalAddr;
use ap_exec::manifest::{ExecutionManifest, MachineManifest};
use ap_per::{KeyValueStorage, Value};
use ap_ucm::package::{PackageManifest, SoftwarePackage};

/// Usage text.
pub const USAGE: &str = "usage:
  apctl manifest validate DIR
  apctl keygen SEED_FILE | pubkey SEED_FILE
  apctl pkg build --name N --version X.Y.Z [--fg FG,...] --key SEED_FILE --out FILE INPUT...
  apctl pkg inspect FILE [--trust PUBKEY_HEX]
  apctl per list|get|set|remove DB_FILE [KEY] [VALUE]
  apctl em get FG | set FG MODE | running  --control SOCKET
  apctl ucm info | install FILE  (--ucm SOCKET | --ucm-tcp ADDR)
  apctl diag send HEX [--ecu HOST:PORT] [--target HEX]
  apctl sd listen [--bind ADDR] [--seconds N]";

struct Args {
    positional: Vec<String>,
    options: Vec<(String, String)>,
}

impl Args {
    fn parse(args: &[String]) -> Self {
        let mut a = Self {
            positional: Vec::new(),
            options: Vec::new(),
        };
        let mut it = args.iter();
        while let Some(s) = it.next() {
            match s.strip_prefix("--") {
                Some(name) => a
                    .options
                    .push((name.to_owned(), it.next().cloned().unwrap_or_default())),
                None => a.positional.push(s.clone()),
            }
        }
        a
    }

    fn opt(&self, name: &str) -> Option<&str> {
        self.options
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    fn need(&self, name: &str) -> Result<&str, String> {
        self.opt(name).ok_or(format!("--{name} is required"))
    }

    fn pos(&self, i: usize, what: &str) -> Result<&str, String> {
        self.positional
            .get(i)
            .map(String::as_str)
            .ok_or(format!("missing {what}\n{USAGE}"))
    }
}

fn read_seed(path: &str) -> Result<ap_crypto::curve25519::Ed25519Keypair, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let seed: [u8; 32] = ap_crypto::from_hex(&text)
        .and_then(|b| b.try_into().ok())
        .ok_or(format!("{path}: not a 32-byte hex seed"))?;
    Ok(ap_crypto::curve25519::Ed25519Keypair::from_seed(&seed))
}

fn write_secret(path: &str, text: &str) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("{path}: {e}"))?;
    f.write_all(text.as_bytes()).map_err(|e| e.to_string())
}

fn manifest_validate(dir: &str) -> Result<String, String> {
    let read =
        |n: &str| std::fs::read_to_string(Path::new(dir).join(n)).map_err(|e| format!("{n}: {e}"));
    let machine = MachineManifest::parse(&read("machine_manifest.json")?)
        .map_err(|e| format!("machine manifest: {e}"))?;
    let exec = ExecutionManifest::parse(&read("execution_manifest.json")?)
        .map_err(|e| format!("execution manifest: {e}"))?;
    exec.validate(&machine)
        .map_err(|e| format!("inconsistent manifests: {e}"))?;
    let mut out = format!("machine manifest `{}`:\n", machine.id);
    for (fg, modes) in &machine.function_groups {
        let _ = writeln!(out, "  {fg}: {}", modes.join(", "));
    }
    let _ = writeln!(out, "execution manifest `{}`:", exec.id);
    for p in &exec.processes {
        let when: Vec<String> = p
            .configs
            .iter()
            .map(|c| {
                c.dependencies
                    .iter()
                    .map(|d| format!("{} in [{}]", d.function_group, d.modes.join("|")))
                    .collect::<Vec<_>>()
                    .join(" and ")
            })
            .collect();
        let _ = writeln!(out, "  {} runs when {}", p.name, when.join(" or "));
    }
    out.push_str("OK");
    Ok(out)
}

fn pkg(a: &Args) -> Result<String, String> {
    match a.pos(1, "pkg command")? {
        "build" => {
            let key = read_seed(a.need("key")?)?;
            let files = a
                .positional
                .iter()
                .skip(2)
                .map(|path| {
                    let name = Path::new(path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .ok_or(format!("{path}: bad file name"))?;
                    Ok((
                        name.to_owned(),
                        std::fs::read(path).map_err(|e| format!("{path}: {e}"))?,
                    ))
                })
                .collect::<Result<Vec<_>, String>>()?;
            let manifest = PackageManifest {
                name: a.need("name")?.to_owned(),
                version: a
                    .need("version")?
                    .parse()
                    .map_err(|e: ap_ucm::UcmError| e.to_string())?,
                function_groups: a
                    .opt("fg")
                    .map(|g| g.split(',').map(str::to_owned).collect())
                    .unwrap_or_default(),
            };
            let bytes = SoftwarePackage { manifest, files }
                .build(|m| key.sign(m))
                .map_err(|e| e.to_string())?;
            let out = a.need("out")?;
            std::fs::write(out, &bytes).map_err(|e| format!("{out}: {e}"))?;
            Ok(format!("wrote {out} ({} bytes)", bytes.len()))
        }
        "inspect" => {
            let path = a.pos(2, "package file")?;
            let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
            let pkg = SoftwarePackage::parse_unverified(&bytes).map_err(|e| e.to_string())?;
            let mut out = format!(
                "{} {}\nfunction groups: {}\n",
                pkg.manifest.name,
                pkg.manifest.version,
                pkg.manifest.function_groups.join(", ")
            );
            for (name, data) in &pkg.files {
                let _ = writeln!(out, "  {name} ({} bytes)", data.len());
            }
            let verdict = match a.opt("trust") {
                Some(hex) => {
                    let key: [u8; 32] = ap_crypto::from_hex(hex)
                        .and_then(|k| k.try_into().ok())
                        .ok_or("--trust: 32-byte hex key")?;
                    match SoftwarePackage::parse_verified(&bytes, &[key]) {
                        Ok(_) => "signature: valid".to_owned(),
                        Err(e) => format!("signature: INVALID ({e})"),
                    }
                }
                None => "signature: not checked (use --trust)".to_owned(),
            };
            out.push_str(&verdict);
            Ok(out)
        }
        other => Err(format!("unknown pkg command `{other}`")),
    }
}

fn per(a: &Args) -> Result<String, String> {
    let cmd = a.pos(1, "per command")?;
    let db = a.pos(2, "database file")?;
    let mut kv =
        KeyValueStorage::open(db, KeyValueStorage::DEFAULT_QUOTA).map_err(|e| e.to_string())?;
    let show = |v: &Value| match v {
        Value::Str(s) => s.clone(),
        Value::U64(n) => n.to_string(),
        Value::I64(n) => n.to_string(),
        Value::F64(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Bytes(b) => format!("0x{}", ap_crypto::hex(b)),
    };
    match cmd {
        "list" => Ok(kv
            .keys()
            .map(|k| format!("{k} = {}", kv.get(k).map(show).unwrap_or_default()))
            .collect::<Vec<_>>()
            .join("\n")),
        "get" => kv
            .get(a.pos(3, "key")?)
            .map(show)
            .map_err(|e| e.to_string()),
        "set" => {
            let (key, value) = (a.pos(3, "key")?, a.pos(4, "value")?);
            let v = value
                .parse::<u64>()
                .map_or_else(|_| Value::Str(value.to_owned()), Value::U64);
            kv.set(key, v).map_err(|e| e.to_string())?;
            kv.sync().map_err(|e| e.to_string())?;
            Ok(format!("{key} stored"))
        }
        "remove" => {
            let key = a.pos(3, "key")?;
            kv.remove(key).map_err(|e| e.to_string())?;
            kv.sync().map_err(|e| e.to_string())?;
            Ok(format!("{key} removed"))
        }
        other => Err(format!("unknown per command `{other}`")),
    }
}

fn em(a: &Args) -> Result<String, String> {
    let mut c =
        ap_exec::control::StateClient::connect(a.need("control")?).map_err(|e| e.to_string())?;
    match a.pos(1, "em command")? {
        "get" => c.get_state(a.pos(2, "function group")?),
        "set" => c
            .set_state(a.pos(2, "function group")?, a.pos(3, "mode")?)
            .map(|()| "OK".into()),
        "running" => c.running().map(|p| p.join("\n")),
        other => Err(format!("unknown em command `{other}`")),
    }
}

fn ucm(a: &Args) -> Result<String, String> {
    use ap_ucm::service::ucm_service;
    let addr = match (a.opt("ucm"), a.opt("ucm-tcp")) {
        (Some(p), _) => LocalAddr::Unix(p.into()),
        (None, Some(t)) => LocalAddr::Tcp(t.parse().map_err(|e| format!("--ucm-tcp: {e}"))?),
        (None, None) => return Err("--ucm SOCKET or --ucm-tcp ADDR is required".into()),
    };
    let proxy = ucm_service::Proxy::connect(&addr).map_err(|e| e.to_string())?;
    match a.pos(1, "ucm command")? {
        "info" => {
            let mut out = format!(
                "state: {}\n",
                proxy.current_status().map_err(|e| e.to_string())?
            );
            for (name, version, state) in proxy.get_sw_cluster_info().map_err(|e| e.to_string())? {
                let _ = writeln!(out, "{name} {version} ({state})");
            }
            Ok(out.trim_end().to_owned())
        }
        "install" => {
            let path = a.pos(2, "package file")?;
            let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
            ap_ucm::service::install(&proxy, &bytes).map_err(|e| e.to_string())?;
            Ok(format!("installed {path}"))
        }
        other => Err(format!("unknown ucm command `{other}`")),
    }
}

fn diag(a: &Args) -> Result<String, String> {
    if a.pos(1, "diag command")? != "send" {
        return Err(USAGE.into());
    }
    let req = ap_crypto::from_hex(a.pos(2, "request hex")?).ok_or("request must be hex")?;
    let ecu = a.opt("ecu").unwrap_or("127.0.0.1:13400");
    let target = match a.opt("target") {
        Some(t) => u16::from_str_radix(t.trim_start_matches("0x"), 16)
            .map_err(|e| format!("--target: {e}"))?,
        None => ap_diag::demo::ECU_ADDRESS,
    };
    let mut c = ap_diag::doip::DoipClient::connect(ecu, ap_diag::demo::TESTER_ADDRESS)
        .map_err(|e| e.to_string())?;
    match c
        .request(target, &req, Duration::from_millis(500))
        .map_err(|e| e.to_string())?
    {
        Some(r) => Ok(ap_crypto::hex(&r)),
        None => Ok("(no response)".into()),
    }
}

fn sd(a: &Args) -> Result<String, String> {
    use std::sync::{Arc, Mutex};
    let bind = a.opt("bind").unwrap_or("0.0.0.0:30490");
    let seconds: u64 = a.opt("seconds").and_then(|s| s.parse().ok()).unwrap_or(5);
    let registry = Arc::new(Mutex::new(ap_com::registry::ServiceRegistry::new(
        Arc::new(ap_core::SystemClock::new()),
    )));
    let mut rx =
        ap_com::sd_net::SdReceiver::bind(bind, Arc::clone(&registry)).map_err(|e| e.to_string())?;
    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    while std::time::Instant::now() < deadline {
        rx.poll(Duration::from_millis(200))
            .map_err(|e| e.to_string())?;
    }
    let reg = registry.lock().map_err(|_| "registry poisoned")?;
    let lines: Vec<String> = reg
        .offers()
        .into_iter()
        .map(|(k, o)| {
            let eps: Vec<String> = o
                .endpoints
                .iter()
                .map(|e| format!("{:?} {}", e.protocol, e.addr))
                .collect();
            format!(
                "{:#06x}/{} v{}.{} at {}",
                k.service_id,
                k.instance_id,
                o.major_version,
                o.minor_version,
                eps.join(", ")
            )
        })
        .collect();
    Ok(if lines.is_empty() {
        "no offers received".into()
    } else {
        lines.join("\n")
    })
}

/// Runs one `apctl` command and returns its output.
pub fn run(args: &[String]) -> Result<String, String> {
    let a = Args::parse(args);
    match a.pos(0, "command")? {
        "manifest" if a.pos(1, "manifest command")? == "validate" => {
            manifest_validate(a.pos(2, "directory")?)
        }
        "keygen" => {
            let path = a.pos(1, "seed file")?;
            let seed = ap_crypto::rng::array::<32>().map_err(|e| e.to_string())?;
            write_secret(path, &ap_crypto::hex(&seed))?;
            Ok(ap_crypto::hex(
                &ap_crypto::curve25519::Ed25519Keypair::from_seed(&seed).public(),
            ))
        }
        "pubkey" => Ok(ap_crypto::hex(&read_seed(a.pos(1, "seed file")?)?.public())),
        "pkg" => pkg(&a),
        "per" => per(&a),
        "em" => em(&a),
        "ucm" => ucm(&a),
        "diag" => diag(&a),
        "sd" => sd(&a),
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apctl(line: &str) -> Result<String, String> {
        run(&line
            .split_whitespace()
            .map(String::from)
            .collect::<Vec<_>>())
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("apctl-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn validates_the_shipped_manifests() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../App/Manifests");
        let out = apctl(&format!("manifest validate {dir}")).unwrap();
        assert!(
            out.contains("UCM_SERVER runs when MachineFG in [Running]"),
            "{out}"
        );
        assert!(out.ends_with("OK"));
        assert!(apctl("manifest validate /nonexistent").is_err());
    }

    #[test]
    fn keygen_build_and_inspect_a_package() {
        let d = tmp("pkg");
        let seed = d.join("signer.seed");
        let public = apctl(&format!("keygen {}", seed.display())).unwrap();
        assert_eq!(
            apctl(&format!("pubkey {}", seed.display())).unwrap(),
            public
        );
        assert!(
            apctl(&format!("keygen {}", seed.display())).is_err(),
            "never overwrites a key"
        );
        std::fs::write(d.join("app"), b"binary").unwrap();
        let pkg = d.join("radar.apkg");
        apctl(&format!(
            "pkg build --name radar --version 1.2.3 --fg FG_1 --key {} --out {} {}",
            seed.display(),
            pkg.display(),
            d.join("app").display()
        ))
        .unwrap();
        let out = apctl(&format!("pkg inspect {} --trust {public}", pkg.display())).unwrap();
        assert!(
            out.starts_with("radar 1.2.3\nfunction groups: FG_1\n  app (6 bytes)"),
            "{out}"
        );
        assert!(out.ends_with("signature: valid"));
        let wrong = ap_crypto::hex(&[1; 32]);
        assert!(
            apctl(&format!("pkg inspect {} --trust {wrong}", pkg.display()))
                .unwrap()
                .contains("INVALID")
        );
    }

    #[test]
    fn persistency_commands() {
        let db = tmp("per").join("kv.db");
        let db = db.display();
        apctl(&format!("per set {db} speed_limit 130")).unwrap();
        apctl(&format!("per set {db} driver Ahmed")).unwrap();
        assert_eq!(apctl(&format!("per get {db} speed_limit")).unwrap(), "130");
        assert_eq!(
            apctl(&format!("per list {db}")).unwrap(),
            "driver = Ahmed\nspeed_limit = 130"
        );
        apctl(&format!("per remove {db} driver")).unwrap();
        assert!(apctl(&format!("per get {db} driver")).is_err());
    }

    #[test]
    fn diag_send_reaches_a_doip_ecu() {
        use std::sync::{Arc, Mutex};
        let diag = Arc::new(Mutex::new(ap_diag::demo::server(Arc::new(
            ap_core::ManualClock::new(),
        ))));
        let server =
            ap_diag::doip::DoipServer::bind("127.0.0.1:0", ap_diag::demo::entity(), diag).unwrap();
        let out = apctl(&format!("diag send 3E00 --ecu {}", server.local_addr())).unwrap();
        assert_eq!(out, "7e00");
    }

    #[test]
    fn usage_errors() {
        assert!(apctl("").is_err());
        assert!(apctl("frobnicate").unwrap_err().starts_with("usage"));
        assert!(apctl("em get FG_1").unwrap_err().contains("--control"));
        assert!(apctl("ucm info").unwrap_err().contains("--ucm"));
    }
}
