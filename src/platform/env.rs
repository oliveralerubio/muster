//! Environment variables. Native: the process environment (`std::env`).
//! WebAssembly: one map per simulated machine, set by the embedder through
//! [`set_vars`] before each call (there is no process environment there).

#[cfg(feature = "native")]
pub use std::env::{current_exe, var, var_os};

/// The running executable. The simulated machines of the WebAssembly build
/// run `muster` from `PATH`, so that is the command they register (for
/// example as the built-in MCP server).
#[cfg(not(feature = "native"))]
pub fn current_exe() -> std::io::Result<std::path::PathBuf> {
    Ok(std::path::PathBuf::from("muster"))
}

#[cfg(not(feature = "native"))]
mod memory {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::env::VarError;
    use std::ffi::OsString;

    thread_local! {
        static VARS: RefCell<BTreeMap<String, String>> = const { RefCell::new(BTreeMap::new()) };
    }

    pub fn var<K: AsRef<std::ffi::OsStr>>(key: K) -> Result<String, VarError> {
        let key = key.as_ref().to_string_lossy();
        VARS.with(|v| v.borrow().get(key.as_ref()).cloned())
            .ok_or(VarError::NotPresent)
    }

    pub fn var_os<K: AsRef<std::ffi::OsStr>>(key: K) -> Option<OsString> {
        var(key).ok().map(OsString::from)
    }

    /// Replaces the whole environment.
    pub fn set_vars(vars: impl IntoIterator<Item = (String, String)>) {
        VARS.with(|v| *v.borrow_mut() = vars.into_iter().collect());
    }
}

#[cfg(not(feature = "native"))]
pub use memory::{set_vars, var, var_os};
