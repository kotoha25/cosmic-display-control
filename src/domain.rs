// SPDX-License-Identifier: MPL-2.0

//! Display-domain types and pure configuration rules.
#![allow(clippy::missing_errors_doc)]

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct OutputId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ModeId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SnapshotGeneration(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TransactionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PixelSize {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Scale(u16);

impl Scale {
    pub const ONE: Self = Self(1_000);

    pub fn new(thousandths: u16) -> Result<Self, ValidationIssue> {
        if (500..=4_000).contains(&thousandths) {
            Ok(Self(thousandths))
        } else {
            Err(ValidationIssue::InvalidScale(thousandths))
        }
    }

    #[must_use]
    pub const fn thousandths(self) -> u16 {
        self.0
    }

    #[must_use]
    pub fn as_f64(self) -> f64 {
        f64::from(self.0) / 1_000.0
    }
}

impl Default for Scale {
    fn default() -> Self {
        Self::ONE
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Transform {
    #[default]
    Normal,
    Rotate90,
    Rotate180,
    Rotate270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

impl Transform {
    #[must_use]
    pub const fn swaps_dimensions(self) -> bool {
        matches!(
            self,
            Self::Rotate90 | Self::Rotate270 | Self::Flipped90 | Self::Flipped270
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputKind {
    Internal,
    External,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareIdentity {
    pub connector: String,
    pub make: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    #[serde(default)]
    pub edid_hash: Option<String>,
    #[serde(default)]
    pub physical_size_mm: Option<PixelSize>,
    #[serde(default)]
    pub drm_path: Option<String>,
    #[serde(default)]
    pub dock_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayMode {
    pub id: ModeId,
    pub size: PixelSize,
    pub refresh_millihz: u32,
    pub preferred: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Capability<T = ()> {
    Unknown,
    Supported(T),
    Unsupported(&'static str),
    Unavailable(&'static str),
    Degraded(T, &'static str),
}

impl<T> Capability<T> {
    #[must_use]
    pub const fn is_supported(&self) -> bool {
        matches!(self, Self::Supported(_) | Self::Degraded(_, _))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputCapabilities {
    pub configuration: Capability,
    pub fractional_scale: Capability,
    pub explicit_mirroring: Capability,
}

impl Default for OutputCapabilities {
    fn default() -> Self {
        Self {
            configuration: Capability::Unknown,
            fractional_scale: Capability::Unknown,
            explicit_mirroring: Capability::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalCapabilities {
    pub output_management: Capability,
    pub test_configuration: Capability,
    pub explicit_mirroring: Capability,
    pub xwayland_primary: Capability,
    pub identification_overlay: Capability,
}

impl Default for GlobalCapabilities {
    fn default() -> Self {
        Self {
            output_management: Capability::Unknown,
            test_configuration: Capability::Unknown,
            explicit_mirroring: Capability::Unknown,
            xwayland_primary: Capability::Unknown,
            identification_overlay: Capability::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedOutput {
    pub id: OutputId,
    pub identity: HardwareIdentity,
    pub display_name: String,
    pub kind: OutputKind,
    pub kind_is_inferred: bool,
    pub modes: Vec<DisplayMode>,
    pub enabled: bool,
    pub current_mode: Option<ModeId>,
    pub position: Point,
    pub scale: Scale,
    pub transform: Transform,
    pub mirroring: Option<OutputId>,
    pub is_xwayland_primary: bool,
    pub capabilities: OutputCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedSnapshot {
    pub generation: SnapshotGeneration,
    pub outputs: BTreeMap<OutputId, ObservedOutput>,
    pub capabilities: GlobalCapabilities,
}

/// Returns the stable, one-based number shown when identifying an output.
///
/// Numbers follow the snapshot's deterministic output order and therefore do
/// not change when disabled outputs are omitted from a particular view.
#[must_use]
pub fn display_number(snapshot: &ObservedSnapshot, id: OutputId) -> Option<usize> {
    snapshot
        .outputs
        .keys()
        .position(|candidate| *candidate == id)
        .map(|index| index + 1)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputConfiguration {
    pub enabled: bool,
    pub mode: Option<ModeId>,
    pub position: Point,
    pub scale: Scale,
    pub transform: Transform,
    pub mirror_of: Option<OutputId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayConfiguration {
    pub outputs: BTreeMap<OutputId, OutputConfiguration>,
    pub xwayland_primary: Option<OutputId>,
}

impl DisplayConfiguration {
    #[must_use]
    pub fn from_snapshot(snapshot: &ObservedSnapshot) -> Self {
        Self {
            outputs: snapshot
                .outputs
                .iter()
                .map(|(&id, output)| {
                    (
                        id,
                        OutputConfiguration {
                            enabled: output.enabled,
                            mode: output.current_mode,
                            position: output.position,
                            scale: output.scale,
                            transform: output.transform,
                            mirror_of: output.mirroring,
                        },
                    )
                })
                .collect(),
            xwayland_primary: snapshot
                .outputs
                .iter()
                .find_map(|(&id, output)| output.is_xwayland_primary.then_some(id)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigurationDraft {
    pub base_generation: SnapshotGeneration,
    pub configuration: DisplayConfiguration,
    pub is_stale: bool,
}

impl ConfigurationDraft {
    #[must_use]
    pub fn from_snapshot(snapshot: &ObservedSnapshot) -> Self {
        Self {
            base_generation: snapshot.generation,
            configuration: DisplayConfiguration::from_snapshot(snapshot),
            is_stale: false,
        }
    }
}

pub(crate) fn rebase_draft(
    local: &mut ConfigurationDraft,
    refreshed: &ConfigurationDraft,
    previous_snapshot: Option<&ObservedSnapshot>,
    current_snapshot: &ObservedSnapshot,
) {
    let Some(previous_snapshot) = previous_snapshot else {
        local.clone_from(refreshed);
        return;
    };
    let mut id_mapping = BTreeMap::new();
    for (&old_id, old_output) in &previous_snapshot.outputs {
        if let Some((&new_id, _)) = current_snapshot
            .outputs
            .iter()
            .find(|(_, new_output)| same_hardware(old_output, new_output))
        {
            id_mapping.insert(old_id, new_id);
        }
    }

    let mut merged_outputs = refreshed.configuration.outputs.clone();
    for (&old_id, configured) in &local.configuration.outputs {
        let Some(&new_id) = id_mapping.get(&old_id) else {
            continue;
        };
        let mut configured = configured.clone();
        configured.mirror_of = configured
            .mirror_of
            .and_then(|source| id_mapping.get(&source).copied());
        merged_outputs.insert(new_id, configured);
    }
    local.configuration.outputs = merged_outputs;
    local.configuration.xwayland_primary = local
        .configuration
        .xwayland_primary
        .and_then(|primary| id_mapping.get(&primary).copied())
        .or(refreshed.configuration.xwayland_primary);
    local.base_generation = refreshed.base_generation;
    local.is_stale |= refreshed.is_stale;
}

fn same_hardware(previous: &ObservedOutput, current: &ObservedOutput) -> bool {
    match (
        previous.identity.serial.as_deref(),
        current.identity.serial.as_deref(),
    ) {
        (Some(previous_serial), Some(current_serial)) => {
            previous_serial == current_serial
                && previous.identity.make == current.identity.make
                && previous.identity.model == current.identity.model
        }
        _ => {
            previous.identity.connector == current.identity.connector
                && previous.identity.make == current.identity.make
                && previous.identity.model == current.identity.model
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValidationIssue {
    #[error("at least one usable output must remain enabled")]
    NoActiveOutput,
    #[error("output {0:?} does not exist in the observed snapshot")]
    UnknownOutput(OutputId),
    #[error("enabled output {0:?} has no selected mode")]
    MissingMode(OutputId),
    #[error("mode {mode:?} is not available for output {output:?}")]
    UnsupportedMode { output: OutputId, mode: ModeId },
    #[error("scale {0} thousandths is outside the safe range")]
    InvalidScale(u16),
    #[error("primary output {0:?} is disabled or missing")]
    InvalidPrimary(OutputId),
    #[error("outputs {0:?} and {1:?} overlap")]
    Overlap(OutputId, OutputId),
    #[error("mirror output {output:?} has an invalid source {mirror_source:?}")]
    InvalidMirror {
        output: OutputId,
        mirror_source: OutputId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LogicalRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

struct NearestAttachment {
    distance_squared: i128,
    target: OutputId,
    side: usize,
    positions: Vec<(OutputId, Point)>,
}

impl LogicalRect {
    fn overlaps(self, other: Self) -> bool {
        self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top
    }

    fn overlaps_vertically(self, other: Self) -> bool {
        self.top < other.bottom && self.bottom > other.top
    }

    fn overlaps_horizontally(self, other: Self) -> bool {
        self.left < other.right && self.right > other.left
    }

    fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    fn center_x(self) -> i64 {
        i64::from(self.left) + i64::from(self.width()) / 2
    }

    fn center_y(self) -> i64 {
        i64::from(self.top) + i64::from(self.height()) / 2
    }

    fn shares_edge(self, other: Self) -> bool {
        ((self.right == other.left || other.right == self.left) && self.overlaps_vertically(other))
            || ((self.bottom == other.top || other.bottom == self.top)
                && self.overlaps_horizontally(other))
    }
}

fn logical_rect(
    observed: &ObservedOutput,
    configured: &OutputConfiguration,
) -> Option<LogicalRect> {
    let mode = observed
        .modes
        .iter()
        .find(|mode| Some(mode.id) == configured.mode)?;
    let (width, height) = if configured.transform.swaps_dimensions() {
        (mode.size.height, mode.size.width)
    } else {
        (mode.size.width, mode.size.height)
    };
    let divisor = i64::from(configured.scale.thousandths());
    let width = (i64::from(width) * 1_000 + divisor - 1) / divisor;
    let height = (i64::from(height) * 1_000 + divisor - 1) / divisor;
    Some(LogicalRect {
        left: configured.position.x,
        top: configured.position.y,
        right: configured
            .position
            .x
            .saturating_add(i32::try_from(width).unwrap_or(i32::MAX)),
        bottom: configured
            .position
            .y
            .saturating_add(i32::try_from(height).unwrap_or(i32::MAX)),
    })
}

#[must_use]
pub fn validate(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    let mut active = Vec::new();
    for (&id, configured) in &configuration.outputs {
        let Some(observed) = snapshot.outputs.get(&id) else {
            issues.push(ValidationIssue::UnknownOutput(id));
            continue;
        };
        if !configured.enabled {
            continue;
        }
        active.push(id);
        if let Some(source) = configured.mirror_of
            && (source == id
                || !configuration
                    .outputs
                    .get(&source)
                    .is_some_and(|source| source.enabled && source.mirror_of.is_none()))
        {
            issues.push(ValidationIssue::InvalidMirror {
                output: id,
                mirror_source: source,
            });
        }
        if configured.mode.is_none() && configured.mirror_of.is_none() {
            issues.push(ValidationIssue::MissingMode(id));
            continue;
        }
        if let Some(mode_id) = configured.mode
            && !observed.modes.iter().any(|mode| mode.id == mode_id)
        {
            issues.push(ValidationIssue::UnsupportedMode {
                output: id,
                mode: mode_id,
            });
        }
    }
    if active.is_empty() {
        issues.push(ValidationIssue::NoActiveOutput);
    }
    if let Some(primary) = configuration.xwayland_primary
        && !configuration
            .outputs
            .get(&primary)
            .is_some_and(|output| output.enabled)
    {
        issues.push(ValidationIssue::InvalidPrimary(primary));
    }
    for (index, &left_id) in active.iter().enumerate() {
        let left = &configuration.outputs[&left_id];
        if left.mirror_of.is_some() {
            continue;
        }
        for &right_id in &active[index + 1..] {
            let right = &configuration.outputs[&right_id];
            if right.mirror_of.is_some() {
                continue;
            }
            if let (Some(left_rect), Some(right_rect)) = (
                logical_rect(&snapshot.outputs[&left_id], left),
                logical_rect(&snapshot.outputs[&right_id], right),
            ) && left_rect.overlaps(right_rect)
            {
                issues.push(ValidationIssue::Overlap(left_id, right_id));
            }
        }
    }
    issues
}

pub fn normalize(configuration: &mut DisplayConfiguration) {
    let positions: Vec<_> = configuration
        .outputs
        .values()
        .filter(|output| output.enabled && output.mirror_of.is_none())
        .map(|output| output.position)
        .collect();
    let Some(min_x) = positions.iter().map(|point| point.x).min() else {
        return;
    };
    let min_y = positions.iter().map(|point| point.y).min().unwrap_or(0);
    // The active independent layout defines the compositor origin, but every
    // saved output position belongs to the same coordinate space. Applying the
    // translation only to active heads would make a disabled head appear to
    // move relative to the layout, and could place it over another display.
    for output in configuration.outputs.values_mut() {
        output.position.x -= min_x;
        output.position.y -= min_y;
    }
}

pub(crate) fn configurations_equivalent(
    left: &DisplayConfiguration,
    right: &DisplayConfiguration,
) -> bool {
    let mut left = left.clone();
    let mut right = right.clone();
    normalize(&mut left);
    normalize(&mut right);
    left == right
}

pub(crate) fn configuration_matches_snapshot(
    expected: &DisplayConfiguration,
    snapshot: &ObservedSnapshot,
) -> bool {
    let mut expected = expected.clone();
    let mut observed = DisplayConfiguration::from_snapshot(snapshot);
    // Bring both configurations into the active layout's coordinate space
    // before filling properties that the compositor cannot report. Otherwise,
    // copying a disabled output's saved position first can apply the observed
    // layout translation to it a second time.
    normalize(&mut expected);
    normalize(&mut observed);
    for (&id, expected_output) in &expected.outputs {
        let Some(observed_output) = observed.outputs.get_mut(&id) else {
            continue;
        };
        if !expected_output.enabled && !observed_output.enabled {
            // A disabled head does not expose authoritative physical state.
            // Keep the saved values available for its next activation without
            // requiring the compositor to echo them while the head is off.
            observed_output.mode = expected_output.mode;
            observed_output.position = expected_output.position;
            observed_output.scale = expected_output.scale;
            observed_output.transform = expected_output.transform;
            continue;
        }
        let Some(source) = expected_output.mirror_of else {
            continue;
        };
        if observed_output.enabled == expected_output.enabled
            && observed_output.mirror_of == Some(source)
        {
            // COSMIC may hide or rewrite a mirror target's independent
            // physical properties. Mirror membership is authoritative; the
            // saved values remain the settings to restore on the next Extend.
            observed_output.mode = expected_output.mode;
            observed_output.position = expected_output.position;
            observed_output.scale = expected_output.scale;
            observed_output.transform = expected_output.transform;
        }
    }
    expected == observed
}

pub(crate) fn reconcile_activated_output_defaults(
    baseline: &DisplayConfiguration,
    requested: &mut DisplayConfiguration,
    applied: &ObservedSnapshot,
) {
    for (&id, configured) in &mut requested.outputs {
        let Some(previous) = baseline.outputs.get(&id) else {
            continue;
        };
        let Some(observed) = applied.outputs.get(&id) else {
            continue;
        };
        if previous.enabled
            || !configured.enabled
            || configured.mirror_of.is_some()
            || !observed.enabled
            || observed.mirroring.is_some()
        {
            continue;
        }
        configured.mode = observed.current_mode;
        configured.position = observed.position;
        configured.scale = observed.scale;
        configured.transform = observed.transform;
    }
}

#[must_use]
pub fn snap_position(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    moving: OutputId,
    proposed: Point,
    threshold: i32,
) -> Point {
    let Some(moving_observed) = snapshot.outputs.get(&moving) else {
        return proposed;
    };
    let Some(moving_configured) = configuration.outputs.get(&moving) else {
        return proposed;
    };
    let mut candidate = moving_configured.clone();
    candidate.position = proposed;
    let Some(moving_rect) = logical_rect(moving_observed, &candidate) else {
        return proposed;
    };
    let fixed_rectangles = configuration
        .outputs
        .iter()
        .filter(|(id, configured)| {
            **id != moving && configured.enabled && configured.mirror_of.is_none()
        })
        .filter_map(|(&id, configured)| {
            snapshot
                .outputs
                .get(&id)
                .and_then(|observed| logical_rect(observed, configured))
                .map(|rect| (id, rect))
        })
        .collect::<Vec<_>>();
    let threshold = i64::from(threshold.max(0));
    let maximum_distance_squared = threshold * threshold;
    let width = moving_rect.width();
    let height = moving_rect.height();
    let mut best: Option<(i64, Point)> = None;

    for (_, target) in &fixed_rectangles {
        let vertical = snap_tangent(
            moving_rect.top,
            height,
            target.top,
            target.bottom,
            threshold,
        );
        let horizontal = snap_tangent(
            moving_rect.left,
            width,
            target.left,
            target.right,
            threshold,
        );
        let candidates = [
            vertical.map(|y| Point {
                x: target.left.saturating_sub(width),
                y,
            }),
            vertical.map(|y| Point { x: target.right, y }),
            horizontal.map(|x| Point {
                x,
                y: target.top.saturating_sub(height),
            }),
            horizontal.map(|x| Point {
                x,
                y: target.bottom,
            }),
        ];

        for position in candidates.into_iter().flatten() {
            let snapped_rect = LogicalRect {
                left: position.x,
                top: position.y,
                right: position.x.saturating_add(width),
                bottom: position.y.saturating_add(height),
            };
            if fixed_rectangles
                .iter()
                .any(|(_, fixed)| snapped_rect.overlaps(*fixed))
            {
                continue;
            }

            let delta_x = i64::from(position.x) - i64::from(proposed.x);
            let delta_y = i64::from(position.y) - i64::from(proposed.y);
            let distance_squared = delta_x * delta_x + delta_y * delta_y;
            if distance_squared <= maximum_distance_squared
                && best.is_none_or(|(best_distance, _)| distance_squared < best_distance)
            {
                best = Some((distance_squared, position));
            }
        }
    }

    best.map_or(proposed, |(_, position)| position)
}

fn snap_tangent(
    moving_start: i32,
    moving_length: i32,
    target_start: i32,
    target_end: i32,
    threshold: i64,
) -> Option<i32> {
    let moving_end = moving_start.saturating_add(moving_length);
    let start_delta = target_start.saturating_sub(moving_start);
    let end_delta = target_end.saturating_sub(moving_end);
    let closest_corner = [start_delta, end_delta]
        .into_iter()
        .filter(|delta| i64::from(*delta).abs() <= threshold)
        .min_by_key(|delta| i64::from(*delta).abs());
    if let Some(delta) = closest_corner {
        return Some(moving_start.saturating_add(delta));
    }
    if moving_start < target_end && moving_end > target_start {
        return Some(moving_start);
    }
    let target_length = target_end.saturating_sub(target_start);
    let minimum_overlap = i32::try_from((threshold / 2).max(1))
        .unwrap_or(i32::MAX)
        .min(moving_length)
        .min(target_length)
        .max(1);
    if moving_start >= target_end && i64::from(moving_start.saturating_sub(target_end)) <= threshold
    {
        return Some(target_end.saturating_sub(minimum_overlap));
    }
    if moving_end <= target_start && i64::from(target_start.saturating_sub(moving_end)) <= threshold
    {
        return Some(
            target_start
                .saturating_sub(moving_length)
                .saturating_add(minimum_overlap),
        );
    }
    None
}

#[cfg(test)]
pub(crate) fn position_keeps_layout_connected(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    moving: OutputId,
    position: Point,
) -> bool {
    valid_atomic_positions(
        snapshot,
        configuration,
        &BTreeMap::from([(moving, position)]),
    )
    .is_some()
}

pub(crate) fn horizontal_reorder_positions(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    moving: OutputId,
    pointer_x: i32,
) -> Option<Vec<(OutputId, Point)>> {
    let moving_configuration = configuration.outputs.get(&moving)?;
    if !moving_configuration.enabled || is_in_mirror_group(configuration, moving) {
        return None;
    }
    let moving_rect = snapshot
        .outputs
        .get(&moving)
        .and_then(|observed| logical_rect(observed, moving_configuration))?;
    let mut row: Vec<_> = configuration
        .outputs
        .iter()
        .filter(|(id, output)| {
            **id != moving && output.enabled && !is_in_mirror_group(configuration, **id)
        })
        .filter_map(|(&id, output)| {
            snapshot
                .outputs
                .get(&id)
                .and_then(|observed| logical_rect(observed, output))
                .filter(|rect| moving_rect.overlaps_vertically(*rect))
                .map(|rect| (id, rect))
        })
        .collect();
    if row.is_empty() {
        return None;
    }
    row.sort_by_key(|(id, rect)| (rect.center_x(), *id));

    let mut current_order = row.clone();
    current_order.push((moving, moving_rect));
    current_order.sort_by_key(|(id, rect)| (rect.center_x(), *id));
    let current_slot = current_order.iter().position(|(id, _)| *id == moving)?;

    let pointer_x = i64::from(pointer_x);
    let mut target_slot = current_slot;
    while target_slot > 0 && pointer_x < row[target_slot - 1].1.center_x() {
        target_slot -= 1;
    }
    while target_slot < row.len() && pointer_x > row[target_slot].1.center_x() {
        target_slot += 1;
    }
    if target_slot == current_slot {
        return None;
    }

    let left = current_order
        .iter()
        .map(|(_, rect)| rect.left)
        .min()
        .unwrap_or(moving_rect.left);
    let mut desired_order: Vec<_> = row.iter().map(|(id, _)| *id).collect();
    desired_order.insert(target_slot, moving);
    let mut next_x = left;
    let mut positions = Vec::with_capacity(desired_order.len());
    for id in desired_order {
        let configured = configuration.outputs.get(&id)?;
        let rect = snapshot
            .outputs
            .get(&id)
            .and_then(|observed| logical_rect(observed, configured))?;
        positions.push((
            id,
            Point {
                x: next_x,
                y: configured.position.y,
            },
        ));
        next_x = next_x.saturating_add(rect.width());
    }

    let mut candidate = configuration.clone();
    for (id, position) in &positions {
        candidate.outputs.get_mut(id)?.position = *position;
    }
    if validate(snapshot, &candidate)
        .iter()
        .any(|issue| matches!(issue, ValidationIssue::Overlap(_, _)))
    {
        None
    } else {
        Some(positions)
    }
}

pub(crate) fn vertical_reorder_positions(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    moving: OutputId,
    pointer_y: i32,
) -> Option<Vec<(OutputId, Point)>> {
    if is_in_mirror_group(configuration, moving) {
        return None;
    }
    let rectangles = movable_rectangles(snapshot, configuration);
    let moving_rect = *rectangles.get(&moving)?;
    let source_members: BTreeSet<_> = row_ids(&rectangles, moving_rect).into_iter().collect();
    let pointer_y = i64::from(pointer_y);
    let direction = match pointer_y.cmp(&moving_rect.center_y()) {
        std::cmp::Ordering::Less => {
            let (_, target) = rectangles
                .iter()
                .filter(|(id, rect)| !source_members.contains(id) && rect.bottom <= moving_rect.top)
                .min_by_key(|(id, rect)| {
                    (
                        moving_rect.top.saturating_sub(rect.bottom),
                        (rect.center_x() - moving_rect.center_x()).abs(),
                        **id,
                    )
                })?;
            (pointer_y < target.center_y()).then_some(MoveDirection::Up)?
        }
        std::cmp::Ordering::Greater => {
            let (_, target) = rectangles
                .iter()
                .filter(|(id, rect)| !source_members.contains(id) && rect.top >= moving_rect.bottom)
                .min_by_key(|(id, rect)| {
                    (
                        rect.top.saturating_sub(moving_rect.bottom),
                        (rect.center_x() - moving_rect.center_x()).abs(),
                        **id,
                    )
                })?;
            (pointer_y > target.center_y()).then_some(MoveDirection::Down)?
        }
        std::cmp::Ordering::Equal => return None,
    };
    vertical_step_positions(snapshot, configuration, moving, direction)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveDirection {
    Left,
    Right,
    Up,
    Down,
}

pub(crate) fn layout_is_edge_connected(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
) -> bool {
    let rectangles = movable_rectangles(snapshot, configuration);
    let Some((&first, _)) = rectangles.first_key_value() else {
        return true;
    };
    let mut visited = BTreeSet::from([first]);
    let mut pending = vec![first];
    while let Some(current) = pending.pop() {
        let current_rect = rectangles[&current];
        for (&candidate, &candidate_rect) in &rectangles {
            if !visited.contains(&candidate) && current_rect.shares_edge(candidate_rect) {
                visited.insert(candidate);
                pending.push(candidate);
            }
        }
    }
    visited.len() == rectangles.len()
}

pub(crate) fn move_selected_positions(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    moving: OutputId,
    direction: MoveDirection,
) -> Option<Vec<(OutputId, Point)>> {
    if is_in_mirror_group(configuration, moving) {
        return None;
    }
    match direction {
        MoveDirection::Left | MoveDirection::Right => {
            horizontal_step_positions(snapshot, configuration, moving, direction)
        }
        MoveDirection::Up | MoveDirection::Down => {
            vertical_step_positions(snapshot, configuration, moving, direction)
        }
    }
}

pub(crate) fn connected_drag_positions(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    moving: OutputId,
    proposed: Point,
) -> Option<Vec<(OutputId, Point)>> {
    if is_in_mirror_group(configuration, moving) {
        return None;
    }
    let rectangles = movable_rectangles(snapshot, configuration);
    let moving_rect = *rectangles.get(&moving)?;
    if proposed == configuration.outputs.get(&moving)?.position {
        return None;
    }
    let proposed_rect = LogicalRect {
        left: proposed.x,
        top: proposed.y,
        right: proposed.x.saturating_add(moving_rect.width()),
        bottom: proposed.y.saturating_add(moving_rect.height()),
    };
    let source_row = row_ids(&rectangles, moving_rect);
    let remains_in_source_row = source_row
        .iter()
        .filter(|id| **id != moving)
        .any(|id| proposed_rect.overlaps_vertically(rectangles[id]));
    let mut positions = BTreeMap::new();
    if !remains_in_source_row {
        positions.extend(compact_row_positions(
            &rectangles,
            &source_row,
            Some(moving),
        )?);
    }
    positions.insert(moving, proposed);
    valid_atomic_positions(snapshot, configuration, &positions)
}

pub(crate) fn nearest_connected_drag_positions(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    moving: OutputId,
    proposed: Point,
) -> Option<Vec<(OutputId, Point)>> {
    if is_in_mirror_group(configuration, moving) {
        return None;
    }
    let original_rectangles = movable_rectangles(snapshot, configuration);
    let moving_rect = *original_rectangles.get(&moving)?;
    let source_row = row_ids(&original_rectangles, moving_rect);
    let compacted = compact_row_positions(&original_rectangles, &source_row, Some(moving))?;
    let mut compacted_configuration = configuration.clone();
    for &(id, position) in &compacted {
        compacted_configuration.outputs.get_mut(&id)?.position = position;
    }
    let mut fixed_rectangles = movable_rectangles(snapshot, &compacted_configuration);
    fixed_rectangles.remove(&moving);
    let mut best: Option<NearestAttachment> = None;

    for (&target_id, target) in &fixed_rectangles {
        let vertical =
            nearest_attachment_tangent(proposed.y, moving_rect.height(), target.top, target.bottom);
        let horizontal =
            nearest_attachment_tangent(proposed.x, moving_rect.width(), target.left, target.right);
        for (side, position) in [
            Point {
                x: target.left.saturating_sub(moving_rect.width()),
                y: vertical,
            },
            Point {
                x: target.right,
                y: vertical,
            },
            Point {
                x: horizontal,
                y: target.top.saturating_sub(moving_rect.height()),
            },
            Point {
                x: horizontal,
                y: target.bottom,
            },
        ]
        .into_iter()
        .enumerate()
        {
            let mut positions = compacted.iter().copied().collect::<BTreeMap<_, _>>();
            positions.insert(moving, position);
            let Some(valid) = valid_atomic_positions(snapshot, configuration, &positions) else {
                continue;
            };
            let delta_x = i128::from(position.x) - i128::from(proposed.x);
            let delta_y = i128::from(position.y) - i128::from(proposed.y);
            let distance_squared = delta_x * delta_x + delta_y * delta_y;
            let key = (distance_squared, target_id, side);
            if best
                .as_ref()
                .is_none_or(|best| key < (best.distance_squared, best.target, best.side))
            {
                best = Some(NearestAttachment {
                    distance_squared,
                    target: target_id,
                    side,
                    positions: valid,
                });
            }
        }
    }

    best.map(|best| best.positions)
}

fn nearest_attachment_tangent(
    proposed_start: i32,
    moving_length: i32,
    target_start: i32,
    target_end: i32,
) -> i32 {
    let minimum = target_start.saturating_sub(moving_length).saturating_add(1);
    let maximum = target_end.saturating_sub(1);
    proposed_start.clamp(minimum, maximum)
}

fn horizontal_step_positions(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    moving: OutputId,
    direction: MoveDirection,
) -> Option<Vec<(OutputId, Point)>> {
    let rectangles = movable_rectangles(snapshot, configuration);
    let moving_rect = *rectangles.get(&moving)?;
    let mut row = row_ids(&rectangles, moving_rect);
    row.sort_by_key(|id| (rectangles[id].center_x(), *id));
    let current = row.iter().position(|id| *id == moving)?;
    let target = match direction {
        MoveDirection::Left => current.checked_sub(1)?,
        MoveDirection::Right => (current + 1 < row.len()).then_some(current + 1)?,
        MoveDirection::Up | MoveDirection::Down => return None,
    };
    row.swap(current, target);
    let positions = pack_ordered_row(&rectangles, configuration, &row)?
        .into_iter()
        .collect();
    valid_atomic_positions(snapshot, configuration, &positions)
}

fn vertical_step_positions(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    moving: OutputId,
    direction: MoveDirection,
) -> Option<Vec<(OutputId, Point)>> {
    let rectangles = movable_rectangles(snapshot, configuration);
    let moving_rect = *rectangles.get(&moving)?;
    let mut source_row = row_ids(&rectangles, moving_rect);
    source_row.sort_by_key(|id| (rectangles[id].center_x(), *id));
    let source_index = source_row.iter().position(|id| *id == moving)?;
    let former_right = source_row.get(source_index + 1).copied();
    let former_left = source_index
        .checked_sub(1)
        .and_then(|index| source_row.get(index).copied());

    let mut positions: BTreeMap<_, _> =
        compact_row_positions(&rectangles, &source_row, Some(moving))?
            .into_iter()
            .collect();
    let mut candidate = configuration.clone();
    apply_position_map(&mut candidate, &positions)?;

    let source_members: BTreeSet<_> = source_row.iter().copied().collect();
    let target_anchor = rectangles
        .iter()
        .filter(|(id, _)| !source_members.contains(id))
        .filter(|(_, rect)| match direction {
            MoveDirection::Up => rect.bottom <= moving_rect.top,
            MoveDirection::Down => rect.top >= moving_rect.bottom,
            MoveDirection::Left | MoveDirection::Right => false,
        })
        .min_by_key(|(id, rect)| {
            let distance = match direction {
                MoveDirection::Up => moving_rect.top.saturating_sub(rect.bottom),
                MoveDirection::Down => rect.top.saturating_sub(moving_rect.bottom),
                MoveDirection::Left | MoveDirection::Right => i32::MAX,
            };
            (
                distance,
                (rect.center_x() - moving_rect.center_x()).abs(),
                **id,
            )
        })
        .map(|(&id, _)| id);

    if let Some(anchor) = target_anchor {
        let target_rectangles = movable_rectangles(snapshot, &candidate);
        let anchor_rect = *target_rectangles.get(&anchor)?;
        let mut target_row = row_ids(&target_rectangles, anchor_rect);
        target_row.retain(|id| *id != moving);
        target_row.sort_by_key(|id| (target_rectangles[id].center_x(), *id));
        let insert_at = target_row
            .iter()
            .position(|id| moving_rect.center_x() <= target_rectangles[id].center_x())
            .unwrap_or(target_row.len());
        target_row.insert(insert_at, moving);
        let target_y = candidate.outputs.get(&anchor)?.position.y;
        if let Some(output) = candidate.outputs.get_mut(&moving) {
            output.position.y = target_y;
        }
        let target_rectangles = movable_rectangles(snapshot, &candidate);
        positions.extend(pack_ordered_row(
            &target_rectangles,
            &candidate,
            &target_row,
        )?);
    } else {
        let anchor = former_right.or(former_left)?;
        let anchor_output = candidate.outputs.get(&anchor)?;
        let anchor_rect = snapshot
            .outputs
            .get(&anchor)
            .and_then(|observed| logical_rect(observed, anchor_output))?;
        let y = match direction {
            MoveDirection::Up => anchor_rect.top.saturating_sub(moving_rect.height()),
            MoveDirection::Down => anchor_rect.bottom,
            MoveDirection::Left | MoveDirection::Right => return None,
        };
        positions.insert(
            moving,
            Point {
                x: anchor_rect.left,
                y,
            },
        );
    }
    valid_atomic_positions(snapshot, configuration, &positions)
}

fn movable_rectangles(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
) -> BTreeMap<OutputId, LogicalRect> {
    configuration
        .outputs
        .iter()
        .filter(|(id, output)| output.enabled && !is_in_mirror_group(configuration, **id))
        .filter_map(|(&id, output)| {
            snapshot
                .outputs
                .get(&id)
                .and_then(|observed| logical_rect(observed, output))
                .map(|rect| (id, rect))
        })
        .collect()
}

fn row_ids(rectangles: &BTreeMap<OutputId, LogicalRect>, reference: LogicalRect) -> Vec<OutputId> {
    rectangles
        .iter()
        .filter_map(|(&id, rect)| reference.overlaps_vertically(*rect).then_some(id))
        .collect()
}

fn compact_row_positions(
    rectangles: &BTreeMap<OutputId, LogicalRect>,
    row: &[OutputId],
    excluded: Option<OutputId>,
) -> Option<Vec<(OutputId, Point)>> {
    let mut ordered: Vec<_> = row
        .iter()
        .copied()
        .filter(|id| Some(*id) != excluded)
        .collect();
    ordered.sort_by_key(|id| (rectangles[id].center_x(), *id));
    if ordered.is_empty() {
        return Some(Vec::new());
    }
    let left = row.iter().map(|id| rectangles[id].left).min()?;
    let mut x = left;
    Some(
        ordered
            .into_iter()
            .map(|id| {
                let rect = rectangles[&id];
                let position = Point { x, y: rect.top };
                x = x.saturating_add(rect.width());
                (id, position)
            })
            .collect(),
    )
}

fn pack_ordered_row(
    rectangles: &BTreeMap<OutputId, LogicalRect>,
    configuration: &DisplayConfiguration,
    ordered: &[OutputId],
) -> Option<Vec<(OutputId, Point)>> {
    let mut x = ordered.iter().map(|id| rectangles[id].left).min()?;
    ordered
        .iter()
        .map(|&id| {
            let y = configuration.outputs.get(&id)?.position.y;
            let position = Point { x, y };
            x = x.saturating_add(rectangles[&id].width());
            Some((id, position))
        })
        .collect()
}

fn valid_atomic_positions(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    positions: &BTreeMap<OutputId, Point>,
) -> Option<Vec<(OutputId, Point)>> {
    if positions.is_empty() {
        return None;
    }
    let mut candidate = configuration.clone();
    apply_position_map(&mut candidate, positions)?;
    normalize(&mut candidate);
    let overlaps = validate(snapshot, &candidate)
        .iter()
        .any(|issue| matches!(issue, ValidationIssue::Overlap(_, _)));
    if overlaps || !layout_is_edge_connected(snapshot, &candidate) {
        None
    } else {
        let normalized_positions = candidate
            .outputs
            .iter()
            .filter_map(|(&id, output)| {
                (output.enabled && output.mirror_of.is_none()).then_some((id, output.position))
            })
            .collect::<Vec<_>>();
        (!normalized_positions.is_empty()).then_some(normalized_positions)
    }
}

fn apply_position_map(
    configuration: &mut DisplayConfiguration,
    positions: &BTreeMap<OutputId, Point>,
) -> Option<()> {
    for (&id, &position) in positions {
        configuration.outputs.get_mut(&id)?.position = position;
    }
    Some(())
}

fn is_in_mirror_group(configuration: &DisplayConfiguration, id: OutputId) -> bool {
    configuration
        .outputs
        .get(&id)
        .is_some_and(|output| output.mirror_of.is_some())
        || configuration
            .outputs
            .values()
            .any(|output| output.enabled && output.mirror_of == Some(id))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorRequest {
    pub output_ids: Vec<OutputId>,
    pub preferred_source: Option<OutputId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorPlan {
    pub output_ids: Vec<OutputId>,
    pub source_output: OutputId,
    pub configuration: DisplayConfiguration,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MirrorError {
    #[error("select at least two displays")]
    TooFewOutputs,
    #[error("display {0:?} was selected more than once")]
    DuplicateOutput(OutputId),
    #[error("display {0:?} is no longer connected")]
    UnknownOutput(OutputId),
    #[error("display {0:?} is disabled")]
    DisabledOutput(OutputId),
    #[error("display {0:?} is not part of the mirror selection")]
    InvalidSource(OutputId),
    #[error("explicit mirroring is unavailable")]
    UnsupportedMirroring,
    #[error("display {0:?} does not support explicit mirroring")]
    UnsupportedOutput(OutputId),
    #[error("select every display in the existing mirror group")]
    PartialExistingGroup,
    #[error("the proposed mirror configuration is invalid")]
    InvalidConfiguration(Vec<ValidationIssue>),
}

/// An explicit-mirror group and the output that supplies its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorGroup {
    /// Output whose content is copied to the other members.
    pub source_output: OutputId,
    /// Source and mirrored targets belonging to the group.
    pub output_ids: BTreeSet<OutputId>,
}

fn mirror_group_members(
    configuration: &DisplayConfiguration,
) -> BTreeMap<OutputId, BTreeSet<OutputId>> {
    let mut groups: BTreeMap<OutputId, BTreeSet<OutputId>> = BTreeMap::new();
    for (&id, output) in &configuration.outputs {
        if output.enabled
            && let Some(source) = output.mirror_of
        {
            groups.entry(source).or_default().extend([source, id]);
        }
    }
    groups
}

/// Returns configured mirror groups, retaining disabled members so the UI can
/// keep their relationship visible and editable.
#[must_use]
pub fn configured_mirror_groups(configuration: &DisplayConfiguration) -> Vec<MirrorGroup> {
    let mut groups: BTreeMap<OutputId, BTreeSet<OutputId>> = BTreeMap::new();
    for (&id, output) in &configuration.outputs {
        if let Some(source) = output.mirror_of {
            groups.entry(source).or_default().extend([source, id]);
        }
    }
    groups
        .into_iter()
        .filter_map(|(source_output, output_ids)| {
            configuration
                .outputs
                .get(&source_output)
                .is_some_and(|source| source.mirror_of.is_none())
                .then_some(MirrorGroup {
                    source_output,
                    output_ids,
                })
        })
        .collect()
}

/// Returns valid enabled mirror groups in deterministic source-output order.
#[must_use]
pub fn active_mirror_groups(configuration: &DisplayConfiguration) -> Vec<MirrorGroup> {
    mirror_group_members(configuration)
        .into_iter()
        .filter_map(|(source_output, output_ids)| {
            configuration
                .outputs
                .get(&source_output)
                .is_some_and(|source| source.enabled && source.mirror_of.is_none())
                .then_some(MirrorGroup {
                    source_output,
                    output_ids,
                })
        })
        .collect()
}

pub fn plan_mirror(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    request: &MirrorRequest,
) -> Result<MirrorPlan, MirrorError> {
    if request.output_ids.len() < 2 {
        return Err(MirrorError::TooFewOutputs);
    }
    if !snapshot.capabilities.explicit_mirroring.is_supported() {
        return Err(MirrorError::UnsupportedMirroring);
    }

    let mut selected = BTreeSet::new();
    for &id in &request.output_ids {
        if !selected.insert(id) {
            return Err(MirrorError::DuplicateOutput(id));
        }
        let observed = snapshot
            .outputs
            .get(&id)
            .ok_or(MirrorError::UnknownOutput(id))?;
        let configured = configuration
            .outputs
            .get(&id)
            .ok_or(MirrorError::UnknownOutput(id))?;
        if !observed.enabled || !configured.enabled {
            return Err(MirrorError::DisabledOutput(id));
        }
        if !observed.capabilities.explicit_mirroring.is_supported() {
            return Err(MirrorError::UnsupportedOutput(id));
        }
    }
    for group in configured_mirror_groups(configuration) {
        if !group.output_ids.is_disjoint(&selected) && !group.output_ids.is_subset(&selected) {
            return Err(MirrorError::PartialExistingGroup);
        }
    }

    let source_id = request
        .preferred_source
        .or_else(|| selected.first().copied())
        .ok_or(MirrorError::TooFewOutputs)?;
    if !selected.contains(&source_id) {
        return Err(MirrorError::InvalidSource(source_id));
    }
    let output_ids = std::iter::once(source_id)
        .chain(selected.iter().copied().filter(|id| *id != source_id))
        .collect::<Vec<_>>();

    let mut candidate = configuration.clone();
    for &id in &output_ids {
        let output = candidate
            .outputs
            .get_mut(&id)
            .ok_or(MirrorError::UnknownOutput(id))?;
        output.mirror_of = (id != source_id).then_some(source_id);
    }
    if candidate == *configuration {
        return Ok(MirrorPlan {
            output_ids,
            source_output: source_id,
            configuration: candidate,
        });
    }
    let issues = validate(snapshot, &candidate);
    if !issues.is_empty() {
        return Err(MirrorError::InvalidConfiguration(issues));
    }

    Ok(MirrorPlan {
        output_ids,
        source_output: source_id,
        configuration: candidate,
    })
}

pub fn extend_configuration(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
) -> Result<DisplayConfiguration, ValidationIssue> {
    let mut extended = configuration.clone();
    let mirror_targets = extended
        .outputs
        .iter()
        .filter_map(|(&id, output)| (output.enabled && output.mirror_of.is_some()).then_some(id))
        .collect::<BTreeSet<_>>();

    for output in extended.outputs.values_mut() {
        output.mirror_of = None;
    }

    for (&id, output) in &mut extended.outputs {
        if !output.enabled {
            continue;
        }
        let observed = snapshot
            .outputs
            .get(&id)
            .ok_or(ValidationIssue::UnknownOutput(id))?;
        if !output
            .mode
            .is_some_and(|selected| observed.modes.iter().any(|mode| mode.id == selected))
        {
            output.mode = observed
                .modes
                .iter()
                .find(|mode| mode.preferred)
                .or_else(|| observed.modes.first())
                .map(|mode| mode.id);
        }
        if output.mode.is_none() {
            return Err(ValidationIssue::MissingMode(id));
        }
    }

    // A compositor may report mirror targets at the source's position. Keep
    // valid saved positions, but move overlapping former targets to the right
    // of the existing independent layout.
    let mut placed = extended
        .outputs
        .iter()
        .filter(|(id, output)| output.enabled && !mirror_targets.contains(id))
        .filter_map(|(&id, output)| {
            logical_rect(snapshot.outputs.get(&id)?, output).map(|rectangle| (id, rectangle))
        })
        .collect::<Vec<_>>();
    for id in mirror_targets {
        let Some(output) = extended.outputs.get_mut(&id) else {
            continue;
        };
        let observed = snapshot
            .outputs
            .get(&id)
            .ok_or(ValidationIssue::UnknownOutput(id))?;
        let Some(mut rectangle) = logical_rect(observed, output) else {
            return Err(ValidationIssue::MissingMode(id));
        };
        if placed
            .iter()
            .any(|(_, existing)| rectangle.overlaps(*existing))
        {
            output.position.x = placed
                .iter()
                .map(|(_, existing)| existing.right)
                .max()
                .unwrap_or(0);
            rectangle = logical_rect(observed, output).ok_or(ValidationIssue::MissingMode(id))?;
        }
        placed.push((id, rectangle));
    }

    Ok(extended)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    Mirror,
    Extend,
}

pub fn apply_preset(
    snapshot: &ObservedSnapshot,
    preset: Preset,
) -> Result<DisplayConfiguration, MirrorError> {
    let configuration = DisplayConfiguration::from_snapshot(snapshot);
    match preset {
        Preset::Mirror => plan_mirror(
            snapshot,
            &configuration,
            &MirrorRequest {
                output_ids: snapshot.outputs.keys().copied().collect(),
                preferred_source: snapshot.outputs.keys().next().copied(),
            },
        )
        .map(|plan| plan.configuration),
        Preset::Extend => extend_configuration(snapshot, &configuration)
            .map_err(|issue| MirrorError::InvalidConfiguration(vec![issue])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::snapshot;

    #[test]
    fn validation_rejects_disabling_every_output() {
        let snapshot = snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        for output in configuration.outputs.values_mut() {
            output.enabled = false;
        }
        assert!(validate(&snapshot, &configuration).contains(&ValidationIssue::NoActiveOutput));
    }

    #[test]
    fn validation_rejects_a_disabled_xwayland_primary() {
        let snapshot = snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;
        configuration.xwayland_primary = Some(OutputId(2));

        assert!(
            validate(&snapshot, &configuration)
                .contains(&ValidationIssue::InvalidPrimary(OutputId(2)))
        );
    }

    #[test]
    fn normalization_moves_layout_to_origin() {
        let snapshot = snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .position = Point { x: -100, y: -50 };
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 1_820, y: 10 };
        normalize(&mut configuration);
        assert_eq!(
            configuration.outputs[&OutputId(1)].position,
            Point { x: 0, y: 0 }
        );
        assert_eq!(
            configuration.outputs[&OutputId(2)].position,
            Point { x: 1_920, y: 60 }
        );
    }

    #[test]
    fn normalization_preserves_a_disabled_outputs_relative_position() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .position = Point { x: -1_920, y: 0 };
        configuration
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .position = Point { x: 0, y: 0 };
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 1_920, y: 0 };
        configuration.outputs.get_mut(&OutputId(3)).unwrap().enabled = false;

        normalize(&mut configuration);

        assert_eq!(
            configuration.outputs[&OutputId(1)].position,
            Point { x: 0, y: 0 }
        );
        assert_eq!(
            configuration.outputs[&OutputId(3)].position,
            Point { x: 1_920, y: 0 }
        );
        assert_eq!(
            configuration.outputs[&OutputId(2)].position,
            Point { x: 3_840, y: 0 }
        );
    }

    #[test]
    fn globally_translated_configurations_are_equivalent() {
        let snapshot = snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let mut translated = configuration.clone();
        for output in translated.outputs.values_mut() {
            output.position.x += 500;
            output.position.y += 700;
        }

        assert!(configurations_equivalent(&configuration, &translated));

        translated.outputs.get_mut(&OutputId(2)).unwrap().position.x += 1;
        assert!(!configurations_equivalent(&configuration, &translated));
    }

    #[test]
    fn mirror_snapshot_matches_when_target_physical_properties_are_hidden() {
        let mut observed = snapshot(2);
        let mut expected = DisplayConfiguration::from_snapshot(&observed);
        expected.outputs.get_mut(&OutputId(2)).unwrap().mirror_of = Some(OutputId(1));
        let source_position = observed.outputs[&OutputId(1)].position;
        let target = observed.outputs.get_mut(&OutputId(2)).unwrap();
        target.current_mode = None;
        target.position = source_position;
        target.scale = Scale::new(1_250).unwrap();
        target.transform = Transform::Rotate90;
        target.mirroring = Some(OutputId(1));

        assert!(configuration_matches_snapshot(&expected, &observed));
    }

    #[test]
    fn mirror_snapshot_still_rejects_wrong_membership_and_independent_changes() {
        let observed = snapshot(3);
        let mut expected = DisplayConfiguration::from_snapshot(&observed);
        expected.outputs.get_mut(&OutputId(3)).unwrap().mirror_of = Some(OutputId(1));

        let mut wrong_source = observed.clone();
        wrong_source
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .mirroring = Some(OutputId(2));
        assert!(!configuration_matches_snapshot(&expected, &wrong_source));

        let mut wrong_independent_mode = observed;
        wrong_independent_mode
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .current_mode = Some(ModeId(2));
        wrong_independent_mode
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .mirroring = Some(OutputId(1));
        assert!(!configuration_matches_snapshot(
            &expected,
            &wrong_independent_mode
        ));
    }

    #[test]
    fn disabled_output_snapshot_matches_saved_unobservable_physical_properties() {
        let mut observed = snapshot(2);
        let output = observed.outputs.get_mut(&OutputId(2)).unwrap();
        output.enabled = false;
        output.current_mode = None;
        output.position = Point { x: 0, y: 0 };
        output.scale = Scale::default();
        output.transform = Transform::Normal;
        let mut expected = DisplayConfiguration::from_snapshot(&observed);
        let output = expected.outputs.get_mut(&OutputId(2)).unwrap();
        output.mode = Some(ModeId(2));
        output.position = Point { x: 3_840, y: 200 };
        output.scale = Scale::new(1_250).unwrap();
        output.transform = Transform::Rotate90;

        assert!(configuration_matches_snapshot(&expected, &observed));

        let mut unexpectedly_enabled = observed.clone();
        unexpectedly_enabled
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .enabled = true;
        assert!(!configuration_matches_snapshot(
            &expected,
            &unexpectedly_enabled
        ));

        expected.outputs.get_mut(&OutputId(2)).unwrap().mirror_of = Some(OutputId(1));
        assert!(!configuration_matches_snapshot(&expected, &observed));
    }

    #[test]
    fn activation_accepts_only_the_new_displays_observed_physical_defaults() {
        let mut baseline = snapshot(2);
        let disabled = baseline.outputs.get_mut(&OutputId(2)).unwrap();
        disabled.enabled = false;
        disabled.current_mode = None;
        let mut requested = DisplayConfiguration::from_snapshot(&baseline);
        let activated = requested.outputs.get_mut(&OutputId(2)).unwrap();
        activated.enabled = true;
        activated.mode = Some(ModeId(2));
        activated.position = Point { x: 3_840, y: 200 };
        activated.scale = Scale::new(1_250).unwrap();
        activated.transform = Transform::Rotate90;
        requested.outputs.get_mut(&OutputId(1)).unwrap().scale = Scale::new(1_500).unwrap();

        let mut applied = baseline.clone();
        let activated = applied.outputs.get_mut(&OutputId(2)).unwrap();
        activated.enabled = true;
        activated.current_mode = Some(ModeId(1));
        activated.position = Point { x: 1_920, y: 0 };
        activated.scale = Scale::default();
        activated.transform = Transform::Normal;

        reconcile_activated_output_defaults(
            &DisplayConfiguration::from_snapshot(&baseline),
            &mut requested,
            &applied,
        );

        let activated = &requested.outputs[&OutputId(2)];
        assert_eq!(activated.mode, Some(ModeId(1)));
        assert_eq!(activated.position, Point { x: 1_920, y: 0 });
        assert_eq!(activated.scale, Scale::default());
        assert_eq!(activated.transform, Transform::Normal);
        assert_eq!(
            requested.outputs[&OutputId(1)].scale,
            Scale::new(1_500).unwrap(),
            "unrelated requested changes must remain pending"
        );
    }

    #[test]
    fn snapping_aligns_neighboring_edges() {
        let snapshot = snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        assert_eq!(
            snap_position(
                &snapshot,
                &configuration,
                OutputId(2),
                Point { x: 1_915, y: 4 },
                8
            ),
            Point { x: 1_920, y: 0 }
        );
    }

    #[test]
    fn snapping_attracts_the_moving_monitor_on_all_four_sides() {
        let snapshot = snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);

        for (proposed, expected) in [
            (Point { x: 1_915, y: 4 }, Point { x: 1_920, y: 0 }),
            (Point { x: -1_915, y: 4 }, Point { x: -1_920, y: 0 }),
            (Point { x: 400, y: 1_075 }, Point { x: 400, y: 1_080 }),
            (Point { x: 400, y: -1_075 }, Point { x: 400, y: -1_080 }),
        ] {
            assert_eq!(
                snap_position(&snapshot, &configuration, OutputId(2), proposed, 8),
                expected
            );
        }
    }

    #[test]
    fn diagonal_corner_approach_snaps_to_a_real_shared_edge() {
        let snapshot = snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let proposed = Point { x: 1_922, y: 1_080 };
        let snapped = snap_position(&snapshot, &configuration, OutputId(2), proposed, 8);

        assert_ne!(snapped, proposed);
        assert!(position_keeps_layout_connected(
            &snapshot,
            &configuration,
            OutputId(2),
            snapped,
        ));
    }

    #[test]
    fn nearest_release_attachment_compacts_the_source_and_returns_a_connected_layout() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .position = Point { x: 0, y: 0 };
        configuration
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .position = Point { x: 1_920, y: 0 };
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 3_840, y: 0 };
        let proposed = Point {
            x: 1_920,
            y: -3_000,
        };

        let positions =
            nearest_connected_drag_positions(&snapshot, &configuration, OutputId(3), proposed)
                .unwrap();
        let repeated =
            nearest_connected_drag_positions(&snapshot, &configuration, OutputId(3), proposed)
                .unwrap();
        assert_eq!(positions, repeated);

        let mut attached = configuration.clone();
        apply_test_positions(&mut attached, &positions);
        assert!(validate(&snapshot, &attached).is_empty());
        assert!(layout_is_edge_connected(&snapshot, &attached));
        assert_ne!(attached.outputs[&OutputId(3)].position, proposed);
    }

    #[test]
    fn snapping_requires_both_coordinates_from_the_same_neighbor() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 4_000, y: 1_080 };
        let proposed = Point { x: 1_925, y: 1_085 };

        assert_eq!(
            snap_position(&snapshot, &configuration, OutputId(3), proposed, 8),
            proposed
        );
    }

    #[test]
    fn snapping_rejects_a_corner_position_occupied_by_another_monitor() {
        let snapshot = snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let proposed = Point { x: 1_915, y: 4 };

        assert_eq!(
            snap_position(&snapshot, &configuration, OutputId(3), proposed, 8),
            proposed
        );
    }

    #[test]
    fn snapping_stops_outside_the_requested_distance() {
        let snapshot = snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let proposed = Point { x: 1_911, y: 0 };

        assert_eq!(
            snap_position(&snapshot, &configuration, OutputId(2), proposed, 8),
            proposed
        );
    }

    fn apply_test_positions(
        configuration: &mut DisplayConfiguration,
        positions: &[(OutputId, Point)],
    ) {
        for &(id, position) in positions {
            configuration.outputs.get_mut(&id).unwrap().position = position;
        }
    }

    #[test]
    fn edge_connectivity_rejects_gaps_and_corner_only_contact() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        assert!(layout_is_edge_connected(&snapshot, &configuration));

        configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .position = Point { x: -2_000, y: 0 };
        assert!(!layout_is_edge_connected(&snapshot, &configuration));

        configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .position = Point { x: 0, y: -1_080 };
        assert!(!layout_is_edge_connected(&snapshot, &configuration));

        configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .position = Point {
            x: 1_920,
            y: -1_080,
        };
        assert!(layout_is_edge_connected(&snapshot, &configuration));
    }

    #[test]
    fn horizontal_arrow_swaps_with_the_immediate_neighbor() {
        let snapshot = snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);

        assert_eq!(
            move_selected_positions(&snapshot, &configuration, OutputId(1), MoveDirection::Right,),
            Some(vec![
                (OutputId(1), Point { x: 1_920, y: 0 }),
                (OutputId(2), Point { x: 0, y: 0 }),
                (OutputId(3), Point { x: 3_840, y: 0 }),
            ])
        );
        assert_eq!(
            move_selected_positions(&snapshot, &configuration, OutputId(1), MoveDirection::Left,),
            None
        );
        assert_eq!(
            move_selected_positions(&snapshot, &configuration, OutputId(3), MoveDirection::Right,),
            None
        );
    }

    #[test]
    fn horizontal_arrow_skips_a_disabled_output_without_moving_its_saved_slot() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .position = Point { x: 1_920, y: 0 };
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 3_840, y: 0 };
        configuration.outputs.get_mut(&OutputId(3)).unwrap().enabled = false;
        let disabled_position = configuration.outputs[&OutputId(3)].position;

        let positions =
            move_selected_positions(&snapshot, &configuration, OutputId(1), MoveDirection::Right)
                .unwrap();

        assert_eq!(
            positions,
            vec![
                (OutputId(1), Point { x: 1_920, y: 0 }),
                (OutputId(2), Point { x: 0, y: 0 }),
            ]
        );
        assert_eq!(
            configuration.outputs[&OutputId(3)].position,
            disabled_position
        );
    }

    #[test]
    fn structural_movement_uses_rotated_fractionally_scaled_widths() {
        let snapshot = snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        {
            let first = configuration.outputs.get_mut(&OutputId(1)).unwrap();
            first.transform = Transform::Rotate90;
            first.scale = Scale::new(1_250).unwrap();
        }
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 864, y: 0 };

        let positions =
            move_selected_positions(&snapshot, &configuration, OutputId(2), MoveDirection::Left)
                .unwrap();

        assert_eq!(
            positions,
            vec![
                (OutputId(1), Point { x: 1_920, y: 0 }),
                (OutputId(2), Point { x: 0, y: 0 }),
            ]
        );
        apply_test_positions(&mut configuration, &positions);
        assert!(layout_is_edge_connected(&snapshot, &configuration));
        assert!(validate(&snapshot, &configuration).is_empty());
    }

    #[test]
    fn vertical_arrow_compacts_the_source_and_uses_the_right_neighbor() {
        let snapshot = snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);

        let up = move_selected_positions(&snapshot, &configuration, OutputId(2), MoveDirection::Up)
            .unwrap();
        assert_eq!(
            up,
            vec![
                (OutputId(1), Point { x: 0, y: 1_080 }),
                (OutputId(2), Point { x: 1_920, y: 0 }),
                (OutputId(3), Point { x: 1_920, y: 1_080 }),
            ]
        );
        let mut moved = configuration.clone();
        apply_test_positions(&mut moved, &up);
        assert!(layout_is_edge_connected(&snapshot, &moved));
        assert!(validate(&snapshot, &moved).is_empty());

        let down =
            move_selected_positions(&snapshot, &configuration, OutputId(2), MoveDirection::Down)
                .unwrap();
        assert_eq!(
            down,
            vec![
                (OutputId(1), Point { x: 0, y: 0 }),
                (OutputId(2), Point { x: 1_920, y: 1_080 }),
                (OutputId(3), Point { x: 1_920, y: 0 }),
            ]
        );
    }

    #[test]
    fn vertical_arrow_can_return_from_a_created_row_to_its_previous_slot() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let up = move_selected_positions(&snapshot, &configuration, OutputId(2), MoveDirection::Up)
            .unwrap();
        apply_test_positions(&mut configuration, &up);

        let down =
            move_selected_positions(&snapshot, &configuration, OutputId(2), MoveDirection::Down)
                .unwrap();

        assert_eq!(
            down,
            vec![
                (OutputId(1), Point { x: 0, y: 0 }),
                (OutputId(2), Point { x: 1_920, y: 0 }),
                (OutputId(3), Point { x: 3_840, y: 0 }),
            ]
        );
    }

    #[test]
    fn vertical_drag_reorders_only_after_crossing_the_target_row_center() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let up = move_selected_positions(&snapshot, &configuration, OutputId(1), MoveDirection::Up)
            .unwrap();
        apply_test_positions(&mut configuration, &up);

        assert_eq!(
            vertical_reorder_positions(&snapshot, &configuration, OutputId(1), 1_619),
            None
        );
        assert_eq!(
            vertical_reorder_positions(&snapshot, &configuration, OutputId(1), 1_620),
            None
        );
        assert_eq!(
            vertical_reorder_positions(&snapshot, &configuration, OutputId(1), 1_621),
            Some(vec![
                (OutputId(1), Point { x: 0, y: 0 }),
                (OutputId(2), Point { x: 1_920, y: 0 }),
                (OutputId(3), Point { x: 3_840, y: 0 }),
            ])
        );
    }

    #[test]
    fn vertical_drag_can_move_back_to_the_nearest_upper_row() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let down =
            move_selected_positions(&snapshot, &configuration, OutputId(2), MoveDirection::Down)
                .unwrap();
        apply_test_positions(&mut configuration, &down);

        assert_eq!(
            vertical_reorder_positions(&snapshot, &configuration, OutputId(2), 540),
            None
        );
        assert_eq!(
            vertical_reorder_positions(&snapshot, &configuration, OutputId(2), 539),
            Some(vec![
                (OutputId(1), Point { x: 0, y: 0 }),
                (OutputId(2), Point { x: 1_920, y: 0 }),
                (OutputId(3), Point { x: 3_840, y: 0 }),
            ])
        );
    }

    #[test]
    fn vertical_arrow_at_each_edge_uses_the_only_neighbor() {
        let snapshot = snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);

        assert_eq!(
            move_selected_positions(&snapshot, &configuration, OutputId(1), MoveDirection::Up,),
            Some(vec![
                (OutputId(1), Point { x: 0, y: 0 }),
                (OutputId(2), Point { x: 0, y: 1_080 }),
                (OutputId(3), Point { x: 1_920, y: 1_080 }),
            ])
        );
        assert_eq!(
            move_selected_positions(&snapshot, &configuration, OutputId(3), MoveDirection::Down,),
            Some(vec![
                (OutputId(1), Point { x: 0, y: 0 }),
                (OutputId(2), Point { x: 1_920, y: 0 }),
                (OutputId(3), Point { x: 1_920, y: 1_080 }),
            ])
        );
    }

    #[test]
    fn vertical_arrow_inserts_into_the_nearest_existing_row() {
        let snapshot = snapshot(4);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(4))
            .unwrap()
            .position = Point { x: 0, y: 1_080 };

        let positions =
            move_selected_positions(&snapshot, &configuration, OutputId(2), MoveDirection::Down)
                .unwrap();

        assert_eq!(
            positions,
            vec![
                (OutputId(1), Point { x: 0, y: 0 }),
                (OutputId(2), Point { x: 1_920, y: 1_080 }),
                (OutputId(3), Point { x: 1_920, y: 0 }),
                (OutputId(4), Point { x: 0, y: 1_080 }),
            ]
        );
        apply_test_positions(&mut configuration, &positions);
        assert!(layout_is_edge_connected(&snapshot, &configuration));
        assert!(validate(&snapshot, &configuration).is_empty());
    }

    #[test]
    fn moving_the_only_upper_display_into_the_lower_row_normalizes_the_layout() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .position = Point { x: 0, y: 0 };
        configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .position = Point { x: 0, y: 1_080 };
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 1_920, y: 1_080 };

        let positions =
            move_selected_positions(&snapshot, &configuration, OutputId(3), MoveDirection::Down)
                .unwrap();

        assert_eq!(
            positions,
            vec![
                (OutputId(1), Point { x: 1_920, y: 0 }),
                (OutputId(2), Point { x: 3_840, y: 0 }),
                (OutputId(3), Point { x: 0, y: 0 }),
            ]
        );
        apply_test_positions(&mut configuration, &positions);
        assert!(layout_is_edge_connected(&snapshot, &configuration));
        assert!(validate(&snapshot, &configuration).is_empty());
    }

    #[test]
    fn connected_drag_compacts_a_bridge_and_rejects_detachment() {
        let snapshot = snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);

        assert_eq!(
            connected_drag_positions(
                &snapshot,
                &configuration,
                OutputId(2),
                Point {
                    x: 1_920,
                    y: -1_080
                },
            ),
            Some(vec![
                (OutputId(1), Point { x: 0, y: 1_080 }),
                (OutputId(2), Point { x: 1_920, y: 0 }),
                (OutputId(3), Point { x: 1_920, y: 1_080 }),
            ])
        );
        assert_eq!(
            connected_drag_positions(
                &snapshot,
                &configuration,
                OutputId(1),
                Point { x: -2_500, y: 0 },
            ),
            None
        );
    }

    #[test]
    fn horizontal_reorder_inserts_between_monitor_centers() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .position = Point { x: 0, y: 0 };
        configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .position = Point { x: 1_920, y: 0 };
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 3_840, y: 0 };

        assert_eq!(
            horizontal_reorder_positions(&snapshot, &configuration, OutputId(3), 2_880),
            None,
            "the pointer must pass the center before the order changes"
        );
        let expected_middle = vec![
            (OutputId(1), Point { x: 0, y: 0 }),
            (OutputId(3), Point { x: 1_920, y: 0 }),
            (OutputId(2), Point { x: 3_840, y: 0 }),
        ];
        assert_eq!(
            horizontal_reorder_positions(&snapshot, &configuration, OutputId(3), 2_881),
            Some(expected_middle.clone())
        );
        assert_eq!(
            horizontal_reorder_positions(&snapshot, &configuration, OutputId(3), 4_799),
            Some(expected_middle)
        );
        assert_eq!(
            horizontal_reorder_positions(&snapshot, &configuration, OutputId(3), 4_801),
            Some(vec![
                (OutputId(1), Point { x: 0, y: 0 }),
                (OutputId(2), Point { x: 1_920, y: 0 }),
                (OutputId(3), Point { x: 3_840, y: 0 }),
            ])
        );
    }

    #[test]
    fn horizontal_reorder_moves_a_middle_monitor_to_either_edge() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .position = Point { x: 0, y: 0 };
        configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .position = Point { x: 1_920, y: 0 };
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 3_840, y: 0 };

        assert_eq!(
            horizontal_reorder_positions(&snapshot, &configuration, OutputId(1), 960),
            None
        );
        assert_eq!(
            horizontal_reorder_positions(&snapshot, &configuration, OutputId(1), 959),
            Some(vec![
                (OutputId(1), Point { x: 0, y: 0 }),
                (OutputId(3), Point { x: 1_920, y: 0 }),
                (OutputId(2), Point { x: 3_840, y: 0 }),
            ])
        );
        assert_eq!(
            horizontal_reorder_positions(&snapshot, &configuration, OutputId(1), 4_800),
            None
        );
        assert_eq!(
            horizontal_reorder_positions(&snapshot, &configuration, OutputId(1), 4_801),
            Some(vec![
                (OutputId(3), Point { x: 0, y: 0 }),
                (OutputId(2), Point { x: 1_920, y: 0 }),
                (OutputId(1), Point { x: 3_840, y: 0 }),
            ])
        );
    }

    #[test]
    fn horizontal_reorder_only_moves_the_overlapping_row_and_preserves_y() {
        let snapshot = snapshot(4);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .position = Point { x: 0, y: 100 };
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 1_920, y: 0 };
        configuration
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .position = Point { x: 0, y: 2_000 };
        configuration
            .outputs
            .get_mut(&OutputId(4))
            .unwrap()
            .position = Point { x: 1_920, y: 2_000 };

        assert_eq!(
            horizontal_reorder_positions(&snapshot, &configuration, OutputId(1), 2_881),
            Some(vec![
                (OutputId(2), Point { x: 0, y: 0 }),
                (OutputId(1), Point { x: 1_920, y: 100 }),
            ])
        );
    }

    #[test]
    fn horizontal_reorder_uses_rotated_fractionally_scaled_widths() {
        let snapshot = snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        {
            let first = configuration.outputs.get_mut(&OutputId(1)).unwrap();
            first.transform = Transform::Rotate90;
            first.scale = Scale::new(1_250).unwrap();
        }
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 864, y: 80 };

        assert_eq!(
            horizontal_reorder_positions(&snapshot, &configuration, OutputId(2), 431),
            Some(vec![
                (OutputId(2), Point { x: 0, y: 80 }),
                (OutputId(1), Point { x: 1_920, y: 0 }),
            ])
        );
    }

    #[test]
    fn horizontal_reorder_ignores_mirror_groups() {
        let snapshot = snapshot(3);
        let configuration = apply_preset(&snapshot, Preset::Mirror).unwrap();

        assert_eq!(
            horizontal_reorder_positions(&snapshot, &configuration, OutputId(1), 10_000),
            None
        );
        assert_eq!(
            horizontal_reorder_positions(&snapshot, &configuration, OutputId(2), 10_000),
            None
        );
    }

    #[test]
    fn mirror_requires_an_explicit_group_of_two_or_more_outputs() {
        let snapshot = snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let error = plan_mirror(
            &snapshot,
            &configuration,
            &MirrorRequest {
                output_ids: vec![OutputId(1)],
                preferred_source: Some(OutputId(1)),
            },
        )
        .unwrap_err();
        assert_eq!(error, MirrorError::TooFewOutputs);
    }

    #[test]
    fn active_mirror_groups_report_sources_and_enabled_members() {
        let snapshot = snapshot(4);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mirror_of = Some(OutputId(1));
        configuration
            .outputs
            .get_mut(&OutputId(4))
            .unwrap()
            .mirror_of = Some(OutputId(3));

        assert_eq!(
            active_mirror_groups(&configuration),
            vec![
                MirrorGroup {
                    source_output: OutputId(1),
                    output_ids: BTreeSet::from([OutputId(1), OutputId(2)]),
                },
                MirrorGroup {
                    source_output: OutputId(3),
                    output_ids: BTreeSet::from([OutputId(3), OutputId(4)]),
                },
            ]
        );
    }

    #[test]
    fn configured_mirror_groups_retain_disabled_sources_and_targets() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mirror_of = Some(OutputId(1));
        configuration
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .mirror_of = Some(OutputId(1));
        configuration.outputs.get_mut(&OutputId(1)).unwrap().enabled = false;
        configuration.outputs.get_mut(&OutputId(3)).unwrap().enabled = false;

        assert_eq!(
            configured_mirror_groups(&configuration),
            vec![MirrorGroup {
                source_output: OutputId(1),
                output_ids: BTreeSet::from([OutputId(1), OutputId(2), OutputId(3)]),
            }]
        );
        assert!(active_mirror_groups(&configuration).is_empty());
    }

    #[test]
    fn unchanged_active_mirror_group_accepts_preexisting_validation_issues() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let target = configuration.outputs.get_mut(&OutputId(2)).unwrap();
        target.mode = None;
        target.mirror_of = Some(OutputId(1));
        let source_position = configuration.outputs[&OutputId(1)].position;
        configuration
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .position = source_position;
        assert!(!validate(&snapshot, &configuration).is_empty());

        let plan = plan_mirror(
            &snapshot,
            &configuration,
            &MirrorRequest {
                output_ids: vec![OutputId(1), OutputId(2)],
                preferred_source: Some(OutputId(1)),
            },
        )
        .unwrap();

        assert_eq!(plan.configuration, configuration);
    }

    #[test]
    fn mirror_can_add_an_output_when_an_existing_target_has_no_reported_mode() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let target = configuration.outputs.get_mut(&OutputId(2)).unwrap();
        target.mode = None;
        target.mirror_of = Some(OutputId(1));

        let plan = plan_mirror(
            &snapshot,
            &configuration,
            &MirrorRequest {
                output_ids: vec![OutputId(1), OutputId(2), OutputId(3)],
                preferred_source: Some(OutputId(1)),
            },
        )
        .unwrap();

        assert_eq!(plan.configuration.outputs[&OutputId(2)].mode, None);
        assert_eq!(
            plan.configuration.outputs[&OutputId(3)].mirror_of,
            Some(OutputId(1))
        );
    }

    #[test]
    fn mirror_rejects_duplicate_unknown_disabled_and_invalid_source_outputs() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let request = |output_ids, preferred_source| MirrorRequest {
            output_ids,
            preferred_source,
        };

        assert_eq!(
            plan_mirror(
                &snapshot,
                &configuration,
                &request(vec![OutputId(1), OutputId(1)], Some(OutputId(1)))
            ),
            Err(MirrorError::DuplicateOutput(OutputId(1)))
        );
        assert_eq!(
            plan_mirror(
                &snapshot,
                &configuration,
                &request(vec![OutputId(1), OutputId(99)], Some(OutputId(1)))
            ),
            Err(MirrorError::UnknownOutput(OutputId(99)))
        );
        configuration.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;
        assert_eq!(
            plan_mirror(
                &snapshot,
                &configuration,
                &request(vec![OutputId(1), OutputId(2)], Some(OutputId(1)))
            ),
            Err(MirrorError::DisabledOutput(OutputId(2)))
        );
        configuration.outputs.get_mut(&OutputId(2)).unwrap().enabled = true;
        assert_eq!(
            plan_mirror(
                &snapshot,
                &configuration,
                &request(vec![OutputId(1), OutputId(2)], Some(OutputId(3)))
            ),
            Err(MirrorError::InvalidSource(OutputId(3)))
        );
    }

    #[test]
    fn mirror_requires_global_and_per_output_protocol_capabilities() {
        let mut snapshot = snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let request = MirrorRequest {
            output_ids: vec![OutputId(1), OutputId(2)],
            preferred_source: Some(OutputId(1)),
        };
        snapshot.capabilities.explicit_mirroring = Capability::Unsupported("fixture");
        assert_eq!(
            plan_mirror(&snapshot, &configuration, &request),
            Err(MirrorError::UnsupportedMirroring)
        );

        snapshot.capabilities.explicit_mirroring = Capability::Supported(());
        snapshot
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .capabilities
            .explicit_mirroring = Capability::Unsupported("fixture");
        assert_eq!(
            plan_mirror(&snapshot, &configuration, &request),
            Err(MirrorError::UnsupportedOutput(OutputId(2)))
        );
    }

    #[test]
    fn mirror_rejects_partial_changes_to_an_existing_group() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mirror_of = Some(OutputId(1));

        assert_eq!(
            plan_mirror(
                &snapshot,
                &configuration,
                &MirrorRequest {
                    output_ids: vec![OutputId(2), OutputId(3)],
                    preferred_source: Some(OutputId(2)),
                },
            ),
            Err(MirrorError::PartialExistingGroup)
        );
    }

    #[test]
    fn mirror_preserves_independent_60_and_144_hz_modes() {
        let mut snapshot = snapshot(2);
        let laptop = snapshot.outputs.get_mut(&OutputId(1)).unwrap();
        laptop.modes = vec![DisplayMode {
            id: ModeId(11),
            size: PixelSize {
                width: 1_920,
                height: 1_080,
            },
            refresh_millihz: 144_000,
            preferred: true,
        }];
        laptop.current_mode = Some(ModeId(11));
        let external = snapshot.outputs.get_mut(&OutputId(2)).unwrap();
        external.modes = vec![DisplayMode {
            id: ModeId(22),
            size: PixelSize {
                width: 1_920,
                height: 1_080,
            },
            refresh_millihz: 59_950,
            preferred: true,
        }];
        external.current_mode = Some(ModeId(22));

        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let plan = plan_mirror(
            &snapshot,
            &configuration,
            &MirrorRequest {
                output_ids: vec![OutputId(1), OutputId(2)],
                preferred_source: Some(OutputId(1)),
            },
        )
        .unwrap();

        assert_eq!(
            plan.configuration.outputs[&OutputId(1)].mode,
            Some(ModeId(11))
        );
        assert_eq!(
            plan.configuration.outputs[&OutputId(2)].mode,
            Some(ModeId(22))
        );
        assert_eq!(
            plan.configuration.xwayland_primary,
            configuration.xwayland_primary
        );
        assert!(validate(&snapshot, &plan.configuration).is_empty());
    }

    #[test]
    fn mirror_uses_requested_source_and_preserves_unrelated_outputs() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration.xwayland_primary = Some(OutputId(3));
        configuration.outputs.get_mut(&OutputId(2)).unwrap().scale = Scale::new(1_250).unwrap();
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .transform = Transform::Rotate90;
        let unrelated = configuration.outputs[&OutputId(1)].clone();
        let plan = plan_mirror(
            &snapshot,
            &configuration,
            &MirrorRequest {
                output_ids: vec![OutputId(2), OutputId(3)],
                preferred_source: Some(OutputId(2)),
            },
        )
        .unwrap();

        assert_eq!(plan.configuration.outputs[&OutputId(1)], unrelated);
        assert_eq!(plan.configuration.outputs[&OutputId(2)].mirror_of, None);
        assert_eq!(
            plan.configuration.outputs[&OutputId(3)].mirror_of,
            Some(OutputId(2))
        );
        assert_eq!(
            plan.configuration.outputs[&OutputId(3)].scale,
            configuration.outputs[&OutputId(3)].scale
        );
        assert_eq!(
            plan.configuration.outputs[&OutputId(3)].transform,
            configuration.outputs[&OutputId(3)].transform
        );
        assert_eq!(
            plan.configuration.outputs[&OutputId(3)].position,
            configuration.outputs[&OutputId(3)].position
        );
        assert_eq!(plan.configuration.xwayland_primary, Some(OutputId(3)));
    }

    #[test]
    fn extend_only_removes_mirror_relationships() {
        let snapshot = snapshot(3);
        let mirrored = apply_preset(&snapshot, Preset::Mirror).unwrap();
        let extended = extend_configuration(&snapshot, &mirrored).unwrap();
        for (&id, output) in &extended.outputs {
            let mut expected = mirrored.outputs[&id].clone();
            expected.mirror_of = None;
            assert_eq!(*output, expected);
        }
        assert_eq!(extended.xwayland_primary, mirrored.xwayland_primary);
    }

    #[test]
    fn extend_restores_a_preferred_mode_hidden_by_mirroring() {
        let mut snapshot = snapshot(2);
        let target = snapshot.outputs.get_mut(&OutputId(2)).unwrap();
        target.current_mode = None;
        target.mirroring = Some(OutputId(1));
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);

        let extended = extend_configuration(&snapshot, &configuration).unwrap();

        assert_eq!(
            extended.outputs[&OutputId(2)].mode,
            snapshot.outputs[&OutputId(2)]
                .modes
                .iter()
                .find(|mode| mode.preferred)
                .map(|mode| mode.id)
        );
        assert!(
            extended
                .outputs
                .values()
                .all(|output| output.mirror_of.is_none())
        );
        assert!(validate(&snapshot, &extended).is_empty());
    }

    #[test]
    fn extend_moves_an_overlapping_mirror_target_beside_the_layout() {
        let mut snapshot = snapshot(2);
        let source_position = snapshot.outputs[&OutputId(1)].position;
        let target = snapshot.outputs.get_mut(&OutputId(2)).unwrap();
        target.position = source_position;
        target.current_mode = None;
        target.mirroring = Some(OutputId(1));
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);

        let extended = extend_configuration(&snapshot, &configuration).unwrap();

        assert_eq!(
            extended.outputs[&OutputId(2)].position,
            Point { x: 1_920, y: 0 }
        );
        assert!(validate(&snapshot, &extended).is_empty());
    }

    #[test]
    fn extend_rejects_a_target_without_any_available_mode() {
        let mut snapshot = snapshot(2);
        let target = snapshot.outputs.get_mut(&OutputId(2)).unwrap();
        target.modes.clear();
        target.current_mode = None;
        target.mirroring = Some(OutputId(1));
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);

        assert_eq!(
            extend_configuration(&snapshot, &configuration),
            Err(ValidationIssue::MissingMode(OutputId(2)))
        );
    }

    #[test]
    fn validation_accepts_mirror_group_with_independent_modes() {
        let mut snapshot = snapshot(2);
        snapshot.outputs.get_mut(&OutputId(2)).unwrap().modes = vec![DisplayMode {
            id: ModeId(3),
            size: PixelSize {
                width: 1_280,
                height: 720,
            },
            refresh_millihz: 60_000,
            preferred: true,
        }];
        snapshot.outputs.get_mut(&OutputId(2)).unwrap().current_mode = Some(ModeId(3));
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mirror_of = Some(OutputId(1));
        assert!(validate(&snapshot, &configuration).is_empty());
    }

    #[test]
    fn validation_allows_a_mirror_target_without_a_reported_mode() {
        let snapshot = snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let target = configuration.outputs.get_mut(&OutputId(2)).unwrap();
        target.mode = None;
        target.mirror_of = Some(OutputId(1));

        assert!(validate(&snapshot, &configuration).is_empty());
    }

    #[test]
    fn validation_still_requires_a_mode_for_an_independent_output() {
        let snapshot = snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration.outputs.get_mut(&OutputId(1)).unwrap().mode = None;

        assert!(
            validate(&snapshot, &configuration)
                .contains(&ValidationIssue::MissingMode(OutputId(1)))
        );
    }

    #[test]
    fn validation_rejects_an_unknown_mode_even_on_a_mirror_target() {
        let snapshot = snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let target = configuration.outputs.get_mut(&OutputId(2)).unwrap();
        target.mode = Some(ModeId(99));
        target.mirror_of = Some(OutputId(1));

        assert!(
            validate(&snapshot, &configuration).contains(&ValidationIssue::UnsupportedMode {
                output: OutputId(2),
                mode: ModeId(99),
            })
        );
    }

    #[test]
    fn rotated_mixed_scale_outputs_use_logical_geometry() {
        let snapshot = snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        {
            let second = configuration.outputs.get_mut(&OutputId(2)).unwrap();
            second.transform = Transform::Rotate90;
            second.scale = Scale::new(1_250).unwrap();
            second.position = Point { x: 1_920, y: 0 };
        }
        assert!(validate(&snapshot, &configuration).is_empty());
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 1_000, y: 0 };
        assert!(
            validate(&snapshot, &configuration)
                .iter()
                .any(|issue| matches!(issue, ValidationIssue::Overlap(_, _)))
        );
    }

    #[test]
    fn identification_numbers_include_disabled_outputs() {
        let mut snapshot = snapshot(3);
        snapshot.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;

        assert_eq!(display_number(&snapshot, OutputId(1)), Some(1));
        assert_eq!(display_number(&snapshot, OutputId(3)), Some(3));
        assert_eq!(display_number(&snapshot, OutputId(99)), None);
    }
}
