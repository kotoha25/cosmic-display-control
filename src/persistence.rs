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
use crate::profile::{
    AutomationAction, AutomationTrigger, DisplayProfile, ModeSignature, ProfileId,
};

const SCHEMA_VERSION: u16 = 2;
const PROFILE_EXPORT_VERSION: u16 = 1;
const PROFILE_EXPORT_FORMAT: &str = "cosmic-display-control-profile";
pub const HISTORY_LIMIT: usize = 10;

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
    #[error("unsupported schema version {0}")]
    UnsupportedVersion(u16),
    #[error("another display configuration operation is active")]
    OperationBusy,
    #[error("display state task failed")]
    TaskFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilePreferences {
    pub learn_confirmed_configurations: bool,
    pub topology_debounce_ms: u64,
}

impl Default for ProfilePreferences {
    fn default() -> Self {
        Self {
            learn_confirmed_configurations: true,
            topology_debounce_ms: 1_500,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryState {
    pub last_confirmed: Option<StoredConfiguration>,
    pub pending_rollback: Option<StoredConfiguration>,
    pub profiles: Vec<DisplayProfile>,
    pub history: Vec<StoredConfiguration>,
    pub preferences: ProfilePreferences,
    pub next_profile_id: u64,
}

impl Default for RecoveryState {
    fn default() -> Self {
        Self {
            last_confirmed: None,
            pending_rollback: None,
            profiles: Vec::new(),
            history: Vec::new(),
            preferences: ProfilePreferences::default(),
            next_profile_id: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredOutput {
    pub identity: HardwareIdentity,
    pub configuration: OutputConfiguration,
    pub mirror_connector: Option<String>,
    #[serde(default)]
    pub mode_signature: Option<ModeSignature>,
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
                let mode_signature = configured.mode.and_then(|mode_id| {
                    observed
                        .modes
                        .iter()
                        .find(|mode| mode.id == mode_id)
                        .map(|mode| ModeSignature {
                            size: mode.size,
                            refresh_millihz: mode.refresh_millihz,
                        })
                });
                Some(StoredOutput {
                    identity: observed.identity.clone(),
                    configuration,
                    mirror_connector,
                    mode_signature,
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
            if let Some(signature) = stored.mode_signature {
                configuration.mode = snapshot.outputs.get(&id).and_then(|output| {
                    output
                        .modes
                        .iter()
                        .find(|mode| {
                            mode.size == signature.size
                                && mode.refresh_millihz == signature.refresh_millihz
                        })
                        .map(|mode| mode.id)
                });
            }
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

    async fn acquire_operation(&self) -> Result<Box<dyn OperationLease>, StoreError> {
        Ok(Box::new(NoopOperationLease))
    }
}

pub trait OperationLease: Send {}

struct NoopOperationLease;

impl OperationLease for NoopOperationLease {}

struct FileOperationLease {
    _file: std::fs::File,
}

impl OperationLease for FileOperationLease {}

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
    #[serde(default)]
    profiles: Vec<DisplayProfile>,
    #[serde(default)]
    history: Vec<StoredConfiguration>,
    #[serde(default)]
    preferences: ProfilePreferences,
    #[serde(default = "default_next_profile_id")]
    next_profile_id: u64,
}

const fn default_next_profile_id() -> u64 {
    1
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

    async fn acquire_operation(&self) -> Result<Box<dyn OperationLease>, StoreError> {
        let path = self.path.with_extension("operation.lock");
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|source| StoreError::Io {
                    path: parent.to_owned(),
                    source,
                })?;
            }
            let file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&path)
                .map_err(|source| StoreError::Io {
                    path: path.clone(),
                    source,
                })?;
            rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
                .map_err(|_| StoreError::OperationBusy)?;
            Ok::<Box<dyn OperationLease>, StoreError>(Box::new(FileOperationLease { _file: file }))
        })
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
        1 | SCHEMA_VERSION => Ok(RecoveryState {
            last_confirmed: envelope.last_confirmed,
            pending_rollback: envelope.pending_rollback,
            profiles: envelope.profiles,
            history: envelope.history.into_iter().take(HISTORY_LIMIT).collect(),
            preferences: envelope.preferences,
            next_profile_id: envelope.next_profile_id.max(1),
        }),
        version => Err(StoreError::UnsupportedVersion(version)),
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
        profiles: state.profiles.clone(),
        history: state.history.clone(),
        preferences: state.preferences.clone(),
        next_profile_id: state.next_profile_id,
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

pub fn push_history(state: &mut RecoveryState, configuration: StoredConfiguration) {
    if state.history.first() == Some(&configuration) {
        return;
    }
    state.history.insert(0, configuration);
    state.history.truncate(HISTORY_LIMIT);
}

#[derive(Serialize)]
struct ProfileExportRef<'a> {
    format: &'static str,
    version: u16,
    profile: &'a DisplayProfile,
}

#[derive(Deserialize)]
struct ProfileExport {
    format: String,
    #[serde(rename = "version")]
    _version: u16,
    profile: DisplayProfile,
}

pub fn export_profile_json(profile: &DisplayProfile) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec_pretty(&ProfileExportRef {
        format: PROFILE_EXPORT_FORMAT,
        version: PROFILE_EXPORT_VERSION,
        profile,
    })
    .map_err(|error| StoreError::Corrupt(error.to_string()))
}

pub fn import_profile_json(
    bytes: &[u8],
    new_id: u64,
    existing_names: &[String],
) -> Result<DisplayProfile, StoreError> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|error| StoreError::Corrupt(error.to_string()))?;
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| StoreError::Corrupt("profile export has no version".into()))?;
    let version = u16::try_from(version)
        .map_err(|_| StoreError::Corrupt("profile export version is out of range".into()))?;
    if version != PROFILE_EXPORT_VERSION {
        return Err(StoreError::UnsupportedVersion(version));
    }
    let mut envelope: ProfileExport =
        serde_json::from_value(value).map_err(|error| StoreError::Corrupt(error.to_string()))?;
    if envelope.format != PROFILE_EXPORT_FORMAT {
        return Err(StoreError::Corrupt(
            "unexpected profile export format".into(),
        ));
    }
    envelope.profile.id = ProfileId(new_id);
    envelope.profile.action = AutomationAction::Ask;
    envelope.profile.triggers =
        std::collections::BTreeSet::from([AutomationTrigger::AnyTopologyChange]);
    let original_name = envelope.profile.name.clone();
    let mut suffix = 1;
    while existing_names.contains(&envelope.profile.name) {
        suffix += 1;
        envelope.profile.name = format!("{original_name} (imported {suffix})");
    }
    Ok(envelope.profile)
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
    async fn version_two_round_trips_stable_identity() {
        let path = temporary_path("roundtrip");
        let snapshot = snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let expected = RecoveryState {
            last_confirmed: Some(StoredConfiguration::capture(&snapshot, &configuration)),
            pending_rollback: None,
            ..RecoveryState::default()
        };
        let store = FileConfigurationStore::new(path.clone());
        store.save(expected.clone()).await.unwrap();
        assert_eq!(store.load().await.unwrap(), expected);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn version_one_migrates_to_version_two_defaults() {
        let path = temporary_path("v1");
        let snapshot = snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let expected = RecoveryState {
            last_confirmed: Some(StoredConfiguration::capture(&snapshot, &configuration)),
            ..RecoveryState::default()
        };
        let store = FileConfigurationStore::new(path.clone());
        store.save(expected.clone()).await.unwrap();
        let current = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, current.replacen("version: 2", "version: 1", 1)).unwrap();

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
