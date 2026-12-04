//! Muster in the browser: the real engine, adapters, vault (age) and fleet
//! commands compiled to WebAssembly, running over an in-memory filesystem
//! and git (`muster::platform`). See `SOURCE.md` next to the built package
//! for the JavaScript API.
#![cfg(target_arch = "wasm32")]

pub mod fleet;

use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console)]
    fn error(message: &str);
}

/// Panics are bugs: print them to the console before the module traps.
#[wasm_bindgen(start)]
pub fn start() {
    std::panic::set_hook(Box::new(|info| {
        error(&format!("muster-wasm panicked: {info}"))
    }));
}

fn js(value: &serde_json::Value) -> Result<JsValue, JsError> {
    js_sys::JSON::parse(&value.to_string()).map_err(|_| JsError::new("cannot encode the result"))
}

fn err(e: fleet::DemoError) -> JsError {
    JsError::new(&e.0)
}

/// A fleet of simulated machines sharing one config repository.
#[wasm_bindgen]
pub struct Fleet(fleet::Fleet);

#[wasm_bindgen]
impl Fleet {
    /// Creates the fleet: machine `admin` runs `muster init` and publishes
    /// the repo. Only one fleet exists at a time; a new one starts clean.
    #[wasm_bindgen(constructor)]
    pub fn new(admin: &str) -> Result<Fleet, JsError> {
        fleet::Fleet::new(admin).map(Fleet).map_err(err)
    }

    /// `join` on a new machine, `approve` on the admin, `sync` on the new
    /// machine. Returns `{join, approve, sync}` envelopes.
    #[wasm_bindgen(js_name = addMachine)]
    pub fn add_machine(&mut self, name: &str) -> Result<JsValue, JsError> {
        js(&self.0.add_machine(name).map_err(err)?)
    }

    /// Writes a file of `machine`'s config repo and syncs (commit + push).
    /// Returns the `sync` envelope.
    #[wasm_bindgen(js_name = writeFile)]
    pub fn write_file(
        &mut self,
        machine: &str,
        path: &str,
        content: &str,
    ) -> Result<JsValue, JsError> {
        js(&self.0.write_file(machine, path, content).map_err(err)?)
    }

    /// Reads a file of `machine`'s config repo; `undefined` when absent.
    #[wasm_bindgen(js_name = readFile)]
    pub fn read_file(&self, machine: &str, path: &str) -> Result<Option<String>, JsError> {
        self.0.read_file(machine, path).map_err(err)
    }

    /// `sync` on `machine`. Returns `{envelope, adapters: [{id, name,
    /// files: [{path, content}]}]}`.
    pub fn sync(&mut self, machine: &str) -> Result<JsValue, JsError> {
        js(&self.0.sync(machine).map_err(err)?)
    }

    /// `secret add <group/name>` with `value` on `machine`, then `sync`.
    #[wasm_bindgen(js_name = setSecret)]
    pub fn set_secret(
        &mut self,
        machine: &str,
        path: &str,
        value: &str,
    ) -> Result<JsValue, JsError> {
        js(&self.0.set_secret(machine, path, value).map_err(err)?)
    }

    /// `secret get <reference> --reveal` on `machine`: the envelope, with
    /// `ok: true` and the value, or `ok: false` and the real error.
    #[wasm_bindgen(js_name = getSecret)]
    pub fn get_secret(&mut self, machine: &str, reference: &str) -> Result<JsValue, JsError> {
        js(&self.0.get_secret(machine, reference).map_err(err)?)
    }

    /// `revoke <machine>` on the admin. Returns the envelope.
    pub fn revoke(&mut self, machine: &str) -> Result<JsValue, JsError> {
        js(&self.0.revoke(machine).map_err(err)?)
    }

    /// `[{name, admin, status: "member"|"pending"|"revoked", recipient,
    /// reads_vault}]`.
    pub fn machines(&self) -> Result<JsValue, JsError> {
        js(&self.0.machines())
    }

    /// The revocation state: `{enrolled, revoked, requests, approvals,
    /// activeAdmins, vaultReaders}` (the TLA+ model's variables).
    pub fn state(&self) -> Result<JsValue, JsError> {
        js(&self.0.state())
    }

    /// Every recorded step: `[{action, machine, admin, call, state}]`.
    pub fn trace(&self) -> Result<JsValue, JsError> {
        js(&self.0.trace_json())
    }

    /// Every file in `machine`'s home directory: `{"<path under ~>": text}`.
    #[wasm_bindgen(js_name = exportHome)]
    pub fn export_home(&self, machine: &str) -> Result<JsValue, JsError> {
        js(&serde_json::to_value(self.0.export_home(machine).map_err(err)?).unwrap_or_default())
    }

    /// Adds a machine whose home holds exactly `files` (as `exportHome`
    /// returns them, e.g. copied from a native machine); its config repo
    /// gets one commit of those files.
    #[wasm_bindgen(js_name = importHome)]
    pub fn import_home(&mut self, machine: &str, files: JsValue) -> Result<(), JsError> {
        self.0
            .import_home(machine, &string_map(files)?)
            .map_err(err)
    }

    /// Runs a Muster command on `machine` with JSON `params` (as the web
    /// panel sends them). Returns the envelope. With the `all-commands`
    /// feature (default) any command; without it, only the ones the demo uses.
    pub fn run(&self, machine: &str, command: &str, params: JsValue) -> Result<JsValue, JsError> {
        let text = js_sys::JSON::stringify(&params)
            .map(String::from)
            .unwrap_or_else(|_| "{}".into());
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| JsError::new(&e.to_string()))?;
        let mut p = muster::registry::Params::default();
        if let Some(map) = value.as_object() {
            for (k, v) in map {
                p.set(k.clone(), v.clone());
            }
        }
        js(&fleet::run(machine, command, &p).map_err(err)?)
    }
}

fn string_map(value: JsValue) -> Result<std::collections::BTreeMap<String, String>, JsError> {
    let text = js_sys::JSON::stringify(&value)
        .map(String::from)
        .map_err(|_| JsError::new("expected an object of path -> text"))?;
    serde_json::from_str(&text).map_err(|_| JsError::new("expected an object of path -> text"))
}

/// `muster agents apply` on a throwaway machine whose config repo holds
/// exactly `files` (`{"muster.toml": "...", "AGENTS.md": "..."}`). Returns
/// `{envelope, files: {"<path under ~>": "<content>"}}`. Independent of any
/// fleet.
#[wasm_bindgen(js_name = renderConfig)]
pub fn render_config(files: JsValue) -> Result<JsValue, JsError> {
    js(&fleet::render_config(&string_map(files)?).map_err(err)?)
}

/// Muster's version.
#[wasm_bindgen]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}
