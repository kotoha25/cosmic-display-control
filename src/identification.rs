// SPDX-License-Identifier: MPL-2.0

//! Wayland output matching and short-lived display identification surfaces.

use cosmic::app::Task;
use cosmic::iced::event::wayland::OutputEvent;
use cosmic::iced::platform_specific::runtime::wayland::layer_surface::{
    IcedOutput, SctkLayerSurfaceSettings,
};
use cosmic::iced::platform_specific::shell::commands::layer_surface::{
    Anchor, KeyboardInteractivity, Layer,
};
use cosmic::iced::{Background, Border, Color, Length, window};
use cosmic::widget;
use wayland_client::{Proxy, protocol::wl_output::WlOutput};

use crate::domain::{
    DisplayConfiguration, ObservedSnapshot, OutputId, active_mirror_groups, display_number,
};

pub const IDENTIFICATION_DURATION: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Debug, Clone)]
struct RegisteredOutput {
    output: WlOutput,
    connector: Option<String>,
}

#[derive(Debug, Default)]
pub struct WaylandOutputRegistry {
    outputs: Vec<RegisteredOutput>,
}

#[derive(Debug, Clone)]
pub struct IdentificationTarget {
    pub output: WlOutput,
    pub numbers: Vec<usize>,
    pub connector: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdentificationError {
    #[error("Wayland output information is incomplete for: {0}")]
    Unmatched(String),
}

impl WaylandOutputRegistry {
    /// Updates the application connection's output inventory.
    ///
    /// Returns the removed connector, when it was known, so any surface tied
    /// to that output can be destroyed immediately.
    pub fn handle(&mut self, event: OutputEvent, output: WlOutput) -> Option<String> {
        match event {
            OutputEvent::Created(info) => {
                self.upsert(output, info.and_then(|info| info.name));
                None
            }
            OutputEvent::InfoUpdate(info) => {
                self.upsert(output, info.name);
                None
            }
            OutputEvent::Removed => {
                let index = self
                    .outputs
                    .iter()
                    .position(|registered| registered.output == output)?;
                self.outputs.remove(index).connector
            }
        }
    }

    pub fn targets(
        &self,
        snapshot: &ObservedSnapshot,
    ) -> Result<Vec<IdentificationTarget>, IdentificationError> {
        let connectors: Vec<_> = self
            .outputs
            .iter()
            .map(|registered| {
                registered
                    .output
                    .is_alive()
                    .then_some(registered.connector.as_deref())
                    .flatten()
            })
            .collect();
        let matches = match_active_outputs(snapshot, &connectors)?;
        Ok(matches
            .into_iter()
            .map(|matched| IdentificationTarget {
                output: self.outputs[matched.registry_index].output.clone(),
                numbers: matched.numbers,
                connector: matched.connector,
            })
            .collect())
    }

