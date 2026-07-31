// SPDX-License-Identifier: MPL-2.0

//! Pure profile capture, matching, and non-destructive adaptation.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::domain::{
    DisplayConfiguration, HardwareIdentity, ModeId, ObservedOutput, ObservedSnapshot,
    OutputConfiguration, OutputId, OutputKind, PixelSize, Point, Scale, Transform, validate,
};

pub const MIN_OUTPUT_MATCH_SCORE: u16 = 60;
pub const UNIQUE_MATCH_MARGIN: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProfileId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DisplayRoleId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProfileKind {
    Manual,
    Learned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AutomationAction {
    ApplyAutomatically,
    Ask,
    DoNothing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AutomationTrigger {
    StableStartup,
    Connected,
    Disconnected,
    DockConnected,
    DockDisconnected,
    AnyTopologyChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModeSignature {
    pub size: PixelSize,
    pub refresh_millihz: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileOutputConfiguration {
    pub enabled: bool,
    pub mode: Option<ModeSignature>,
    pub position: Point,
    pub scale: Scale,
    pub transform: Transform,
    pub mirror_role: Option<DisplayRoleId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayRole {
    pub id: DisplayRoleId,
    pub label: String,
    pub identity: HardwareIdentity,
    pub kind: OutputKind,
    pub configuration: ProfileOutputConfiguration,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayProfile {
    pub id: ProfileId,
    pub name: String,
    pub kind: ProfileKind,
    pub outputs: Vec<DisplayRole>,
    pub primary_role: Option<DisplayRoleId>,
    pub action: AutomationAction,
    pub triggers: BTreeSet<AutomationTrigger>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchConfidence {
    Exact,
    Adaptable,
    Ambiguous,
    Insufficient,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchReason {
    pub role: DisplayRoleId,
    pub output: OutputId,
    pub score: u16,
    pub evidence: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileAdaptation {
    MissingOutput(DisplayRoleId),
    ExtraOutput(OutputId),
    ModeChanged {
        role: DisplayRoleId,
        requested: ModeSignature,
        selected: Option<ModeSignature>,
    },
    MirrorRemoved(DisplayRoleId),
    PrimaryChanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileMatch {
    pub profile_id: ProfileId,
    pub confidence: MatchConfidence,
    pub score: u32,
    pub assignments: BTreeMap<DisplayRoleId, OutputId>,
    pub reasons: Vec<MatchReason>,
    pub adaptations: Vec<ProfileAdaptation>,
    pub candidate: Option<DisplayConfiguration>,
    pub validation: Vec<crate::domain::ValidationIssue>,
    action: AutomationAction,
}

impl ProfileMatch {
    #[must_use]
    pub fn can_apply_automatically(&self) -> bool {
        self.action == AutomationAction::ApplyAutomatically
            && self.confidence == MatchConfidence::Exact
            && self.adaptations.is_empty()
            && self.validation.is_empty()
            && self.candidate.is_some()
    }
}

#[must_use]
pub fn capture_profile(
    id: u64,
    name: impl Into<String>,
    kind: ProfileKind,
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    action: AutomationAction,
) -> DisplayProfile {
    let id_mapping: BTreeMap<_, _> = snapshot
        .outputs
        .keys()
        .enumerate()
        .map(|(index, output)| (*output, DisplayRoleId(index as u64 + 1)))
        .collect();
    let outputs = snapshot
        .outputs
        .iter()
        .filter_map(|(&output_id, observed)| {
            let configured = configuration.outputs.get(&output_id)?;
            let mode = configured.mode.and_then(|mode_id| {
                observed
                    .modes
                    .iter()
                    .find(|mode| mode.id == mode_id)
                    .map(|mode| ModeSignature {
                        size: mode.size,
                        refresh_millihz: mode.refresh_millihz,
                    })
            });
            Some(DisplayRole {
                id: id_mapping[&output_id],
                label: observed.display_name.clone(),
                identity: observed.identity.clone(),
                kind: observed.kind,
                configuration: ProfileOutputConfiguration {
                    enabled: configured.enabled,
                    mode,
                    position: configured.position,
                    scale: configured.scale,
                    transform: configured.transform,
                    mirror_role: configured
                        .mirror_of
                        .and_then(|source| id_mapping.get(&source).copied()),
                },
            })
        })
        .collect();
    DisplayProfile {
        id: ProfileId(id),
        name: name.into(),
        kind,
        outputs,
        primary_role: configuration
            .xwayland_primary
            .and_then(|primary| id_mapping.get(&primary).copied()),
        action,
        triggers: BTreeSet::from([AutomationTrigger::AnyTopologyChange]),
    }
}

#[derive(Clone)]
struct PairScore {
    role: DisplayRoleId,
    output: OutputId,
    score: u16,
    evidence: Vec<&'static str>,
}

fn score_pair(role: &DisplayRole, output: &ObservedOutput) -> Option<PairScore> {
    let expected = &role.identity;
    let actual = &output.identity;
    if expected
        .edid_hash
        .as_ref()
        .zip(actual.edid_hash.as_ref())
        .is_some_and(|(left, right)| left != right)
        || expected
            .serial
            .as_ref()
            .zip(actual.serial.as_ref())
            .is_some_and(|(left, right)| {
                left != right && expected.make == actual.make && expected.model == actual.model
            })
        || (matches!(role.kind, OutputKind::Internal | OutputKind::External)
            && matches!(output.kind, OutputKind::Internal | OutputKind::External)
            && role.kind != output.kind)
    {
        return None;
    }

    let mut score = 0;
    let mut evidence = Vec::new();
    if same_nonempty(expected.edid_hash.as_deref(), actual.edid_hash.as_deref()) {
        score += 100;
        evidence.push("edid");
    }
    if same_nonempty(expected.serial.as_deref(), actual.serial.as_deref())
        && same_nonempty(expected.make.as_deref(), actual.make.as_deref())
        && same_nonempty(expected.model.as_deref(), actual.model.as_deref())
    {
        score += 80;
        evidence.push("make-model-serial");
    }
    if same_nonempty(expected.make.as_deref(), actual.make.as_deref())
        && same_nonempty(expected.model.as_deref(), actual.model.as_deref())
    {
        score += 40;
        evidence.push("make-model");
    }
    if !expected.connector.is_empty() && expected.connector == actual.connector {
        score += 25;
        evidence.push("connector");
    }
    if same_nonempty(expected.drm_path.as_deref(), actual.drm_path.as_deref()) {
        score += 20;
        evidence.push("drm-path");
    }
    if same_nonempty(expected.dock_id.as_deref(), actual.dock_id.as_deref()) {
        score += 15;
        evidence.push("dock");
    }
    if expected.physical_size_mm.is_some() && expected.physical_size_mm == actual.physical_size_mm {
        score += 10;
        evidence.push("physical-size");
    }
    if role.kind == output.kind && role.kind != OutputKind::Unknown {
        score += 5;
        evidence.push("kind");
    }
    Some(PairScore {
        role: role.id,
        output: output.id,
        score,
        evidence,
    })
}

fn same_nonempty(left: Option<&str>, right: Option<&str>) -> bool {
    left.filter(|value| !value.is_empty())
        .zip(right.filter(|value| !value.is_empty()))
        .is_some_and(|(left, right)| left == right)
}

fn enumerate_assignments(
    candidates: &[Vec<PairScore>],
    index: usize,
    used: &mut BTreeSet<OutputId>,
    current: &mut Vec<PairScore>,
    results: &mut Vec<(u32, Vec<PairScore>)>,
) {
    if index == candidates.len() {
        results.push((
            current.iter().map(|pair| u32::from(pair.score)).sum(),
            current.clone(),
        ));
        return;
    }
    for pair in &candidates[index] {
        if used.insert(pair.output) {
            current.push(pair.clone());
            enumerate_assignments(candidates, index + 1, used, current, results);
            current.pop();
            used.remove(&pair.output);
        }
    }
}

#[must_use]
pub fn match_profile(profile: &DisplayProfile, snapshot: &ObservedSnapshot) -> ProfileMatch {
    let candidates: Vec<Vec<PairScore>> = profile
        .outputs
        .iter()
        .map(|role| {
            snapshot
                .outputs
                .values()
                .filter_map(|output| score_pair(role, output))
                .collect()
        })
        .collect();
    let mut results = Vec::new();
    if profile.outputs.len() <= 8 {
        enumerate_assignments(
            &candidates,
            0,
            &mut BTreeSet::new(),
            &mut Vec::new(),
            &mut results,
        );
    }
    results.sort_by(|left, right| {
        right.0.cmp(&left.0).then_with(|| {
            left.1
                .iter()
                .map(|pair| pair.output)
                .cmp(right.1.iter().map(|pair| pair.output))
        })
    });
    let Some((score, best)) = results.first().cloned() else {
        return ProfileMatch {
            profile_id: profile.id,
            confidence: MatchConfidence::Insufficient,
            score: 0,
            assignments: BTreeMap::new(),
            reasons: Vec::new(),
            adaptations: profile
                .outputs
                .iter()
                .map(|role| ProfileAdaptation::MissingOutput(role.id))
                .collect(),
            candidate: None,
            validation: Vec::new(),
            action: profile.action,
        };
    };
    let assignments: BTreeMap<_, _> = best.iter().map(|pair| (pair.role, pair.output)).collect();
    let mut adaptations = Vec::new();
    for role in &profile.outputs {
        if !assignments.contains_key(&role.id) {
            adaptations.push(ProfileAdaptation::MissingOutput(role.id));
        }
    }
    for &output in snapshot.outputs.keys() {
        if !assignments.values().any(|assigned| *assigned == output) {
            adaptations.push(ProfileAdaptation::ExtraOutput(output));
        }
    }
    let unique_margin = results
        .get(1)
        .map_or(u32::MAX, |second| score.saturating_sub(second.0));
    let every_role_confident = best.iter().all(|pair| pair.score >= MIN_OUTPUT_MATCH_SCORE);
    let complete =
        assignments.len() == profile.outputs.len() && assignments.len() == snapshot.outputs.len();
    let initially_ambiguous = !every_role_confident || unique_margin < UNIQUE_MATCH_MARGIN;
    let resolved = resolve_candidate(profile, snapshot, &assignments, &mut adaptations);
    let validation = validate(snapshot, &resolved);
    let candidate = validation.is_empty().then_some(resolved);
    let confidence = if initially_ambiguous {
        MatchConfidence::Ambiguous
    } else if complete && adaptations.is_empty() && candidate.is_some() {
        MatchConfidence::Exact
    } else if candidate.is_some() {
        MatchConfidence::Adaptable
    } else {
        MatchConfidence::Insufficient
    };
    ProfileMatch {
        profile_id: profile.id,
        confidence,
        score,
        assignments,
        reasons: best
            .into_iter()
            .map(|pair| MatchReason {
                role: pair.role,
                output: pair.output,
                score: pair.score,
                evidence: pair.evidence,
            })
            .collect(),
        adaptations,
        candidate,
        validation,
        action: profile.action,
    }
}

fn resolve_candidate(
    profile: &DisplayProfile,
    snapshot: &ObservedSnapshot,
    assignments: &BTreeMap<DisplayRoleId, OutputId>,
    adaptations: &mut Vec<ProfileAdaptation>,
) -> DisplayConfiguration {
    let mut candidate = DisplayConfiguration::from_snapshot(snapshot);
    for role in &profile.outputs {
        let Some(&output_id) = assignments.get(&role.id) else {
            continue;
        };
        let observed = &snapshot.outputs[&output_id];
        let requested_mode = role.configuration.mode;
        let mode = requested_mode.and_then(|signature| find_mode(observed, signature));
        let selected_mode = if role.configuration.enabled {
            mode.or(observed.current_mode).or_else(|| {
                observed
                    .modes
                    .iter()
                    .find(|mode| mode.preferred)
                    .or_else(|| observed.modes.first())
                    .map(|mode| mode.id)
            })
        } else {
            mode.or(observed.current_mode)
        };
        if let Some(requested) = requested_mode.filter(|_| mode.is_none()) {
            adaptations.push(ProfileAdaptation::ModeChanged {
                role: role.id,
                requested,
                selected: selected_mode.and_then(|id| {
                    observed
                        .modes
                        .iter()
                        .find(|mode| mode.id == id)
                        .map(|mode| ModeSignature {
                            size: mode.size,
                            refresh_millihz: mode.refresh_millihz,
                        })
                }),
            });
        }
        candidate.outputs.insert(
            output_id,
            OutputConfiguration {
                enabled: role.configuration.enabled,
                mode: selected_mode,
                position: role.configuration.position,
                scale: role.configuration.scale,
                transform: role.configuration.transform,
                mirror_of: role
                    .configuration
                    .mirror_role
                    .and_then(|source| assignments.get(&source).copied()),
            },
        );
        if role.configuration.mirror_role.is_some()
            && candidate.outputs[&output_id].mirror_of.is_none()
        {
            adaptations.push(ProfileAdaptation::MirrorRemoved(role.id));
        }
    }
    candidate.xwayland_primary = profile
        .primary_role
        .and_then(|role| assignments.get(&role).copied())
        .filter(|id| {
            candidate
                .outputs
                .get(id)
                .is_some_and(|output| output.enabled)
        })
        .or_else(|| {
            adaptations.push(ProfileAdaptation::PrimaryChanged);
            candidate
                .xwayland_primary
                .filter(|id| {
                    candidate
                        .outputs
                        .get(id)
                        .is_some_and(|output| output.enabled)
                })
                .or_else(|| {
                    candidate
                        .outputs
                        .iter()
                        .find_map(|(&id, output)| output.enabled.then_some(id))
                })
        });
    candidate
}

fn find_mode(output: &ObservedOutput, signature: ModeSignature) -> Option<ModeId> {
    output
        .modes
        .iter()
        .find(|mode| {
            mode.size == signature.size && mode.refresh_millihz == signature.refresh_millihz
        })
        .map(|mode| mode.id)
}
