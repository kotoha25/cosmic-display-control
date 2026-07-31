// SPDX-License-Identifier: MPL-2.0

//! Deterministic topology stabilization for profile automation.

use std::collections::BTreeSet;

use crate::domain::{ObservedSnapshot, OutputKind};
use crate::profile::ModeSignature;

pub const MIN_DEBOUNCE_MS: u64 = 250;
pub const MAX_DEBOUNCE_MS: u64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopologyEvent {
    StableStartup,
    Connected,
    Disconnected,
    DockConnected,
    DockDisconnected,
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct OutputTopology {
    connector: String,
    edid_hash: Option<String>,
    make: Option<String>,
    model: Option<String>,
    serial: Option<String>,
    drm_path: Option<String>,
    dock_id: Option<String>,
    kind: u8,
    enabled: bool,
    modes: Vec<ModeSignature>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TopologyFingerprint {
    outputs: BTreeSet<OutputTopology>,
}

impl TopologyFingerprint {
    fn capture(snapshot: &ObservedSnapshot) -> Self {
        Self {
            outputs: snapshot
                .outputs
                .values()
                .map(|output| OutputTopology {
                    connector: output.identity.connector.clone(),
                    edid_hash: output.identity.edid_hash.clone(),
                    make: output.identity.make.clone(),
                    model: output.identity.model.clone(),
                    serial: output.identity.serial.clone(),
                    drm_path: output.identity.drm_path.clone(),
                    dock_id: output.identity.dock_id.clone(),
                    kind: match output.kind {
                        OutputKind::Internal => 0,
                        OutputKind::External => 1,
                        OutputKind::Unknown => 2,
                    },
                    enabled: output.enabled,
                    modes: output
                        .modes
                        .iter()
                        .map(|mode| ModeSignature {
                            size: mode.size,
                            refresh_millihz: mode.refresh_millihz,
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    fn docks(&self) -> BTreeSet<&str> {
        self.outputs
            .iter()
            .filter_map(|output| output.dock_id.as_deref())
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct TopologyDebouncer {
    debounce_ms: u64,
    pending: Option<(TopologyFingerprint, u64)>,
    stable: Option<TopologyFingerprint>,
}

impl TopologyDebouncer {
    #[must_use]
    pub fn new(debounce_ms: u64) -> Self {
        Self {
            debounce_ms: debounce_ms.clamp(MIN_DEBOUNCE_MS, MAX_DEBOUNCE_MS),
            pending: None,
            stable: None,
        }
    }

    #[must_use]
    pub fn observe(&mut self, snapshot: &ObservedSnapshot, now_ms: u64) -> Option<TopologyEvent> {
        let fingerprint = TopologyFingerprint::capture(snapshot);
        if self.stable.as_ref() == Some(&fingerprint) {
            self.pending = None;
            return None;
        }
        match &self.pending {
            Some((pending, _)) if pending == &fingerprint => {}
            _ => {
                self.pending = Some((fingerprint, now_ms));
                return None;
            }
        }
        let (pending, since) = self.pending.as_ref()?;
        if now_ms.saturating_sub(*since) < self.debounce_ms {
            return None;
        }
        let event = self
            .stable
            .as_ref()
            .map_or(TopologyEvent::StableStartup, |stable| {
                classify_change(stable, pending)
            });
        self.stable = Some(pending.clone());
        self.pending = None;
        Some(event)
    }

    /// Accepts a service-confirmed configuration without turning it into a
    /// subsequent topology automation event.
    pub(crate) fn accept_confirmed(&mut self, snapshot: &ObservedSnapshot) {
        self.stable = Some(TopologyFingerprint::capture(snapshot));
        self.pending = None;
    }
}

fn classify_change(previous: &TopologyFingerprint, current: &TopologyFingerprint) -> TopologyEvent {
    let previous_docks = previous.docks();
    let current_docks = current.docks();
    if current_docks.difference(&previous_docks).next().is_some() {
        TopologyEvent::DockConnected
    } else if previous_docks.difference(&current_docks).next().is_some() {
        TopologyEvent::DockDisconnected
    } else if current.outputs.len() > previous.outputs.len() {
        TopologyEvent::Connected
    } else if current.outputs.len() < previous.outputs.len() {
        TopologyEvent::Disconnected
    } else {
        TopologyEvent::Changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::OutputId;

    #[test]
    fn accepted_configuration_clears_pending_change_but_preserves_future_hotplug() {
        let initial = crate::test_support::snapshot(2);
        let mut disabled = initial.clone();
        disabled.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;
        let connected = crate::test_support::snapshot(3);
        let mut debouncer = TopologyDebouncer::new(1_500);

        debouncer.accept_confirmed(&initial);
        assert_eq!(debouncer.observe(&disabled, 100), None);
        debouncer.accept_confirmed(&disabled);
        assert_eq!(debouncer.observe(&disabled, 2_000), None);

        assert_eq!(debouncer.observe(&connected, 2_100), None);
        assert_eq!(
            debouncer.observe(&connected, 3_600),
            Some(TopologyEvent::Connected)
        );
    }
}
