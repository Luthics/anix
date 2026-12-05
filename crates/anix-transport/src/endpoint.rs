//! Opaque transport endpoint addresses (`scheme://target` or bare legacy path).

use alloc::string::String;
use core::fmt;

use serde::{Deserialize, Serialize};

/// Opaque address identifying a mailbox or peer across arbitrary transports.
///
/// Examples:
/// - `maildir:///var/run/anix/worker.inbox` (or legacy bare path `/var/run/anix/worker.inbox`)
/// - `serial://com1` / `uart://0`
/// - `postmessage://workspace` / `broadcast://anix-mesh`
/// - `mqtt://anix/agents/esp32-1`
/// - `mem://worker-1`
/// - `evm://0x1234...`
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Endpoint(pub String);

impl Endpoint {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Return the URI scheme if present (e.g. `"maildir"`, `"serial"`, `"mem"`).
    pub fn scheme(&self) -> Option<&str> {
        self.0.split_once("://").map(|(scheme, _)| scheme)
    }

    /// Return the target portion after `scheme://`, or the full raw string for bare legacy paths.
    pub fn target(&self) -> &str {
        self.0
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(&self.0)
    }
}

impl From<&str> for Endpoint {
    fn from(value: &str) -> Self {
        Self(value.into())
    }
}

impl From<String> for Endpoint {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
