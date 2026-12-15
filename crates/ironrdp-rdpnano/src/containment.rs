//! Containment switches delivered in the `RdnanoBrsJson` orchestration property.
//!
//! The property is a JSON object with an `OverrideContainment` and an `OriginalContainment` object, each mapping a
//! switch name to a boolean.
//! The caller parses the JSON and records the entries here; this module applies the lookup rule.
//! See [`PROTOCOL.md`] for the format.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#containment-switches

use alloc::collections::BTreeMap;
use alloc::string::String;

/// Resolved containment switches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainmentSwitches {
    overrides: BTreeMap<String, bool>,
    original: BTreeMap<String, bool>,
}

impl ContainmentSwitches {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records an entry of the `OverrideContainment` object.
    pub fn set_override(&mut self, name: String, enabled: bool) {
        self.overrides.insert(name, enabled);
    }

    /// Records an entry of the `OriginalContainment` object.
    pub fn set_original(&mut self, name: String, enabled: bool) {
        self.original.insert(name, enabled);
    }

    /// Whether a switch is on: the override entry, else the original entry, else on.
    pub fn is_enabled(&self, name: &str) -> bool {
        self.overrides
            .get(name)
            .or_else(|| self.original.get(name))
            .copied()
            .unwrap_or(true)
    }
}
