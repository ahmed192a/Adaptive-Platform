//! `secure-vault`: key slots protected by a passphrase.
//!
//! ```text
//! secure-vault --dir DIR --pass PASSPHRASE generate SLOT
//! secure-vault --dir DIR --pass PASSPHRASE public SLOT
//! secure-vault --dir DIR --pass PASSPHRASE sign SLOT MESSAGE
//! secure-vault --dir DIR --pass PASSPHRASE verify SLOT MESSAGE SIGNATURE_HEX
//! ```
//!
//! Slots hold Ed25519 keys that cannot be exported. A wrong passphrase makes every slot read as
//! corrupted rather than revealing anything.

use std::process::ExitCode;

use ap_crypto::keyslot::{
    Algorithm, KeyStorageProvider, SlotPrototype, Usage, wrapping_key_from_passphrase,
};

fn run(args: &[(String, String)]) -> Result<String, String> {
    let dir = ap_demos::arg(args, "dir").ok_or("--dir is required")?;
    let pass = ap_demos::arg(args, "pass").ok_or("--pass is required")?;
    let positional: Vec<&str> = args
        .iter()
        .filter(|(n, _)| n.is_empty())
        .map(|(_, v)| v.as_str())
        .collect();
    let (cmd, slot) = match positional.as_slice() {
        [cmd, slot, ..] => (*cmd, *slot),
        _ => return Err("expected a command and a slot".into()),
    };
    let wrap = wrapping_key_from_passphrase(pass, b"secure-vault").map_err(|e| e.to_string())?;
    let mut ksp = KeyStorageProvider::open(dir, wrap).map_err(|e| e.to_string())?;
    let proto = SlotPrototype {
        algorithm: Algorithm::Ed25519,
        usage: Usage::SIGN | Usage::VERIFY,
        exportable: false,
        persistent: true,
    };
    let state = ksp.define_slot(slot, proto).map_err(|e| e.to_string())?;
    let message = positional.get(2).copied().unwrap_or_default().as_bytes();
    match cmd {
        "generate" => {
            ksp.generate(slot).map_err(|e| e.to_string())?;
            Ok(format!(
                "generated; public key {}",
                ap_crypto::hex(&ksp.public_key(slot).map_err(|e| e.to_string())?)
            ))
        }
        "public" => ksp
            .public_key(slot)
            .map(|k| ap_crypto::hex(&k))
            .map_err(|e| format!("{e} (slot is {state:?})")),
        "sign" => ksp
            .sign(slot, message)
            .map(|s| ap_crypto::hex(&s))
            .map_err(|e| format!("{e} (slot is {state:?})")),
        "verify" => {
            let sig: [u8; 64] = positional
                .get(3)
                .and_then(|h| ap_crypto::from_hex(h))
                .and_then(|b| b.try_into().ok())
                .ok_or("signature must be 64 bytes of hex")?;
            ksp.verify(slot, message, &sig)
                .map(|()| "valid".to_owned())
                .map_err(|e| e.to_string())
        }
        other => Err(format!("unknown command `{other}`")),
    }
}

fn main() -> ExitCode {
    match run(&ap_demos::parse_args(std::env::args().skip(1))) {
        Ok(out) => {
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("secure-vault: {e}");
            ExitCode::FAILURE
        }
    }
}
