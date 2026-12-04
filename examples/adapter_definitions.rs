//! Publisher tool for signed adapter definitions (CI and maintainers only).
//!
//! ```text
//! cargo run --example adapter_definitions -- public
//! cargo run --example adapter_definitions -- sign adapters/definitions.json out.json
//! cargo run --example adapter_definitions -- verify out.json
//! ```
//!
//! `public` and `sign` read the 32-byte seed, hex encoded, from
//! `MUSTER_ADAPTER_DEFINITIONS_SIGNING_KEY`. It is never printed.

use std::process::ExitCode;

use muster::adapters::definitions;
use muster::signing::{from_hex, Signer};
use zeroize::Zeroizing;

const KEY_ENV: &str = "MUSTER_ADAPTER_DEFINITIONS_SIGNING_KEY";

fn signer() -> Result<Signer, String> {
    let hex = Zeroizing::new(std::env::var(KEY_ENV).map_err(|_| format!("{KEY_ENV} is not set"))?);
    let bytes = Zeroizing::new(
        from_hex(hex.trim())
            .filter(|b| b.len() == 32)
            .ok_or_else(|| format!("{KEY_ENV} must be 64 hex characters"))?,
    );
    let mut seed = Zeroizing::new([0u8; 32]);
    seed.copy_from_slice(&bytes);
    Ok(Signer::from_seed(&seed))
}

fn run(args: &[String]) -> Result<(), String> {
    match args {
        [cmd] if cmd == "public" => {
            println!("{}", signer()?.public());
            Ok(())
        }
        [cmd, input, output] if cmd == "sign" => {
            let text = std::fs::read_to_string(input).map_err(|e| format!("{input}: {e}"))?;
            let envelope = definitions::sign(&signer()?, &text).map_err(|e| e.to_string())?;
            definitions::open(&envelope)
                .map_err(|e| format!("signed copy does not verify: {e}"))?;
            std::fs::write(output, envelope).map_err(|e| format!("{output}: {e}"))?;
            Ok(())
        }
        [cmd, input] if cmd == "verify" => {
            let text = std::fs::read_to_string(input).map_err(|e| format!("{input}: {e}"))?;
            let (defs, key) = definitions::open(&text).map_err(|e| e.to_string())?;
            println!("serial {} signed by {key}", defs.serial);
            Ok(())
        }
        _ => Err(
            "usage: adapter_definitions public | sign <definitions.json> <out> | verify <signed>"
                .into(),
        ),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
