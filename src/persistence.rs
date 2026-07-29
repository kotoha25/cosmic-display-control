// SPDX-License-Identifier: MPL-2.0

//! Versioned, atomic persistence for confirmed and rollback configurations.
// This module is an internal package boundary; callers receive the stable
// StoreError enum rather than relying on per-method prose.
#![allow(clippy::missing_errors_doc)]

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::domain::{
    DisplayConfiguration, HardwareIdentity, ObservedSnapshot, OutputConfiguration, OutputId,
};

const SCHEMA_VERSION: u16 = 1;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("failed to access display state at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("display state is corrupt: {0}")]
    Corrupt(String),
    #[error("display state task failed")]
    TaskFailed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryState {
    pub last_confirmed: Option<StoredConfiguration>,
    pub pending_rollback: Option<StoredConfiguration>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredOutput {
    pub identity: HardwareIdentity,
    pub configuration: OutputConfiguration,
    pub mirror_connector: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredConfiguration {
    pub outputs: Vec<StoredOutput>,
    pub primary_connector: Option<String>,
}

impl StoredConfiguration {
    #[must_use]
    pub fn capture(snapshot: &ObservedSnapshot, configuration: &DisplayConfiguration) -> Self {
        let outputs = configuration
            .outputs
            .iter()
            .filter_map(|(&id, configured)| {
                let observed = snapshot.outputs.get(&id)?;
                let mirror_connector = configured.mirror_of.and_then(|source| {
                    snapshot
                        .outputs
                        .get(&source)
                        .map(|output| output.identity.connector.clone())
                });
                let mut configuration = configured.clone();
                configuration.mirror_of = None;
                Some(StoredOutput {
                    identity: observed.identity.clone(),
                    configuration,
                    mirror_connector,
                })
            })
            .collect();
        let primary_connector = configuration.xwayland_primary.and_then(|id| {
            snapshot
                .outputs
                .get(&id)
                .map(|output| output.identity.connector.clone())
        });
        Self {
            outputs,
            primary_connector,
        }
    }

    #[must_use]
    pub fn resolve(&self, snapshot: &ObservedSnapshot) -> Option<DisplayConfiguration> {
        let mut resolved = DisplayConfiguration::from_snapshot(snapshot);
        let mut connector_to_id = std::collections::BTreeMap::new();
        for (&id, output) in &snapshot.outputs {
            connector_to_id.insert(output.identity.connector.as_str(), id);
        }
        let mut matched = 0;
        for stored in &self.outputs {
            let id = match_identity(&stored.identity, snapshot)?;
            let mut configuration = stored.configuration.clone();
            configuration.mirror_of = stored
                .mirror_connector
                .as_deref()
                .and_then(|connector| connector_to_id.get(connector).copied());
            resolved.outputs.insert(id, configuration);
            matched += 1;
        }
        if matched == 0 {
            return None;
        }
        resolved.xwayland_primary = self
            .primary_connector
            .as_deref()
            .and_then(|connector| connector_to_id.get(connector).copied());
        Some(resolved)
    }
}

fn match_identity(identity: &HardwareIdentity, snapshot: &ObservedSnapshot) -> Option<OutputId> {
    if let Some(serial) = identity.serial.as_deref()
        && let Some((&id, _)) = snapshot.outputs.iter().find(|(_, output)| {
            output.identity.serial.as_deref() == Some(serial)
                && output.identity.make == identity.make
                && output.identity.model == identity.model
        })
    {
        return Some(id);
    }
    snapshot.outputs.iter().find_map(|(&id, output)| {
        (output.identity.connector == identity.connector
            && output.identity.make == identity.make
            && output.identity.model == identity.model)
            .then_some(id)
    })
}

#[async_trait]
pub trait ConfigurationStore: Send + Sync {
    async fn load(&self) -> Result<RecoveryState, StoreError>;
    async fn save(&self, state: RecoveryState) -> Result<(), StoreError>;
}

#[derive(Debug, Clone)]
pub struct FileConfigurationStore {
    path: PathBuf,
}

impl FileConfigurationStore {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn for_current_user() -> Result<Self, StoreError> {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|home| home.join(".local/state"))
            })
            .ok_or_else(|| StoreError::Corrupt("XDG_STATE_HOME and HOME are unavailable".into()))?;
        Ok(Self::new(
            base.join("cosmic-display-control/display-state.ron"),
        ))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    version: u16,
    #[serde(default)]
    last_confirmed: Option<StoredConfiguration>,
    #[serde(default)]
    pending_rollback: Option<StoredConfiguration>,
}

#[async_trait]
impl ConfigurationStore for FileConfigurationStore {
    async fn load(&self) -> Result<RecoveryState, StoreError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || load_sync(&path))
            .await
            .map_err(|_| StoreError::TaskFailed)?
    }

    async fn save(&self, state: RecoveryState) -> Result<(), StoreError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || save_sync(&path, &state))
            .await
            .map_err(|_| StoreError::TaskFailed)?
    }
}

