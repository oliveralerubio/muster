//! Stand-ins for the network transports when the `native` feature is off
//! (the WebAssembly build). A machine there has no Cloud link and no hub,
//! exactly like a native machine that never ran `muster cloud link` or
//! `muster hub start`: every `load` answers "none", so the code that would
//! talk to the network is never reached. The link types are uninhabited, so
//! the compiler proves it.

/// A value that cannot exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Never {}