    fn upsert(&mut self, output: WlOutput, connector: Option<String>) {
        if let Some(registered) = self
            .outputs
            .iter_mut()
            .find(|registered| registered.output == output)
        {
            if connector.is_some() {
                registered.connector = connector;
            }
        } else {
            self.outputs.push(RegisteredOutput { output, connector });
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OutputMatch {
    registry_index: usize,
    output_ids: Vec<OutputId>,
    numbers: Vec<usize>,
    connector: String,
}

fn match_active_outputs(
    snapshot: &ObservedSnapshot,
    registered_connectors: &[Option<&str>],
) -> Result<Vec<OutputMatch>, IdentificationError> {
    let mut matches = Vec::new();
    let mut unmatched = Vec::new();
    for output_ids in active_output_groups(snapshot) {
        let mut registry_indices = Vec::new();
        let mut ambiguous = false;
        for output_id in &output_ids {
            let output = &snapshot.outputs[output_id];
            let indices = registered_connectors
                .iter()
                .enumerate()
                .filter_map(|(index, connector)| {
                    (*connector == Some(output.identity.connector.as_str())).then_some(index)
                })
                .collect::<Vec<_>>();
            if indices.len() > 1 {
                ambiguous = true;
            }
            registry_indices.extend(indices);
        }
        registry_indices.sort_unstable();
        registry_indices.dedup();
        let numbers = output_ids
            .iter()
            .filter_map(|&id| display_number(snapshot, id))
            .collect::<Vec<_>>();
        if ambiguous || registry_indices.is_empty() {
            unmatched.extend(
                output_ids
                    .iter()
                    .map(|id| snapshot.outputs[id].identity.connector.clone()),
            );
            continue;
        }
        for registry_index in registry_indices {
            matches.push(OutputMatch {
                registry_index,
                output_ids: output_ids.clone(),
                numbers: numbers.clone(),
                connector: registered_connectors[registry_index]
                    .unwrap_or_default()
                    .to_owned(),
            });
        }
    }
    if unmatched.is_empty() {
        Ok(matches)
    } else {
        Err(IdentificationError::Unmatched(unmatched.join(", ")))
    }
}

fn active_output_groups(snapshot: &ObservedSnapshot) -> Vec<Vec<OutputId>> {
    let configuration = DisplayConfiguration::from_snapshot(snapshot);
    let mirror_groups = active_mirror_groups(&configuration);
    let mut grouped = std::collections::BTreeSet::new();
    let mut groups = Vec::new();
    for id in snapshot
        .outputs
        .iter()
        .filter_map(|(&id, output)| output.enabled.then_some(id))
    {
        if grouped.contains(&id) {
            continue;
        }
        if let Some(group) = mirror_groups
            .iter()
            .find(|group| group.output_ids.contains(&id))
        {
            let output_ids = group.output_ids.iter().copied().collect::<Vec<_>>();
            grouped.extend(output_ids.iter().copied());
            groups.push(output_ids);
        } else {
            grouped.insert(id);
            groups.push(vec![id]);
        }
    }
    groups
}

fn identification_label(numbers: &[usize]) -> String {
    numbers
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(" + ")
}

fn identification_font_size(label: &str) -> u16 {
    match label.chars().count() {
        0..=2 => 112,
        3..=5 => 72,
        6..=9 => 52,
        _ => 40,
    }
}

pub fn show_surface<Message: Send + 'static>(
    id: window::Id,
    target: IdentificationTarget,
) -> Task<Message> {
    let settings_output = target.output;
    let label = identification_label(&target.numbers);
    let font_size = identification_font_size(&label);
    let view_label = label.clone();
    let action = cosmic::surface::action::simple_layer_shell(
        cosmic::surface::action::LiveSettings::default,
        move || SctkLayerSurfaceSettings {
            id,
            layer: Layer::Overlay,
            keyboard_interactivity: KeyboardInteractivity::None,
            input_zone: Some(Vec::new()),
            anchor: Anchor::empty(),
            output: IcedOutput::Output(settings_output.clone()),
            namespace: format!("{}-identify", crate::APP_ID),
            size: Some((Some(240), Some(180))),
            exclusive_zone: -1,
            ..Default::default()
        },
        Some(move || {
            let content: cosmic::Element<'static, cosmic::Action<Message>> = widget::container(
                widget::text::text(view_label.clone())
                    .size(font_size)
                    .font(cosmic::font::bold()),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center(Length::Fill)
            .class(cosmic::style::Container::custom(|_| {
                cosmic::iced::widget::container::Style {
                    text_color: Some(Color::WHITE),
                    background: Some(Background::Color(Color::from_rgba8(18, 18, 20, 0.88))),
                    border: Border {
                        color: Color::from_rgba8(255, 255, 255, 0.18),
                        width: 2.0,
                        radius: 24.0.into(),
                    },
                    ..Default::default()
                }
            }))
            .into();
            content
        }),
    );
    cosmic::surface::surface_task(action)
}

pub fn hide_surface<Message: Send + 'static>(id: window::Id) -> Task<Message> {
    cosmic::surface::surface_task(cosmic::surface::action::destroy_layer_shell(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_outputs_match_exact_connectors_and_keep_snapshot_numbers() {
        let mut snapshot = crate::test_support::snapshot(3);
        snapshot.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;
        let connectors = [Some("eDP-1"), Some("DP-2")];

        let matches = match_active_outputs(&snapshot, &connectors).unwrap();

        assert_eq!(
            matches,
            vec![
                OutputMatch {
                    registry_index: 0,
                    output_ids: vec![OutputId(1)],
                    numbers: vec![1],
                    connector: "eDP-1".into(),
                },
                OutputMatch {
                    registry_index: 1,
                    output_ids: vec![OutputId(3)],
                    numbers: vec![3],
                    connector: "DP-2".into(),
                },
            ]
        );
    }

    #[test]
    fn mirror_group_uses_the_registered_source_for_a_shared_label() {
        let mut snapshot = crate::test_support::snapshot(3);
        snapshot.outputs.get_mut(&OutputId(3)).unwrap().mirroring = Some(OutputId(1));
        let connectors = [Some("eDP-1"), Some("DP-1")];

        let matches = match_active_outputs(&snapshot, &connectors).unwrap();

        assert_eq!(
            matches,
            vec![
                OutputMatch {
                    registry_index: 0,
                    output_ids: vec![OutputId(1), OutputId(3)],
                    numbers: vec![1, 3],
                    connector: "eDP-1".into(),
                },
                OutputMatch {
                    registry_index: 1,
                    output_ids: vec![OutputId(2)],
                    numbers: vec![2],
                    connector: "DP-1".into(),
                },
            ]
        );
    }

    #[test]
    fn mirror_group_can_use_a_registered_target_when_the_source_is_absent() {
        let mut snapshot = crate::test_support::snapshot(2);
        snapshot.outputs.get_mut(&OutputId(2)).unwrap().mirroring = Some(OutputId(1));

        let matches = match_active_outputs(&snapshot, &[Some("DP-1")]).unwrap();

        assert_eq!(
            matches,
            vec![OutputMatch {
                registry_index: 0,
                output_ids: vec![OutputId(1), OutputId(2)],
                numbers: vec![1, 2],
                connector: "DP-1".into(),
            }]
        );
    }

    #[test]
    fn every_registered_member_of_a_mirror_group_gets_the_shared_label() {
        let mut snapshot = crate::test_support::snapshot(2);
        snapshot.outputs.get_mut(&OutputId(2)).unwrap().mirroring = Some(OutputId(1));

        let matches = match_active_outputs(&snapshot, &[Some("eDP-1"), Some("DP-1")]).unwrap();

        assert_eq!(matches.len(), 2);
        assert!(matches.iter().all(|matched| matched.numbers == vec![1, 2]));
    }

    #[test]
    fn shared_identification_labels_are_ordered_and_shrink_to_fit() {
        assert_eq!(identification_label(&[1]), "1");
        assert_eq!(identification_label(&[1, 3]), "1 + 3");
        assert_eq!(identification_label(&[1, 2, 3, 4]), "1 + 2 + 3 + 4");
        assert_eq!(identification_font_size("1"), 112);
        assert_eq!(identification_font_size("1 + 3"), 72);
        assert_eq!(identification_font_size("1 + 2 + 3 + 4"), 40);
    }

    #[test]
    fn missing_or_duplicate_connector_is_rejected() {
        let snapshot = crate::test_support::snapshot(2);

        assert!(matches!(
            match_active_outputs(&snapshot, &[Some("eDP-1")]),
            Err(IdentificationError::Unmatched(_))
        ));
        assert!(matches!(
            match_active_outputs(&snapshot, &[Some("eDP-1"), Some("eDP-1"), Some("DP-1")]),
            Err(IdentificationError::Unmatched(_))
        ));
    }

    #[test]
    fn mirror_group_without_any_registered_member_is_rejected() {
        let mut snapshot = crate::test_support::snapshot(3);
        snapshot.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;
        snapshot.outputs.get_mut(&OutputId(3)).unwrap().mirroring = Some(OutputId(1));

        assert!(matches!(
            match_active_outputs(&snapshot, &[]),
            Err(IdentificationError::Unmatched(_))
        ));
    }
}