fn load_sync(path: &Path) -> Result<RecoveryState, StoreError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RecoveryState::default());
        }
        Err(source) => {
            return Err(StoreError::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(RecoveryState::default());
    }
    let envelope: Envelope = match ron::de::from_bytes(&bytes) {
        Ok(envelope) => envelope,
        Err(error) => {
            let quarantine = path.with_extension("ron.corrupt");
            let _ = std::fs::rename(path, &quarantine);
            return Err(StoreError::Corrupt(error.to_string()));
        }
    };
    match envelope.version {
        0 => Ok(RecoveryState::default()),
        SCHEMA_VERSION => Ok(RecoveryState {
            last_confirmed: envelope.last_confirmed,
            pending_rollback: envelope.pending_rollback,
        }),
        version => Err(StoreError::Corrupt(format!(
            "unsupported schema version {version}"
        ))),
    }
}

fn save_sync(path: &Path, state: &RecoveryState) -> Result<(), StoreError> {
    let parent = path
        .parent()
        .ok_or_else(|| StoreError::Corrupt("state path has no parent".into()))?;
    std::fs::create_dir_all(parent).map_err(|source| StoreError::Io {
        path: parent.to_owned(),
        source,
    })?;
    let envelope = Envelope {
        version: SCHEMA_VERSION,
        last_confirmed: state.last_confirmed.clone(),
        pending_rollback: state.pending_rollback.clone(),
    };
    let bytes = ron::ser::to_string_pretty(&envelope, ron::ser::PrettyConfig::default())
        .map_err(|error| StoreError::Corrupt(error.to_string()))?;
    let temporary = path.with_extension(format!("ron.tmp-{}", std::process::id()));
    std::fs::write(&temporary, bytes).map_err(|source| StoreError::Io {
        path: temporary.clone(),
        source,
    })?;
    std::fs::rename(&temporary, path).map_err(|source| StoreError::Io {
        path: path.to_owned(),
        source,
    })
}

#[derive(Default)]
pub struct MemoryConfigurationStore {
    state: tokio::sync::Mutex<RecoveryState>,
}

#[async_trait]
impl ConfigurationStore for MemoryConfigurationStore {
    async fn load(&self) -> Result<RecoveryState, StoreError> {
        Ok(self.state.lock().await.clone())
    }

    async fn save(&self, state: RecoveryState) -> Result<(), StoreError> {
        *self.state.lock().await = state;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::DisplayConfiguration;
    use crate::test_support::snapshot;

    fn temporary_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "cosmic-display-control-{name}-{}-{}.ron",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ))
    }

    #[tokio::test]
    async fn empty_version_zero_migrates_to_default() {
        let path = temporary_path("v0");
        std::fs::write(&path, "(version:0)").unwrap();
        let store = FileConfigurationStore::new(path.clone());
        assert_eq!(store.load().await.unwrap(), RecoveryState::default());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn version_one_round_trips_stable_identity() {
        let path = temporary_path("roundtrip");
        let snapshot = snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let expected = RecoveryState {
            last_confirmed: Some(StoredConfiguration::capture(&snapshot, &configuration)),
            pending_rollback: None,
        };
        let store = FileConfigurationStore::new(path.clone());
        store.save(expected.clone()).await.unwrap();
        assert_eq!(store.load().await.unwrap(), expected);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn corrupt_state_is_quarantined() {
        let path = temporary_path("corrupt");
        std::fs::write(&path, "not ron").unwrap();
        let store = FileConfigurationStore::new(path.clone());
        assert!(matches!(store.load().await, Err(StoreError::Corrupt(_))));
        assert!(path.with_extension("ron.corrupt").exists());
        let _ = std::fs::remove_file(path.with_extension("ron.corrupt"));
    }
}
