// SPDX-License-Identifier: MPL-2.0

//! Interactive display-arrangement canvas.
// Iced's canvas uses f32 while Wayland logical coordinates are i32. Values are
// bounded by the canvas and saturating domain arithmetic at this UI boundary.
#![allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]

use std::collections::BTreeSet;

use cosmic::iced::advanced::text::{self, Paragraph as _};
use cosmic::iced::mouse;
use cosmic::iced::widget::canvas::{self, Event, Frame, Geometry, Path};
use cosmic::iced::{Color, Pixels, Point as CanvasPoint, Rectangle, Renderer, Size, border};

use crate::app::Message;
use crate::domain::{
    DisplayConfiguration, ObservedOutput, ObservedSnapshot, OutputConfiguration, OutputId,
    OutputKind, Point, configured_mirror_groups, connected_drag_positions, display_number,
    horizontal_reorder_positions, nearest_connected_drag_positions, snap_position,
    vertical_reorder_positions,
};

const PADDING: f32 = 20.0;
const SNAP_THRESHOLD_PX: f32 = 12.0;
const MIN_NAME_TEXT_SIZE: u16 = 10;
const MAX_NAME_TEXT_SIZE: u16 = 16;
const NAME_HORIZONTAL_PADDING: f32 = 16.0;
const AVERAGE_GLYPH_WIDTH_RATIO: f32 = 0.56;
const NAME_HEIGHT_RATIO: f32 = 0.14;
const IDENTIFICATION_TEXT_SIZE: u16 = 28;
const BADGE_WIDTH: f32 = 44.0;
const BADGE_HEIGHT: f32 = 40.0;
const BADGE_RADIUS: f32 = 10.0;
const NUMBER_VERTICAL_OFFSET: f32 = -12.0;
const NAME_VERTICAL_OFFSET: f32 = 20.0;
const CONNECTOR_VERTICAL_OFFSET: f32 = 42.0;
const MAX_CONNECTOR_TEXT_SIZE: u16 = 13;
const SLASH_CONTENT_CLEARANCE: f32 = 2.0;
const DARK_SELECTED_TEXT: Color = Color::from_rgb(0.2, 0.2, 0.2);
const MINIMUM_TEXT_CONTRAST: f32 = 4.5;
const MONITOR_WIDTH_SCALE: f32 = 0.95;
const MONITOR_HEIGHT_SCALE: f32 = 0.98;
const MONITOR_BEZEL_RATIO: f32 = 0.04;
const MIN_MONITOR_BEZEL: f32 = 2.0;
const MAX_MONITOR_BEZEL: f32 = 6.0;
const MONITOR_CHIN_RATIO: f32 = 0.14;
const MIN_MONITOR_CHIN: f32 = 8.0;
const MAX_MONITOR_CHIN: f32 = 22.0;
const MONITOR_CORNER_RATIO: f32 = 0.045;
const MIN_MONITOR_CORNER_RADIUS: f32 = 3.0;
const MAX_MONITOR_CORNER_RADIUS: f32 = 9.0;
const MONITOR_BUTTON_RATIO: f32 = 0.12;
const MIN_MONITOR_BUTTON_RADIUS: f32 = 2.0;
const MAX_MONITOR_BUTTON_RADIUS: f32 = 4.0;

pub struct Arrangement<'a> {
    pub snapshot: &'a ObservedSnapshot,
    pub configuration: &'a DisplayConfiguration,
    pub visibility: OutputVisibility,
    pub selected: Option<OutputId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutputVisibility {
    pub internal: bool,
    pub external: bool,
}

impl OutputVisibility {
    #[cfg(test)]
    pub const ALL: Self = Self {
        internal: true,
        external: true,
    };

    #[must_use]
    pub fn includes(self, kind: OutputKind) -> bool {
        match kind {
            OutputKind::Internal => self.internal,
            OutputKind::External | OutputKind::Unknown => self.external,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DragState {
    output: OutputId,
    cursor_origin: CanvasPoint,
    cursor_position: CanvasPoint,
    logical_origin: Point,
    last_valid_position: Point,
    pending_positions: Option<Vec<(OutputId, Point)>>,
    release_position: Point,
    preview: DragPreview,
    transform: CanvasTransform,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DragPreview {
    Cursor,
    Logical(Point),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct CanvasTransform {
    logical_left: i32,
    logical_top: i32,
    scale_x: f32,
    scale_y: f32,
    origin: CanvasPoint,
}

impl CanvasTransform {
    fn logical_delta(self, from: CanvasPoint, to: CanvasPoint) -> Point {
        Point {
            x: ((to.x - from.x) / self.scale_x).round() as i32,
            y: ((to.y - from.y) / self.scale_y).round() as i32,
        }
    }

    fn logical_point(self, point: CanvasPoint) -> Point {
        Point {
            x: self
                .logical_left
                .saturating_add(((point.x - self.origin.x) / self.scale_x).round() as i32),
            y: self
                .logical_top
                .saturating_add(((point.y - self.origin.y) / self.scale_y).round() as i32),
        }
    }

    fn logical_snap_threshold(self) -> i32 {
        (SNAP_THRESHOLD_PX / self.scale_x.min(self.scale_y).max(0.01)).ceil() as i32
    }
}

fn store_valid_drag_candidate(drag: &mut DragState, positions: Option<Vec<(OutputId, Point)>>) {
    if let Some(position) = positions
        .as_ref()
        .and_then(|positions| positions.iter().find(|(id, _)| *id == drag.output))
        .map(|(_, position)| *position)
    {
        drag.last_valid_position = position;
    }
    drag.pending_positions = positions;
}

fn repositions_fixed_outputs(
    configuration: &DisplayConfiguration,
    moving: OutputId,
    positions: &[(OutputId, Point)],
) -> bool {
    let mut common_translation = None;
    configuration
        .outputs
        .iter()
        .filter(|(id, output)| **id != moving && output.enabled && output.mirror_of.is_none())
        .any(|(&id, output)| {
            let Some((_, candidate)) = positions.iter().find(|(candidate, _)| *candidate == id)
            else {
                return true;
            };
            let translation = Point {
                x: candidate.x.saturating_sub(output.position.x),
                y: candidate.y.saturating_sub(output.position.y),
            };
            if let Some(common) = common_translation {
                translation != common
            } else {
                common_translation = Some(translation);
                false
            }
        })
}

impl canvas::Program<Message, cosmic::Theme> for Arrangement<'_> {
    type State = Option<DragState>;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        self.cancel_hidden_drag(state);
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let cursor_position = cursor.position_in(bounds)?;
                let transform = self.canvas_transform(bounds);
                let output = self
                    .screen_rects(transform)
                    .into_iter()
                    .rev()
                    .find(|(_, rectangle)| rectangle.contains(cursor_position))?
                    .0;
                if !self
                    .configuration
                    .outputs
                    .get(&output)
                    .is_some_and(|configured| configured.enabled)
                {
                    return Some(canvas::Action::publish(Message::Select(output)).and_capture());
                }
                let logical_origin = self.configuration.outputs.get(&output)?.position;
                *state = Some(DragState {
                    output,
                    cursor_origin: cursor_position,
                    cursor_position,
                    logical_origin,
                    last_valid_position: logical_origin,
                    pending_positions: None,
                    release_position: logical_origin,
                    preview: DragPreview::Cursor,
                    transform,
                });
                Some(canvas::Action::publish(Message::Select(output)).and_capture())
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                let cursor_position = cursor.position_in(bounds)?;
                let drag = state.as_mut()?;
                drag.cursor_position = cursor_position;
                let candidate = self.drag_candidate(drag, cursor_position);
                store_valid_drag_candidate(drag, candidate);
                Some(canvas::Action::request_redraw().and_capture())
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                state.take().map(|drag| {
                    let positions = drag.pending_positions.or_else(|| {
                        (drag.release_position != drag.logical_origin)
                            .then(|| {
                                nearest_connected_drag_positions(
                                    self.snapshot,
                                    self.configuration,
                                    drag.output,
                                    drag.release_position,
                                )
                            })
                            .flatten()
                    });
                    positions.map_or_else(
                        || canvas::Action::request_redraw().and_capture(),
                        |positions| {
                            canvas::Action::publish(Message::Arrange(positions)).and_capture()
                        },
                    )
                })
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        theme: &cosmic::Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let canvas_background: Color = theme.cosmic().bg_component_color().into();
        frame.fill_rectangle(CanvasPoint::ORIGIN, bounds.size(), canvas_background);
        let accent: Color = theme.cosmic().accent.base.into();
        let badge_background: Color = theme.cosmic().bg_color().into();
        let transform = state
            .as_ref()
            .map_or_else(|| self.canvas_transform(bounds), |drag| drag.transform);
        for (id, rectangle) in self.screen_rects_with_preview(transform, state.as_ref()) {
            let members = self.visual_members(id);
            let (selected, primary) =
                monitor_visual_state(self.selected, self.configuration.xwayland_primary, &members);
            let enabled = members.iter().any(|member| {
                self.configuration
                    .outputs
                    .get(member)
                    .is_some_and(|configured| configured.enabled)
            });
            let geometry = monitor_geometry(rectangle);
            let colors = if enabled {
                monitor_colors(selected, accent)
            } else {
                disabled_monitor_colors(selected)
            };
            let badge_colors = if enabled {
                identification_badge_colors(badge_background)
            } else {
                identification_badge_colors(grayscale_color(badge_background))
            };
            let monitor = Path::rounded_rectangle(
                geometry.outer.position(),
                geometry.outer.size(),
                border::radius(geometry.corner_radius),
            );
            frame.fill(&monitor, colors.frame);
            frame.fill(
                &Path::rounded_rectangle(
                    geometry.screen.position(),
                    geometry.screen.size(),
                    border::radius(geometry.screen_corner_radius),
                ),
                colors.screen,
            );
            frame.fill(
                &Path::circle(geometry.button_center, geometry.button_radius),
                colors.button,
            );
            let (name, connector) = display_card_text(&self.snapshot.outputs[&id]);
            let center = geometry.screen.center();
            let identification = display_number_label(self.snapshot, &members);
            let badge = identification_badge(center, &identification, geometry.screen.width);
            let identification_size = identification_text_size(&identification, geometry.screen);
            let labels = display_labels(name, connector, identification, geometry.screen);
            if !enabled {
                let obstacles = display_content_obstacles(geometry.screen, badge, &labels);
                let slash = disabled_slash_geometry(geometry.screen, &obstacles);
                for segment in [slash.leading, slash.trailing] {
                    frame.stroke(
                        &Path::line(segment.start, segment.end),
                        canvas::Stroke::default()
                            .with_color(colors.slash)
                            .with_width(slash.width),
                    );
                }
            }
            frame.fill(
                &Path::rounded_rectangle(
                    badge.position(),
                    badge.size(),
                    border::radius(BADGE_RADIUS),
                ),
                badge_colors.background,
            );
            if primary {
                frame.fill(&primary_crown(geometry.screen), colors.label);
            }
            for label in labels {
                frame.fill_text(canvas::Text {
                    content: label.content,
                    position: CanvasPoint::new(center.x, center.y + label.vertical_offset),
                    color: if label.is_number {
                        badge_colors.text
                    } else {
                        colors.label
                    },
                    size: f32::from(label.size).into(),
                    align_x: cosmic::iced::alignment::Horizontal::Center.into(),
                    align_y: cosmic::iced::alignment::Vertical::Center,
                    ..canvas::Text::default()
                });
            }
            for slash in disabled_identification_slashes(
                self.snapshot,
                self.configuration,
                &members,
                badge,
                identification_size,
            ) {
                frame.stroke(
                    &Path::line(slash.start, slash.end),
                    canvas::Stroke::default()
                        .with_color(badge_colors.text)
                        .with_width(2.5),
                );
            }
        }
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if state.is_some() {
            mouse::Interaction::Grabbing
        } else if let Some(output) = cursor.position_in(bounds).and_then(|position| {
            self.screen_rects(self.canvas_transform(bounds))
                .iter()
                .rev()
                .find_map(|(id, rectangle)| rectangle.contains(position).then_some(*id))
        }) {
            if self
                .configuration
                .outputs
                .get(&output)
                .is_some_and(|configured| configured.enabled)
            {
                mouse::Interaction::Grab
            } else {
                mouse::Interaction::Pointer
            }
        } else {
            mouse::Interaction::default()
        }
    }
}

impl Arrangement<'_> {
    fn cancel_hidden_drag(&self, state: &mut Option<DragState>) {
        if state
            .as_ref()
            .is_some_and(|drag| !self.visual_output_visible(drag.output))
        {
            *state = None;
        }
    }

    fn drag_candidate(
        &self,
        drag: &mut DragState,
        cursor_position: CanvasPoint,
    ) -> Option<Vec<(OutputId, Point)>> {
        let logical_cursor = drag.transform.logical_point(cursor_position);
        let delta = drag
            .transform
            .logical_delta(drag.cursor_origin, cursor_position);
        let proposed = Point {
            x: drag.logical_origin.x.saturating_add(delta.x),
            y: drag.logical_origin.y.saturating_add(delta.y),
        };
        let raw_constrained = constrain_drag_position(
            self.snapshot,
            self.configuration,
            drag.output,
            drag.release_position,
            proposed,
        );
        let raw_positions = connected_drag_positions(
            self.snapshot,
            self.configuration,
            drag.output,
            raw_constrained,
        );
        let snapped = snap_position(
            self.snapshot,
            self.configuration,
            drag.output,
            proposed,
            drag.transform.logical_snap_threshold(),
        );
        let constrained = constrain_drag_position(
            self.snapshot,
            self.configuration,
            drag.output,
            drag.release_position,
            snapped,
        );
        let reordered = horizontal_reorder_positions(
            self.snapshot,
            self.configuration,
            drag.output,
            logical_cursor.x,
        )
        .or_else(|| {
            vertical_reorder_positions(
                self.snapshot,
                self.configuration,
                drag.output,
                logical_cursor.y,
            )
        });
        let raw_repositions_fixed = raw_positions.as_ref().is_some_and(|positions| {
            repositions_fixed_outputs(self.configuration, drag.output, positions)
        });
        drag.release_position = if raw_repositions_fixed {
            raw_constrained
        } else {
            constrained
        };
        drag.preview = if constrained == proposed {
            DragPreview::Cursor
        } else {
            DragPreview::Logical(constrained)
        };
        reordered.or_else(|| {
            if raw_repositions_fixed {
                raw_positions
            } else {
                connected_drag_positions(
                    self.snapshot,
                    self.configuration,
                    drag.output,
                    constrained,
                )
            }
        })
    }

    fn logical_bounds(&self) -> (i32, i32, i32, i32) {
        let mut rectangles = self.logical_rects().into_iter();
        let Some((_, first)) = rectangles.next() else {
            return (0, 0, 1, 1);
        };
        rectangles.fold(
            (
                first.x,
                first.y,
                first.x + first.width,
                first.y + first.height,
            ),
            |(left, top, right, bottom), (_, rectangle)| {
                (
                    left.min(rectangle.x),
                    top.min(rectangle.y),
                    right.max(rectangle.x + rectangle.width),
                    bottom.max(rectangle.y + rectangle.height),
                )
            },
        )
    }

    fn canvas_transform(&self, bounds: Rectangle) -> CanvasTransform {
        let (left, top, right, bottom) = self.logical_bounds();
        let width = (right - left).max(1) as f32;
        let height = (bottom - top).max(1) as f32;
        let base_scale = ((bounds.width - PADDING * 2.0) / width)
            .min((bounds.height - PADDING * 2.0) / height)
            .max(0.01);
        let scale_x = base_scale * MONITOR_WIDTH_SCALE;
        let scale_y = base_scale * MONITOR_HEIGHT_SCALE;
        let layout_width = (right - left) as f32 * scale_x;
        let layout_height = (bottom - top) as f32 * scale_y;
        let origin = CanvasPoint::new(
            (bounds.width - layout_width) / 2.0,
            (bounds.height - layout_height) / 2.0,
        );
        CanvasTransform {
            logical_left: left,
            logical_top: top,
            scale_x,
            scale_y,
            origin,
        }
    }

    fn screen_rects(&self, transform: CanvasTransform) -> Vec<(OutputId, Rectangle)> {
        self.screen_rects_with_preview(transform, None)
    }

    fn screen_rects_with_preview(
        &self,
        transform: CanvasTransform,
        drag: Option<&DragState>,
    ) -> Vec<(OutputId, Rectangle)> {
        let mut rectangles = self
            .logical_rects()
            .into_iter()
            .filter(|(id, _)| self.visual_output_visible(*id))
            .map(|(id, rectangle)| {
                let mut screen_rectangle = Rectangle {
                    x: transform.origin.x
                        + (rectangle.x - transform.logical_left) as f32 * transform.scale_x,
                    y: transform.origin.y
                        + (rectangle.y - transform.logical_top) as f32 * transform.scale_y,
                    width: rectangle.width as f32 * transform.scale_x,
                    height: rectangle.height as f32 * transform.scale_y,
                };
                if let Some(drag) = drag.filter(|drag| drag.output == id) {
                    match drag.preview {
                        DragPreview::Cursor => {
                            screen_rectangle.x += drag.cursor_position.x - drag.cursor_origin.x;
                            screen_rectangle.y += drag.cursor_position.y - drag.cursor_origin.y;
                        }
                        DragPreview::Logical(position) => {
                            screen_rectangle.x +=
                                (position.x - drag.logical_origin.x) as f32 * transform.scale_x;
                            screen_rectangle.y +=
                                (position.y - drag.logical_origin.y) as f32 * transform.scale_y;
                        }
                    }
                }
                (id, screen_rectangle)
            })
            .collect::<Vec<_>>();
        if let Some(index) =
            drag.and_then(|drag| rectangles.iter().position(|(id, _)| *id == drag.output))
        {
            let dragged = rectangles.remove(index);
            rectangles.push(dragged);
        }
        rectangles
    }

    fn logical_rects(&self) -> Vec<(OutputId, LogicalRectangle)> {
        self.visual_outputs()
            .into_iter()
            .filter_map(|(id, _)| {
                let configured = self.configuration.outputs.get(&id)?;
                let observed = self.snapshot.outputs.get(&id)?;
                logical_rectangle(observed, configured).map(|rectangle| (id, rectangle))
            })
            .collect()
    }

    fn visual_outputs(&self) -> Vec<(OutputId, BTreeSet<OutputId>)> {
        let mirror_groups = configured_mirror_groups(self.configuration);
        let mut emitted = BTreeSet::new();
        let mut outputs = Vec::new();
        for &id in self.configuration.outputs.keys() {
            if emitted.contains(&id) {
                continue;
            }
            if let Some(group) = mirror_groups
                .iter()
                .find(|group| group.output_ids.contains(&id))
            {
                emitted.extend(group.output_ids.iter().copied());
                outputs.push((group.source_output, group.output_ids.clone()));
            } else {
                emitted.insert(id);
                outputs.push((id, BTreeSet::from([id])));
            }
        }
        outputs
    }

    fn visual_members(&self, representative: OutputId) -> BTreeSet<OutputId> {
        self.visual_outputs()
            .into_iter()
            .find_map(|(id, members)| (id == representative).then_some(members))
            .unwrap_or_else(|| BTreeSet::from([representative]))
    }

    fn visual_output_visible(&self, representative: OutputId) -> bool {
        self.visual_members(representative).iter().any(|id| {
            self.snapshot
                .outputs
                .get(id)
                .is_some_and(|output| self.visibility.includes(output.kind))
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LogicalRectangle {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl LogicalRectangle {
    fn at(self, position: Point) -> Self {
        Self {
            x: position.x,
            y: position.y,
            ..self
        }
    }

    fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }

    fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }

    fn overlaps(self, other: Self) -> bool {
        self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }
}

#[derive(Debug, Clone, Copy)]
enum DragAxis {
    Horizontal,
    Vertical,
}

fn constrain_drag_position(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    moving: OutputId,
    previous: Point,
    proposed: Point,
) -> Point {
    let Some(configured) = configuration.outputs.get(&moving) else {
        return previous;
    };
    if configured.mirror_of.is_some()
        || configuration
            .outputs
            .values()
            .any(|output| output.enabled && output.mirror_of == Some(moving))
    {
        return proposed;
    }
    let Some(shape) = snapshot
        .outputs
        .get(&moving)
        .and_then(|observed| logical_rectangle(observed, configured))
    else {
        return previous;
    };
    let obstacles: Vec<_> = configuration
        .outputs
        .iter()
        .filter(|(id, output)| **id != moving && output.enabled && output.mirror_of.is_none())
        .filter_map(|(id, output)| {
            snapshot
                .outputs
                .get(id)
                .and_then(|observed| logical_rectangle(observed, output))
        })
        .collect();
    let delta_x = proposed.x.saturating_sub(previous.x);
    let delta_y = proposed.y.saturating_sub(previous.y);
    let axes = if delta_x.unsigned_abs() >= delta_y.unsigned_abs() {
        [DragAxis::Horizontal, DragAxis::Vertical]
    } else {
        [DragAxis::Vertical, DragAxis::Horizontal]
    };
    let mut accepted = previous;
    for axis in axes {
        accepted = constrain_axis(shape, &obstacles, accepted, proposed, axis);
    }
    if obstacles
        .iter()
        .any(|obstacle| shape.at(accepted).overlaps(*obstacle))
    {
        previous
    } else {
        accepted
    }
}

fn constrain_axis(
    shape: LogicalRectangle,
    obstacles: &[LogicalRectangle],
    current: Point,
    proposed: Point,
    axis: DragAxis,
) -> Point {
    let current_rect = shape.at(current);
    match axis {
        DragAxis::Horizontal => {
            let mut accepted_x = proposed.x;
            if proposed.x > current.x {
                for obstacle in obstacles {
                    let overlaps_vertically =
                        current_rect.y < obstacle.bottom() && current_rect.bottom() > obstacle.y;
                    let crosses_edge = current_rect.right() <= obstacle.x
                        && proposed.x.saturating_add(shape.width) > obstacle.x;
                    if overlaps_vertically && crosses_edge {
                        accepted_x = accepted_x.min(obstacle.x.saturating_sub(shape.width));
                    }
                }
            } else if proposed.x < current.x {
                for obstacle in obstacles {
                    let overlaps_vertically =
                        current_rect.y < obstacle.bottom() && current_rect.bottom() > obstacle.y;
                    let crosses_edge =
                        current_rect.x >= obstacle.right() && proposed.x < obstacle.right();
                    if overlaps_vertically && crosses_edge {
                        accepted_x = accepted_x.max(obstacle.right());
                    }
                }
            }
            Point {
                x: accepted_x,
                y: current.y,
            }
        }
        DragAxis::Vertical => {
            let mut accepted_y = proposed.y;
            if proposed.y > current.y {
                for obstacle in obstacles {
                    let overlaps_horizontally =
                        current_rect.x < obstacle.right() && current_rect.right() > obstacle.x;
                    let crosses_edge = current_rect.bottom() <= obstacle.y
                        && proposed.y.saturating_add(shape.height) > obstacle.y;
                    if overlaps_horizontally && crosses_edge {
                        accepted_y = accepted_y.min(obstacle.y.saturating_sub(shape.height));
                    }
                }
            } else if proposed.y < current.y {
                for obstacle in obstacles {
                    let overlaps_horizontally =
                        current_rect.x < obstacle.right() && current_rect.right() > obstacle.x;
                    let crosses_edge =
                        current_rect.y >= obstacle.bottom() && proposed.y < obstacle.bottom();
                    if overlaps_horizontally && crosses_edge {
                        accepted_y = accepted_y.max(obstacle.bottom());
                    }
                }
            }
            Point {
                x: current.x,
                y: accepted_y,
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct DisplayLabel {
    content: String,
    size: u16,
    vertical_offset: f32,
    is_number: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct MonitorGeometry {
    outer: Rectangle,
    screen: Rectangle,
    button_center: CanvasPoint,
    button_radius: f32,
    corner_radius: f32,
    screen_corner_radius: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SlashGeometry {
    leading: LineSegment,
    trailing: LineSegment,
    width: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct LineSegment {
    start: CanvasPoint,
    end: CanvasPoint,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct MonitorColors {
    frame: Color,
    screen: Color,
    button: Color,
    label: Color,
    slash: Color,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct IdentificationBadgeColors {
    background: Color,
    text: Color,
}

fn monitor_geometry(outer: Rectangle) -> MonitorGeometry {
    let shortest_side = outer.width.min(outer.height);
    let bezel = (shortest_side * MONITOR_BEZEL_RATIO)
        .clamp(MIN_MONITOR_BEZEL, MAX_MONITOR_BEZEL)
        .min(shortest_side * 0.2);
    let chin = (outer.height * MONITOR_CHIN_RATIO)
        .clamp(MIN_MONITOR_CHIN, MAX_MONITOR_CHIN)
        .min(outer.height * 0.35);
    let corner_radius = (shortest_side * MONITOR_CORNER_RATIO)
        .clamp(MIN_MONITOR_CORNER_RADIUS, MAX_MONITOR_CORNER_RADIUS)
        .min(shortest_side * 0.5);
    let screen = Rectangle {
        x: outer.x + bezel,
        y: outer.y + bezel,
        width: (outer.width - bezel * 2.0).max(1.0),
        height: (outer.height - chin - bezel).max(1.0),
    };
    let screen_corner_radius = (corner_radius - bezel * 0.35)
        .max(1.0)
        .min(screen.width.min(screen.height) * 0.5);
    let button_radius = (chin * MONITOR_BUTTON_RATIO)
        .clamp(MIN_MONITOR_BUTTON_RADIUS, MAX_MONITOR_BUTTON_RADIUS)
        .min(chin * 0.25);
    MonitorGeometry {
        outer,
        screen,
        button_center: CanvasPoint::new(outer.center().x, outer.y + outer.height - chin / 2.0),
        button_radius,
        corner_radius,
        screen_corner_radius,
    }
}

fn disabled_slash_geometry(screen: Rectangle, obstacles: &[Rectangle]) -> SlashGeometry {
    let shortest_side = screen.width.min(screen.height);
    let width = (shortest_side * 0.06)
        .clamp(3.0, 8.0)
        .min(shortest_side * 0.2);
    let inset = (shortest_side * 0.1)
        .clamp(width / 2.0, 12.0)
        .min(shortest_side / 3.0);
    let start = CanvasPoint::new(screen.x + inset, screen.y + screen.height - inset);
    let end = CanvasPoint::new(screen.x + screen.width - inset, screen.y + inset);
    let clearance = width / 2.0 + SLASH_CONTENT_CLEARANCE;
    let gap = obstacles
        .iter()
        .filter_map(|obstacle| {
            line_rectangle_interval(
                start,
                end,
                Rectangle {
                    x: obstacle.x - clearance,
                    y: obstacle.y - clearance,
                    width: obstacle.width + clearance * 2.0,
                    height: obstacle.height + clearance * 2.0,
                },
            )
        })
        .fold(None, |gap, (enter, exit)| {
            Some(gap.map_or((enter, exit), |(start, end): (f32, f32)| {
                (start.min(enter), end.max(exit))
            }))
        });
    let (gap_start, gap_end) = gap.unwrap_or((0.45, 0.55));
    SlashGeometry {
        leading: LineSegment {
            start,
            end: interpolate(start, end, gap_start),
        },
        trailing: LineSegment {
            start: interpolate(start, end, gap_end),
            end,
        },
        width,
    }
}

fn line_rectangle_interval(
    start: CanvasPoint,
    end: CanvasPoint,
    rectangle: Rectangle,
) -> Option<(f32, f32)> {
    let mut enter: f32 = 0.0;
    let mut exit: f32 = 1.0;
    for (origin, delta, minimum, maximum) in [
        (
            start.x,
            end.x - start.x,
            rectangle.x,
            rectangle.x + rectangle.width,
        ),
        (
            start.y,
            end.y - start.y,
            rectangle.y,
            rectangle.y + rectangle.height,
        ),
    ] {
        if delta.abs() <= f32::EPSILON {
            if origin < minimum || origin > maximum {
                return None;
            }
            continue;
        }
        let first = (minimum - origin) / delta;
        let second = (maximum - origin) / delta;
        enter = enter.max(first.min(second));
        exit = exit.min(first.max(second));
        if enter > exit {
            return None;
        }
    }
    Some((enter.clamp(0.0, 1.0), exit.clamp(0.0, 1.0)))
}

fn interpolate(start: CanvasPoint, end: CanvasPoint, amount: f32) -> CanvasPoint {
    CanvasPoint::new(
        start.x + (end.x - start.x) * amount,
        start.y + (end.y - start.y) * amount,
    )
}

fn monitor_colors(selected: bool, accent: Color) -> MonitorColors {
    let selected_frame = shade_color(accent, 0.55);
    if selected {
        MonitorColors {
            frame: selected_frame,
            screen: accent,
            button: readable_text(selected_frame),
            label: readable_accent_text(accent),
            slash: Color::TRANSPARENT,
        }
    } else {
        let frame = Color::from_rgb8(102, 102, 102);
        MonitorColors {
            frame,
            screen: selected_frame,
            button: readable_text(frame),
            label: readable_text(selected_frame),
            slash: Color::TRANSPARENT,
        }
    }
}

fn disabled_monitor_colors(selected: bool) -> MonitorColors {
    let (frame, screen) = if selected {
        (
            Color::from_rgb8(48, 48, 48),
            Color::from_rgb8(174, 174, 174),
        )
    } else {
        (
            Color::from_rgb8(92, 92, 92),
            Color::from_rgb8(150, 150, 150),
        )
    };
    MonitorColors {
        frame,
        screen,
        button: readable_text(frame),
        label: readable_text(screen),
        slash: Color::from_rgb8(36, 36, 36),
    }
}

fn shade_color(color: Color, factor: f32) -> Color {
    Color {
        r: color.r * factor,
        g: color.g * factor,
        b: color.b * factor,
        a: color.a,
    }
}

fn grayscale_color(color: Color) -> Color {
    let gray = color.r * 0.2126 + color.g * 0.7152 + color.b * 0.0722;
    Color {
        r: gray,
        g: gray,
        b: gray,
        a: color.a,
    }
}

fn readable_text(background: Color) -> Color {
    if contrast_ratio(background, Color::WHITE) >= MINIMUM_TEXT_CONTRAST {
        Color::WHITE
    } else {
        DARK_SELECTED_TEXT
    }
}

fn display_labels(
    name: String,
    connector: String,
    identification: String,
    rectangle: Rectangle,
) -> [DisplayLabel; 3] {
    let name_size = name_text_size(&name, rectangle);
    let connector_size = name_text_size(&connector, rectangle).min(MAX_CONNECTOR_TEXT_SIZE);
    let name_vertical_offset = (rectangle.height * 0.18).clamp(16.0, NAME_VERTICAL_OFFSET);
    let connector_vertical_offset =
        (rectangle.height * 0.3).clamp(NAME_VERTICAL_OFFSET + 14.0, CONNECTOR_VERTICAL_OFFSET);
    [
        DisplayLabel {
            size: identification_text_size(&identification, rectangle),
            content: identification,
            vertical_offset: NUMBER_VERTICAL_OFFSET,
            is_number: true,
        },
        DisplayLabel {
            content: name,
            size: name_size,
            vertical_offset: name_vertical_offset,
            is_number: false,
        },
        DisplayLabel {
            content: connector,
            size: connector_size,
            vertical_offset: connector_vertical_offset,
            is_number: false,
        },
    ]
}

fn display_content_obstacles(
    screen: Rectangle,
    badge: Rectangle,
    labels: &[DisplayLabel; 3],
) -> [Rectangle; 3] {
    let center = screen.center();
    [
        badge,
        display_label_bounds(screen, center, &labels[1]),
        display_label_bounds(screen, center, &labels[2]),
    ]
}

fn display_label_bounds(screen: Rectangle, center: CanvasPoint, label: &DisplayLabel) -> Rectangle {
    let width = label.content.chars().count().max(1) as f32
        * f32::from(label.size)
        * AVERAGE_GLYPH_WIDTH_RATIO;
    let height = f32::from(label.size);
    let left = (center.x - width / 2.0).clamp(screen.x, screen.x + screen.width);
    let right = (center.x + width / 2.0).clamp(screen.x, screen.x + screen.width);
    let text_center_y = center.y + label.vertical_offset;
    let top = (text_center_y - height / 2.0).clamp(screen.y, screen.y + screen.height);
    let bottom = (text_center_y + height / 2.0).clamp(screen.y, screen.y + screen.height);
    Rectangle {
        x: left,
        y: top,
        width: right - left,
        height: bottom - top,
    }
}

fn name_text_size(name: &str, rectangle: Rectangle) -> u16 {
    let character_count = name.chars().count().max(1) as f32;
    let available_width = (rectangle.width - NAME_HORIZONTAL_PADDING).max(0.0);
    let width_limited = available_width / (character_count * AVERAGE_GLYPH_WIDTH_RATIO);
    let height_limited = rectangle.height * NAME_HEIGHT_RATIO;
    let clamped = width_limited
        .min(height_limited)
        .floor()
        .clamp(f32::from(MIN_NAME_TEXT_SIZE), f32::from(MAX_NAME_TEXT_SIZE))
        as i32;
    u16::try_from(clamped).unwrap_or(MIN_NAME_TEXT_SIZE)
}

fn identification_text_size(identification: &str, rectangle: Rectangle) -> u16 {
    let character_count = identification.chars().count().max(1) as f32;
    let available_width = (rectangle.width - NAME_HORIZONTAL_PADDING).max(1.0);
    let width_limited = available_width / (character_count * AVERAGE_GLYPH_WIDTH_RATIO);
    let clamped = width_limited.floor().clamp(
        f32::from(MIN_NAME_TEXT_SIZE),
        f32::from(IDENTIFICATION_TEXT_SIZE),
    ) as i32;
    u16::try_from(clamped).unwrap_or(MIN_NAME_TEXT_SIZE)
}

fn identification_badge(
    center: CanvasPoint,
    identification: &str,
    available_width: f32,
) -> Rectangle {
    let text_width = identification.chars().count().max(1) as f32
        * f32::from(identification_text_size(
            identification,
            Rectangle {
                width: available_width,
                height: BADGE_HEIGHT,
                ..Rectangle::default()
            },
        ))
        * AVERAGE_GLYPH_WIDTH_RATIO;
    let width = (text_width + 20.0)
        .max(BADGE_WIDTH)
        .min((available_width - 8.0).max(BADGE_WIDTH));
    Rectangle {
        x: center.x - width / 2.0,
        y: center.y + NUMBER_VERTICAL_OFFSET - BADGE_HEIGHT / 2.0,
        width,
        height: BADGE_HEIGHT,
    }
}

fn identification_badge_colors(background: Color) -> IdentificationBadgeColors {
    IdentificationBadgeColors {
        background,
        text: readable_text(background),
    }
}

fn display_card_text(output: &ObservedOutput) -> (String, String) {
    let connector = output.identity.connector.trim().to_string();
    let name = if output.kind == OutputKind::Internal {
        crate::i18n::output_name(output)
    } else {
        crate::i18n::manufacturer_model_name(output).unwrap_or_else(|| {
            remove_connector_suffix(&crate::i18n::output_name(output), &connector)
        })
    };
    (name, connector)
}

fn display_number_label(snapshot: &ObservedSnapshot, members: &BTreeSet<OutputId>) -> String {
    members
        .iter()
        .filter_map(|&id| display_number(snapshot, id))
        .map(|number| number.to_string())
        .collect::<Vec<_>>()
        .join(" + ")
}

fn disabled_identification_slashes(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    members: &BTreeSet<OutputId>,
    badge: Rectangle,
    text_size: u16,
) -> Vec<LineSegment> {
    identification_member_bounds(snapshot, members, badge, text_size)
        .into_iter()
        .filter(|(id, _)| {
            configuration
                .outputs
                .get(id)
                .is_some_and(|output| !output.enabled)
        })
        .map(|(_, bounds)| {
            let horizontal_padding = 2.0;
            let vertical_padding = 3.0;
            let left = (bounds.x - horizontal_padding).max(badge.x + 2.0);
            let right =
                (bounds.x + bounds.width + horizontal_padding).min(badge.x + badge.width - 2.0);
            let top = (bounds.y + vertical_padding).max(badge.y + 2.0);
            let bottom =
                (bounds.y + bounds.height - vertical_padding).min(badge.y + badge.height - 2.0);
            LineSegment {
                start: CanvasPoint::new(left, bottom),
                end: CanvasPoint::new(right, top),
            }
        })
        .collect()
}

fn identification_member_bounds(
    snapshot: &ObservedSnapshot,
    members: &BTreeSet<OutputId>,
    badge: Rectangle,
    text_size: u16,
) -> Vec<(OutputId, Rectangle)> {
    let labels = members
        .iter()
        .filter_map(|&id| display_number(snapshot, id).map(|number| (id, number.to_string())))
        .collect::<Vec<_>>();
    let full_text = labels
        .iter()
        .map(|(_, label)| label.as_str())
        .collect::<Vec<_>>()
        .join(" + ");
    type RendererParagraph = <Renderer as text::Renderer>::Paragraph;
    let paragraph = RendererParagraph::with_text(text::Text {
        content: full_text.as_str(),
        bounds: Size::INFINITE,
        size: Pixels(f32::from(text_size)),
        line_height: text::LineHeight::default(),
        font: cosmic::iced::Font::default(),
        align_x: text::Alignment::Left,
        align_y: cosmic::iced::alignment::Vertical::Center,
        shaping: text::Shaping::Advanced,
        wrapping: text::Wrapping::None,
        ellipsize: text::Ellipsize::None,
    });
    let paragraph_width = paragraph.min_width();
    let paragraph_height = paragraph.min_height();
    let text_left = badge.center().x - paragraph_width / 2.0;
    let text_top = badge.center().y - paragraph_height / 2.0;
    let mut grapheme_offset = 0usize;
    labels
        .into_iter()
        .filter_map(|(id, label)| {
            let grapheme_count = label.chars().count();
            let start = paragraph.grapheme_position(0, grapheme_offset)?.x;
            let end = paragraph
                .grapheme_position(0, grapheme_offset + grapheme_count)?
                .x;
            grapheme_offset += grapheme_count + 3;
            Some((
                id,
                Rectangle {
                    x: text_left + start,
                    y: text_top,
                    width: (end - start).max(1.0),
                    height: paragraph_height,
                },
            ))
        })
        .collect()
}

fn monitor_visual_state(
    selected: Option<OutputId>,
    primary: Option<OutputId>,
    members: &BTreeSet<OutputId>,
) -> (bool, bool) {
    (
        selected.is_some_and(|id| members.contains(&id)),
        primary.is_some_and(|id| members.contains(&id)),
    )
}

fn remove_connector_suffix(name: &str, connector: &str) -> String {
    let name = name.trim();
    if connector.is_empty() {
        return name.to_string();
    }
    let Some(prefix) = name.strip_suffix(connector) else {
        return name.to_string();
    };
    let prefix = prefix
        .trim_end_matches(|character: char| {
            character.is_whitespace() || matches!(character, '-' | '–' | '—')
        })
        .trim();
    if prefix.is_empty() {
        name.to_string()
    } else {
        prefix.to_string()
    }
}

fn readable_accent_text(accent: Color) -> Color {
    readable_text(accent)
}

fn contrast_ratio(left: Color, right: Color) -> f32 {
    let left = relative_luminance(left);
    let right = relative_luminance(right);
    (left.max(right) + 0.05) / (left.min(right) + 0.05)
}

fn relative_luminance(color: Color) -> f32 {
    0.2126 * linear_srgb(color.r) + 0.7152 * linear_srgb(color.g) + 0.0722 * linear_srgb(color.b)
}

fn linear_srgb(component: f32) -> f32 {
    if component <= 0.040_45 {
        component / 12.92
    } else {
        ((component + 0.055) / 1.055).powf(2.4)
    }
}

fn primary_crown(monitor: Rectangle) -> Path {
    let size = (monitor.width.min(monitor.height) * 0.14).clamp(12.0, 20.0);
    let left = monitor.x + 8.0;
    let top = monitor.y + 8.0;
    Path::new(|path| {
        path.move_to(CanvasPoint::new(left, top + size * 0.25));
        path.line_to(CanvasPoint::new(left + size * 0.25, top + size * 0.55));
        path.line_to(CanvasPoint::new(left + size * 0.5, top));
        path.line_to(CanvasPoint::new(left + size * 0.75, top + size * 0.55));
        path.line_to(CanvasPoint::new(left + size, top + size * 0.25));
        path.line_to(CanvasPoint::new(left + size * 0.85, top + size));
        path.line_to(CanvasPoint::new(left + size * 0.15, top + size));
        path.close();
    })
}

fn logical_rectangle(
    observed: &ObservedOutput,
    configured: &OutputConfiguration,
) -> Option<LogicalRectangle> {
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
    let logical_width = (i64::from(width) * 1_000 + divisor - 1) / divisor;
    let logical_height = (i64::from(height) * 1_000 + divisor - 1) / divisor;
    Some(LogicalRectangle {
        x: configured.position.x,
        y: configured.position.y,
        width: i32::try_from(logical_width).unwrap_or(i32::MAX),
        height: i32::try_from(logical_height).unwrap_or(i32::MAX),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content_obstacle_bounds(obstacles: &[Rectangle]) -> Rectangle {
        let left = obstacles
            .iter()
            .map(|obstacle| obstacle.x)
            .fold(f32::INFINITY, f32::min);
        let top = obstacles
            .iter()
            .map(|obstacle| obstacle.y)
            .fold(f32::INFINITY, f32::min);
        let right = obstacles
            .iter()
            .map(|obstacle| obstacle.x + obstacle.width)
            .fold(f32::NEG_INFINITY, f32::max);
        let bottom = obstacles
            .iter()
            .map(|obstacle| obstacle.y + obstacle.height)
            .fold(f32::NEG_INFINITY, f32::max);
        Rectangle {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    }

    #[test]
    fn visibility_filters_drawing_without_reframing_the_physical_layout() {
        let snapshot = crate::test_support::snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 720.0,
            height: 280.0,
        };
        let all = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let external = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility {
                internal: false,
                external: true,
            },
            selected: None,
        };
        let transform = all.canvas_transform(bounds);

        assert_eq!(external.canvas_transform(bounds), transform);
        assert_eq!(
            external
                .screen_rects(transform)
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            vec![OutputId(2), OutputId(3)]
        );
        let mut hidden_drag = Some(DragState {
            output: OutputId(1),
            cursor_origin: CanvasPoint::ORIGIN,
            cursor_position: CanvasPoint::ORIGIN,
            logical_origin: Point { x: 0, y: 0 },
            last_valid_position: Point { x: 0, y: 0 },
            pending_positions: None,
            release_position: Point { x: 0, y: 0 },
            preview: DragPreview::Cursor,
            transform,
        });
        external.cancel_hidden_drag(&mut hidden_drag);
        assert!(hidden_drag.is_none());
    }

    #[test]
    fn disabling_both_visibility_filters_produces_an_empty_canvas() {
        let snapshot = crate::test_support::snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility {
                internal: false,
                external: false,
            },
            selected: None,
        };
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 720.0,
            height: 280.0,
        };

        assert!(
            arrangement
                .screen_rects(arrangement.canvas_transform(bounds))
                .is_empty()
        );
    }

    #[test]
    fn disabled_output_remains_visible_at_its_configured_position() {
        let snapshot = crate::test_support::snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: Some(OutputId(2)),
        };

        assert_eq!(
            arrangement
                .visual_outputs()
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            vec![OutputId(1), OutputId(2)]
        );
        assert_eq!(
            arrangement
                .logical_rects()
                .into_iter()
                .find(|(id, _)| *id == OutputId(2))
                .unwrap()
                .1,
            logical_rectangle(
                &snapshot.outputs[&OutputId(2)],
                &configuration.outputs[&OutputId(2)]
            )
            .unwrap()
        );
    }

    #[test]
    fn mirror_group_is_one_visual_output_using_the_source_geometry() {
        let snapshot = crate::test_support::snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .mirror_of = Some(OutputId(1));
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };

        assert_eq!(
            arrangement.visual_outputs(),
            vec![
                (OutputId(1), BTreeSet::from([OutputId(1), OutputId(3)])),
                (OutputId(2), BTreeSet::from([OutputId(2)])),
            ]
        );
        let rectangles = arrangement.logical_rects();
        assert_eq!(
            rectangles.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![OutputId(1), OutputId(2)]
        );
        assert_eq!(
            rectangles[0].1,
            logical_rectangle(
                &snapshot.outputs[&OutputId(1)],
                &configuration.outputs[&OutputId(1)]
            )
            .unwrap()
        );
        assert_eq!(
            display_number_label(&snapshot, &BTreeSet::from([OutputId(1), OutputId(3)])),
            "1 + 3"
        );
    }

    #[test]
    fn disabled_mirror_target_remains_in_the_configured_group() {
        let snapshot = crate::test_support::snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let target = configuration.outputs.get_mut(&OutputId(2)).unwrap();
        target.mirror_of = Some(OutputId(1));
        target.enabled = false;
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: Some(OutputId(2)),
        };

        assert_eq!(
            arrangement.visual_outputs(),
            vec![(OutputId(1), BTreeSet::from([OutputId(1), OutputId(2)]))]
        );
        let rectangles = arrangement.logical_rects();
        assert_eq!(rectangles.len(), 1);
        assert_eq!(
            rectangles[0].1,
            logical_rectangle(
                &snapshot.outputs[&OutputId(1)],
                &configuration.outputs[&OutputId(1)]
            )
            .unwrap()
        );
        assert_eq!(
            display_number_label(&snapshot, &arrangement.visual_members(OutputId(1))),
            "1 + 2"
        );
    }

    #[test]
    fn disabled_group_members_are_crossed_individually_in_the_badge() {
        let snapshot = crate::test_support::snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .mirror_of = Some(OutputId(1));
        configuration.outputs.get_mut(&OutputId(3)).unwrap().enabled = false;
        let members = BTreeSet::from([OutputId(1), OutputId(3)]);
        let badge = Rectangle {
            x: 20.0,
            y: 30.0,
            width: 120.0,
            height: BADGE_HEIGHT,
        };

        let slashes = disabled_identification_slashes(
            &snapshot,
            &configuration,
            &members,
            badge,
            IDENTIFICATION_TEXT_SIZE,
        );

        assert_eq!(slashes.len(), 1);
        let slash = slashes[0];
        assert!(slash.start.x < slash.end.x);
        assert!(slash.start.y > slash.end.y);
        assert!(badge.contains(slash.start));
        assert!(badge.contains(slash.end));
        let bounds =
            identification_member_bounds(&snapshot, &members, badge, IDENTIFICATION_TEXT_SIZE);
        let source = bounds.iter().find(|(id, _)| *id == OutputId(1)).unwrap().1;
        let disabled = bounds.iter().find(|(id, _)| *id == OutputId(3)).unwrap().1;
        assert!(line_rectangle_interval(slash.start, slash.end, disabled).is_some());
        assert!(line_rectangle_interval(slash.start, slash.end, source).is_none());
    }

    #[test]
    fn source_and_target_slashes_use_their_own_measured_number_bounds() {
        let snapshot = crate::test_support::snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(3))
            .unwrap()
            .mirror_of = Some(OutputId(1));
        configuration.outputs.get_mut(&OutputId(1)).unwrap().enabled = false;
        configuration.outputs.get_mut(&OutputId(3)).unwrap().enabled = false;
        let members = BTreeSet::from([OutputId(1), OutputId(3)]);
        let badge = Rectangle {
            x: 20.0,
            y: 30.0,
            width: 120.0,
            height: BADGE_HEIGHT,
        };
        let bounds =
            identification_member_bounds(&snapshot, &members, badge, IDENTIFICATION_TEXT_SIZE);
        let slashes = disabled_identification_slashes(
            &snapshot,
            &configuration,
            &members,
            badge,
            IDENTIFICATION_TEXT_SIZE,
        );

        assert_eq!(slashes.len(), 2);
        for ((id, bounds), slash) in bounds.iter().zip(&slashes) {
            assert!(matches!(*id, OutputId(1) | OutputId(3)));
            assert!(line_rectangle_interval(slash.start, slash.end, *bounds).is_some());
        }
        assert!(slashes[0].end.x < slashes[1].start.x);
    }

    #[test]
    fn coincident_disabled_outputs_preserve_their_configured_positions() {
        let snapshot = crate::test_support::snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let shared_position = configuration.outputs[&OutputId(1)].position;
        for id in [OutputId(2), OutputId(3)] {
            let output = configuration.outputs.get_mut(&id).unwrap();
            output.enabled = false;
            output.position = shared_position;
        }
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: Some(OutputId(3)),
        };

        let rectangles = arrangement.logical_rects();
        for (id, rectangle) in &rectangles {
            assert_eq!(
                *rectangle,
                logical_rectangle(&snapshot.outputs[id], &configuration.outputs[id]).unwrap()
            );
        }
        assert_eq!(rectangles[0].1.x, shared_position.x);
        assert_eq!(rectangles[0].1.y, shared_position.y);
        assert_eq!(
            configuration.outputs[&OutputId(2)].position,
            shared_position
        );
        assert_eq!(
            configuration.outputs[&OutputId(3)].position,
            shared_position
        );
    }

    #[test]
    fn mirror_group_selection_primary_and_filters_include_every_member() {
        let snapshot = crate::test_support::snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mirror_of = Some(OutputId(1));
        let members = BTreeSet::from([OutputId(1), OutputId(2)]);

        assert_eq!(
            monitor_visual_state(Some(OutputId(2)), Some(OutputId(2)), &members),
            (true, true)
        );
        for visibility in [
            OutputVisibility {
                internal: true,
                external: false,
            },
            OutputVisibility {
                internal: false,
                external: true,
            },
        ] {
            let arrangement = Arrangement {
                snapshot: &snapshot,
                configuration: &configuration,
                visibility,
                selected: Some(OutputId(2)),
            };
            assert!(arrangement.visual_output_visible(OutputId(1)));
        }
    }

    #[test]
    fn monitor_labels_include_number_name_and_connector_rows() {
        let rectangle = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 300.0,
            height: 180.0,
        };
        assert_eq!(
            display_labels(
                "Laptop display".into(),
                "eDP-1".into(),
                "2".into(),
                rectangle
            ),
            [
                DisplayLabel {
                    content: "2".into(),
                    size: IDENTIFICATION_TEXT_SIZE,
                    vertical_offset: NUMBER_VERTICAL_OFFSET,
                    is_number: true,
                },
                DisplayLabel {
                    content: "Laptop display".into(),
                    size: MAX_NAME_TEXT_SIZE,
                    vertical_offset: NAME_VERTICAL_OFFSET,
                    is_number: false,
                },
                DisplayLabel {
                    content: "eDP-1".into(),
                    size: MAX_CONNECTOR_TEXT_SIZE,
                    vertical_offset: CONNECTOR_VERTICAL_OFFSET,
                    is_number: false,
                },
            ]
        );
    }

    #[test]
    fn monitor_silhouette_stays_inside_the_layout_rectangle() {
        let layout_bounds = Rectangle {
            x: 10.0,
            y: 20.0,
            width: 300.0,
            height: 180.0,
        };
        let geometry = monitor_geometry(layout_bounds);

        assert_eq!(geometry.outer, layout_bounds);
        assert!(geometry.screen.x >= layout_bounds.x);
        assert!(geometry.screen.y >= layout_bounds.y);
        assert!(geometry.screen.x + geometry.screen.width <= layout_bounds.x + layout_bounds.width);
        assert!(
            geometry.screen.y + geometry.screen.height < layout_bounds.y + layout_bounds.height
        );
        assert!(geometry.button_radius > 0.0);
    }

    #[test]
    fn disabled_slash_stays_inside_the_monitor_screen() {
        let screen = monitor_geometry(Rectangle {
            x: 10.0,
            y: 20.0,
            width: 300.0,
            height: 180.0,
        })
        .screen;
        let labels = display_labels("Laptop display".into(), "eDP-1".into(), "3".into(), screen);
        let badge = identification_badge(screen.center(), "3", screen.width);
        let obstacles = display_content_obstacles(screen, badge, &labels);
        let slash = disabled_slash_geometry(screen, &obstacles);

        assert!(slash.leading.start.x >= screen.x);
        assert!(slash.leading.start.y <= screen.y + screen.height);
        assert!(slash.trailing.end.x <= screen.x + screen.width);
        assert!(slash.trailing.end.y >= screen.y);
        assert!(slash.leading.start.x < slash.leading.end.x);
        assert!(slash.leading.start.y > slash.leading.end.y);
        assert!(slash.trailing.start.x < slash.trailing.end.x);
        assert!(slash.trailing.start.y > slash.trailing.end.y);
        assert!(slash.width > 0.0);
        for obstacle in obstacles {
            assert!(
                line_rectangle_interval(slash.leading.start, slash.leading.end, obstacle).is_none()
            );
            assert!(
                line_rectangle_interval(slash.trailing.start, slash.trailing.end, obstacle)
                    .is_none()
            );
        }
    }

    #[test]
    fn separate_content_obstacles_leave_more_of_the_disabled_slash_visible() {
        let screen = monitor_geometry(Rectangle {
            x: 10.0,
            y: 20.0,
            width: 200.0,
            height: 110.0,
        })
        .screen;
        let labels = display_labels("Laptop display".into(), "eDP-1".into(), "3".into(), screen);
        let badge = identification_badge(screen.center(), "3", screen.width);
        let obstacles = display_content_obstacles(screen, badge, &labels);
        let compact = disabled_slash_geometry(screen, &obstacles);
        let legacy_bounds = content_obstacle_bounds(&obstacles);
        let legacy = disabled_slash_geometry(screen, &[legacy_bounds]);

        assert!(
            compact.leading.end.x >= legacy.leading.end.x,
            "compact={compact:?}, legacy={legacy:?}, obstacles={obstacles:?}"
        );
        assert!(
            compact.trailing.start.x < legacy.trailing.start.x,
            "compact={compact:?}, legacy={legacy:?}, obstacles={obstacles:?}"
        );
        let compact_visible = compact.leading.end.x - compact.leading.start.x
            + compact.trailing.end.x
            - compact.trailing.start.x;
        let legacy_visible = legacy.leading.end.x - legacy.leading.start.x + legacy.trailing.end.x
            - legacy.trailing.start.x;
        assert!(compact_visible > legacy_visible);
    }

    #[test]
    fn grouped_display_content_is_not_crossed_by_the_compact_slash() {
        let screen = monitor_geometry(Rectangle {
            x: 10.0,
            y: 20.0,
            width: 300.0,
            height: 180.0,
        })
        .screen;
        let labels = display_labels(
            "Acme - Extra Wide Fixture".into(),
            "DP-1".into(),
            "1 + 3".into(),
            screen,
        );
        let badge = identification_badge(screen.center(), "1 + 3", screen.width);
        let obstacles = display_content_obstacles(screen, badge, &labels);
        let slash = disabled_slash_geometry(screen, &obstacles);

        for obstacle in obstacles {
            assert!(
                line_rectangle_interval(slash.leading.start, slash.leading.end, obstacle).is_none()
            );
            assert!(
                line_rectangle_interval(slash.trailing.start, slash.trailing.end, obstacle)
                    .is_none()
            );
        }
    }

    #[test]
    fn compact_slash_keeps_two_visible_segments_on_a_small_monitor() {
        let screen = monitor_geometry(Rectangle {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 60.0,
        })
        .screen;
        let labels = display_labels("Laptop".into(), "eDP-1".into(), "1".into(), screen);
        let badge = identification_badge(screen.center(), "1", screen.width);
        let obstacles = display_content_obstacles(screen, badge, &labels);
        let slash = disabled_slash_geometry(screen, &obstacles);

        assert!(slash.leading.start.x < slash.leading.end.x);
        assert!(slash.trailing.start.x < slash.trailing.end.x);
        assert!(slash.leading.start.x >= screen.x);
        assert!(slash.trailing.end.x <= screen.x + screen.width);
    }

    #[test]
    fn canvas_reduces_and_centers_the_whole_layout_without_horizontal_gaps() {
        let snapshot = crate::test_support::snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 980.0,
            height: 280.0,
        };
        let (left, top, right, bottom) = arrangement.logical_bounds();
        let base_scale = ((bounds.width - PADDING * 2.0) / (right - left) as f32)
            .min((bounds.height - PADDING * 2.0) / (bottom - top) as f32);
        let transform = arrangement.canvas_transform(bounds);
        let mut rectangles = arrangement.screen_rects(transform);
        rectangles.sort_by(|(_, left), (_, right)| left.x.total_cmp(&right.x));

        assert!((transform.scale_x - base_scale * MONITOR_WIDTH_SCALE).abs() < 0.001);
        assert!((transform.scale_y - base_scale * MONITOR_HEIGHT_SCALE).abs() < 0.001);
        for pair in rectangles.windows(2) {
            assert!((pair[0].1.x + pair[0].1.width - pair[1].1.x).abs() < 0.001);
        }
        let group_left = rectangles.first().unwrap().1.x;
        let group_right = rectangles.last().unwrap().1.x + rectangles.last().unwrap().1.width;
        assert!((f32::midpoint(group_left, group_right) - bounds.center().x).abs() < 0.001);
    }

    #[test]
    fn vertical_neighbors_remain_joined_with_independent_axis_scales() {
        let snapshot = crate::test_support::snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let first_height = logical_rectangle(
            &snapshot.outputs[&OutputId(1)],
            &configuration.outputs[&OutputId(1)],
        )
        .unwrap()
        .height;
        configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .position = Point { x: 0, y: 0 };
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point {
            x: 0,
            y: first_height,
        };
        configuration.outputs.get_mut(&OutputId(3)).unwrap().enabled = false;
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 500.0,
            height: 500.0,
        };
        let rectangles = arrangement.screen_rects(arrangement.canvas_transform(bounds));
        let upper = rectangles
            .iter()
            .find(|(id, _)| *id == OutputId(1))
            .unwrap()
            .1;
        let lower = rectangles
            .iter()
            .find(|(id, _)| *id == OutputId(2))
            .unwrap()
            .1;

        assert!((upper.y + upper.height - lower.y).abs() < 0.001);
    }

    #[test]
    fn monitor_chin_is_thinner_and_keeps_the_button_centered() {
        let geometry = monitor_geometry(Rectangle {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 100.0,
        });
        let outer_bottom = geometry.outer.y + geometry.outer.height;
        let screen_bottom = geometry.screen.y + geometry.screen.height;
        let chin = outer_bottom - screen_bottom;

        assert!((chin - geometry.outer.height * MONITOR_CHIN_RATIO).abs() < 0.001);
        assert!((geometry.button_center.y - (screen_bottom + chin / 2.0)).abs() < 0.001);
        assert!((geometry.button_center.x - geometry.outer.center().x).abs() < 0.001);
        assert!(geometry.button_radius <= chin * 0.25);
    }

    #[test]
    fn selected_monitor_uses_accent_screen_and_darker_frame() {
        let accent = Color::from_rgb(0.0, 0.75, 0.85);
        let selected = monitor_colors(true, accent);
        let unselected = monitor_colors(false, accent);

        assert_eq!(selected.screen, accent);
        assert!(selected.frame.g < accent.g);
        assert!(selected.frame.b < accent.b);
        assert_eq!(selected.label, DARK_SELECTED_TEXT);
        assert_eq!(unselected.screen, selected.frame);
        assert!((unselected.screen.a - 1.0).abs() < f32::EPSILON);
        assert_eq!(unselected.frame, Color::from_rgb8(102, 102, 102));
        assert!((unselected.frame.a - 1.0).abs() < f32::EPSILON);
        assert_eq!(unselected.button, readable_text(unselected.frame));
        assert_eq!(unselected.label, readable_text(unselected.screen));
    }

    #[test]
    fn disabled_monitor_colors_are_gray_and_emphasize_selection() {
        let selected = disabled_monitor_colors(true);
        let unselected = disabled_monitor_colors(false);

        for color in [
            selected.frame,
            selected.screen,
            selected.button,
            selected.label,
            selected.slash,
            unselected.frame,
            unselected.screen,
            unselected.button,
            unselected.label,
            unselected.slash,
        ] {
            assert!((color.r - color.g).abs() < f32::EPSILON);
            assert!((color.g - color.b).abs() < f32::EPSILON);
        }
        assert!(
            contrast_ratio(selected.frame, selected.screen)
                > contrast_ratio(unselected.frame, unselected.screen)
        );
        assert!(contrast_ratio(selected.slash, selected.screen) >= MINIMUM_TEXT_CONTRAST);
    }

    #[test]
    fn labels_fit_inside_the_monitor_screen_area() {
        let screen = monitor_geometry(Rectangle {
            x: 10.0,
            y: 20.0,
            width: 300.0,
            height: 180.0,
        })
        .screen;
        let labels = display_labels("Laptop display".into(), "eDP-1".into(), "3".into(), screen);
        let badge = identification_badge(screen.center(), "3", screen.width);

        assert!(badge.y >= screen.y);
        assert!(badge.y + badge.height <= screen.y + screen.height);
        assert!(
            labels
                .iter()
                .all(|label| screen.center().y + label.vertical_offset <= screen.y + screen.height)
        );
    }

    #[test]
    fn grouped_labels_keep_the_source_name_and_connector_rows() {
        let rectangle = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 300.0,
            height: 180.0,
        };
        let labels = display_labels(
            "Acme - Fixture 2".into(),
            "DP-1".into(),
            "1 + 3".into(),
            rectangle,
        );

        assert_eq!(labels.len(), 3);
        assert_eq!(labels[0].content, "1 + 3");
        assert_eq!(labels[1].content, "Acme - Fixture 2");
        assert_eq!(labels[2].content, "DP-1");
        assert!(
            identification_badge(rectangle.center(), "1 + 3", rectangle.width).width
                > identification_badge(rectangle.center(), "1", rectangle.width).width
        );
    }

    #[test]
    fn card_text_separates_product_name_from_connector() {
        let snapshot = crate::test_support::snapshot(2);

        assert_eq!(
            display_card_text(&snapshot.outputs[&OutputId(1)]),
            ("Laptop display".into(), "eDP-1".into())
        );
        assert_eq!(
            display_card_text(&snapshot.outputs[&OutputId(2)]),
            ("Acme - Fixture 2".into(), "DP-1".into())
        );
        assert_eq!(
            remove_connector_suffix("Unknown display - HDMI-A-1", "HDMI-A-1"),
            "Unknown display"
        );
    }

    #[test]
    fn selected_text_uses_wcag_contrast_against_the_theme_accent() {
        let cyan = Color::from_rgb(0.0, 0.75, 0.85);
        let dark_blue = Color::from_rgb(0.03, 0.08, 0.2);

        assert_eq!(readable_accent_text(cyan), DARK_SELECTED_TEXT);
        assert_eq!(readable_accent_text(dark_blue), Color::WHITE);
        assert!(contrast_ratio(cyan, Color::WHITE) < MINIMUM_TEXT_CONTRAST);
        assert!(contrast_ratio(dark_blue, Color::WHITE) >= MINIMUM_TEXT_CONTRAST);
    }

    #[test]
    fn selected_and_primary_outputs_are_independent() {
        assert_eq!(
            monitor_visual_state(
                Some(OutputId(2)),
                Some(OutputId(1)),
                &BTreeSet::from([OutputId(1)])
            ),
            (false, true)
        );
        assert_eq!(
            monitor_visual_state(
                Some(OutputId(2)),
                Some(OutputId(1)),
                &BTreeSet::from([OutputId(2)])
            ),
            (true, false)
        );
    }

    #[test]
    fn monitor_name_size_tracks_available_rectangle_space() {
        let large = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 300.0,
            height: 180.0,
        };
        let medium = Rectangle {
            width: 190.0,
            height: 110.0,
            ..large
        };
        let small = Rectangle {
            width: 110.0,
            height: 64.0,
            ..large
        };

        assert_eq!(name_text_size("Samsung - SyncMaster", large), 16);
        assert!(name_text_size("Samsung - SyncMaster", medium) < 16);
        assert_eq!(
            name_text_size("Samsung - SyncMaster", small),
            MIN_NAME_TEXT_SIZE
        );
    }

    #[test]
    fn longer_monitor_names_use_a_smaller_font_in_the_same_rectangle() {
        let rectangle = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 180.0,
            height: 110.0,
        };

        assert!(
            name_text_size("Samsung - SyncMaster", rectangle) < name_text_size("Acer", rectangle)
        );
    }

    #[test]
    fn number_badge_has_the_expected_geometry() {
        assert_eq!(
            identification_badge(CanvasPoint::new(100.0, 80.0), "3", 200.0),
            Rectangle {
                x: 78.0,
                y: 48.0,
                width: 44.0,
                height: 40.0,
            }
        );
    }

    #[test]
    fn number_badge_uses_readable_theme_surface_colors() {
        let light = identification_badge_colors(Color::WHITE);
        assert_eq!(light.background, Color::WHITE);
        assert_eq!(light.text, DARK_SELECTED_TEXT);

        let dark_background = Color::from_rgb8(18, 18, 20);
        let dark = identification_badge_colors(dark_background);
        assert_eq!(dark.background, dark_background);
        assert_eq!(dark.text, Color::WHITE);
        assert!(contrast_ratio(light.background, light.text) >= MINIMUM_TEXT_CONTRAST);
        assert!(contrast_ratio(dark.background, dark.text) >= MINIMUM_TEXT_CONTRAST);
    }

    #[test]
    fn frozen_drag_transform_keeps_every_monitor_the_same_size() {
        let snapshot = crate::test_support::snapshot(3);
        let initial = DisplayConfiguration::from_snapshot(&snapshot);
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 980.0,
            height: 280.0,
        };
        let initial_arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &initial,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let frozen = initial_arrangement.canvas_transform(bounds);
        let before = initial_arrangement.screen_rects(frozen);

        let mut moved = initial;
        moved.outputs.get_mut(&OutputId(1)).unwrap().position.x = 1_920;
        let moved_arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &moved,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let during_drag = moved_arrangement.screen_rects(frozen);
        let reframed = moved_arrangement.screen_rects(moved_arrangement.canvas_transform(bounds));

        for ((_, before), (_, during)) in before.iter().zip(&during_drag) {
            assert_eq!(before.size(), during.size());
            assert_eq!(
                name_text_size("Samsung - SyncMaster", *before),
                name_text_size("Samsung - SyncMaster", *during),
            );
        }
        assert!(
            reframed[0].1.width > during_drag[0].1.width,
            "the final reframe may resize once, but the frozen drag must not"
        );
    }

    #[test]
    fn frozen_transform_converts_cursor_updates_with_independent_axis_scales() {
        let transform = CanvasTransform {
            logical_left: 0,
            logical_top: 0,
            scale_x: 0.25,
            scale_y: 0.5,
            origin: CanvasPoint::ORIGIN,
        };
        let origin = CanvasPoint::new(100.0, 100.0);

        assert_eq!(
            transform.logical_delta(origin, CanvasPoint::new(125.0, 90.0)),
            Point { x: 100, y: -20 }
        );
        assert_eq!(
            transform.logical_delta(origin, CanvasPoint::new(150.0, 80.0)),
            Point { x: 200, y: -40 }
        );
    }

    #[test]
    fn frozen_transform_converts_cursor_to_absolute_logical_coordinates() {
        let transform = CanvasTransform {
            logical_left: -400,
            logical_top: 200,
            scale_x: 0.25,
            scale_y: 0.5,
            origin: CanvasPoint::new(50.0, 25.0),
        };

        assert_eq!(
            transform.logical_point(CanvasPoint::new(150.0, 75.0)),
            Point { x: 0, y: 300 }
        );
    }

    #[test]
    fn disabled_output_can_be_selected_without_starting_a_drag() {
        let snapshot = crate::test_support::snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 980.0,
            height: 280.0,
        };
        let transform = arrangement.canvas_transform(bounds);
        let disabled = arrangement
            .screen_rects(transform)
            .into_iter()
            .find(|(id, _)| *id == OutputId(2))
            .unwrap()
            .1;
        let mut state = None;

        let action = <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(disabled.center()),
        )
        .unwrap();
        let (message, _, _) = action.into_inner();

        assert!(matches!(message, Some(Message::Select(OutputId(2)))));
        assert!(state.is_none());
    }

    #[test]
    fn dragged_monitor_follows_every_cursor_update_while_other_monitors_stay_fixed() {
        let snapshot = crate::test_support::snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 980.0,
            height: 280.0,
        };
        let transform = arrangement.canvas_transform(bounds);
        let before = arrangement.screen_rects(transform);
        let dragged_id = OutputId(1);
        let original = before.iter().find(|(id, _)| *id == dragged_id).unwrap().1;
        let press = original.center();
        let mut state = None;
        <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(press),
        )
        .unwrap();

        for cursor_position in [
            CanvasPoint::new(press.x, press.y + 20.25),
            CanvasPoint::new(press.x, press.y + 30.75),
        ] {
            let action = <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
                &arrangement,
                &mut state,
                &Event::Mouse(mouse::Event::CursorMoved {
                    position: cursor_position,
                }),
                bounds,
                mouse::Cursor::Available(cursor_position),
            )
            .unwrap();
            assert!(action.into_inner().0.is_none());
        }

        let drag = state.as_ref().unwrap();
        let preview = arrangement.screen_rects_with_preview(transform, Some(drag));
        let dragged = preview.last().unwrap();
        assert_eq!(dragged.0, dragged_id);
        assert!((dragged.1.x - original.x).abs() < 0.001);
        assert!((dragged.1.y - (original.y + 30.75)).abs() < 0.001);
        for id in [OutputId(2), OutputId(3)] {
            assert_eq!(
                before.iter().find(|(candidate, _)| *candidate == id),
                preview.iter().find(|(candidate, _)| *candidate == id)
            );
        }
    }

    #[test]
    fn sticky_preview_holds_the_monitor_until_the_cursor_leaves_the_visual_threshold() {
        let snapshot = crate::test_support::snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 980.0,
            height: 280.0,
        };
        let transform = arrangement.canvas_transform(bounds);
        let before = arrangement.screen_rects(transform);
        let original = before.iter().find(|(id, _)| *id == OutputId(2)).unwrap().1;
        let press = original.center();
        let mut state = None;
        <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(press),
        )
        .unwrap();

        let logical_threshold = transform.logical_snap_threshold();
        let near_delta = logical_threshold / 2;
        let near_cursor =
            CanvasPoint::new(press.x, press.y + near_delta as f32 * transform.scale_y);
        <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: near_cursor,
            }),
            bounds,
            mouse::Cursor::Available(near_cursor),
        )
        .unwrap();

        let drag = state.as_ref().unwrap();
        assert_eq!(drag.preview, DragPreview::Logical(Point { x: 1_920, y: 0 }));
        let sticky_preview = arrangement.screen_rects_with_preview(transform, Some(drag));
        assert_eq!(
            sticky_preview
                .iter()
                .find(|(id, _)| *id == OutputId(2))
                .unwrap()
                .1,
            original
        );
        assert_eq!(
            before
                .iter()
                .find(|(candidate, _)| *candidate == OutputId(1)),
            sticky_preview
                .iter()
                .find(|(candidate, _)| *candidate == OutputId(1))
        );

        let far_delta = logical_threshold + 2;
        let far_cursor = CanvasPoint::new(press.x, press.y + far_delta as f32 * transform.scale_y);
        <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: far_cursor,
            }),
            bounds,
            mouse::Cursor::Available(far_cursor),
        )
        .unwrap();

        let drag = state.as_ref().unwrap();
        assert_eq!(drag.preview, DragPreview::Cursor);
        assert_eq!(
            drag.release_position,
            Point {
                x: 1_920,
                y: far_delta
            }
        );
        let free_preview = arrangement.screen_rects_with_preview(transform, Some(drag));
        let freely_dragged = free_preview
            .iter()
            .find(|(id, _)| *id == OutputId(2))
            .unwrap()
            .1;
        assert!((freely_dragged.y - (original.y + far_cursor.y - press.y)).abs() < 0.001);
        assert_eq!(
            before
                .iter()
                .find(|(candidate, _)| *candidate == OutputId(1)),
            free_preview
                .iter()
                .find(|(candidate, _)| *candidate == OutputId(1))
        );
    }

    #[test]
    fn detached_middle_monitor_moves_above_sticky_and_attaches_on_release() {
        let snapshot = crate::test_support::snapshot(3);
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
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 980.0,
            height: 600.0,
        };
        let transform = arrangement.canvas_transform(bounds);
        let before = arrangement.screen_rects(transform);
        let original = before.iter().find(|(id, _)| *id == OutputId(3)).unwrap().1;
        let press = original.center();
        let mut state = None;
        <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(press),
        )
        .unwrap();
        let connected_cursor = CanvasPoint::new(press.x, press.y - SNAP_THRESHOLD_PX * 2.0);
        <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: connected_cursor,
            }),
            bounds,
            mouse::Cursor::Available(connected_cursor),
        )
        .unwrap();
        assert!(state.as_ref().unwrap().pending_positions.is_some());

        let moved_cursor =
            CanvasPoint::new(press.x, press.y - original.height - SNAP_THRESHOLD_PX * 2.0);
        <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: moved_cursor,
            }),
            bounds,
            mouse::Cursor::Available(moved_cursor),
        )
        .unwrap();

        let drag = state.as_ref().unwrap();
        assert_eq!(drag.preview, DragPreview::Cursor);
        assert!(drag.pending_positions.is_none());
        let preview = arrangement.screen_rects_with_preview(transform, Some(drag));
        let dragged = preview.last().unwrap();
        assert_eq!(dragged.0, OutputId(3));
        assert!((dragged.1.y - (original.y + moved_cursor.y - press.y)).abs() < 0.001);
        for id in [OutputId(1), OutputId(2)] {
            assert_eq!(
                before.iter().find(|(candidate, _)| *candidate == id),
                preview.iter().find(|(candidate, _)| *candidate == id)
            );
        }

        let released = <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(moved_cursor),
        )
        .unwrap();
        let (message, _, _) = released.into_inner();
        let Some(Message::Arrange(positions)) = message else {
            panic!("detached release must publish a connected arrangement");
        };
        let mut pending = configuration.clone();
        for (id, position) in positions {
            pending.outputs.get_mut(&id).unwrap().position = position;
        }
        assert!(crate::domain::layout_is_edge_connected(&snapshot, &pending));
        assert!(crate::domain::validate(&snapshot, &pending).is_empty());
    }

    #[test]
    fn missing_drag_candidate_clears_stale_pending_positions() {
        let expected = vec![
            (OutputId(1), Point { x: 0, y: 0 }),
            (OutputId(2), Point { x: 1_920, y: 0 }),
        ];
        let mut drag = DragState {
            output: OutputId(2),
            cursor_origin: CanvasPoint::ORIGIN,
            cursor_position: CanvasPoint::new(50.0, 25.0),
            logical_origin: Point { x: 1_920, y: 0 },
            last_valid_position: Point { x: 1_920, y: 0 },
            pending_positions: Some(expected.clone()),
            release_position: Point { x: 1_920, y: 0 },
            preview: DragPreview::Cursor,
            transform: CanvasTransform {
                logical_left: 0,
                logical_top: 0,
                scale_x: 1.0,
                scale_y: 1.0,
                origin: CanvasPoint::ORIGIN,
            },
        };

        store_valid_drag_candidate(&mut drag, None);

        assert_eq!(drag.last_valid_position, Point { x: 1_920, y: 0 });
        assert_eq!(drag.pending_positions, None);
    }

    #[test]
    fn crossing_a_neighbor_center_publishes_an_atomic_row_reorder_and_reanchors_drag() {
        let snapshot = crate::test_support::snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        for (id, x) in [(OutputId(3), 0), (OutputId(1), 1_920), (OutputId(2), 3_840)] {
            configuration.outputs.get_mut(&id).unwrap().position = Point { x, y: 0 };
        }
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 980.0,
            height: 280.0,
        };
        let transform = arrangement.canvas_transform(bounds);
        let press = arrangement
            .screen_rects(transform)
            .into_iter()
            .find(|(id, _)| *id == OutputId(3))
            .unwrap()
            .1
            .center();
        let mut state = None;
        <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(press),
        )
        .unwrap();
        let moved_cursor = CanvasPoint::new(
            transform.origin.x + (3_200 - transform.logical_left) as f32 * transform.scale_x,
            press.y,
        );
        let action = <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: moved_cursor,
            }),
            bounds,
            mouse::Cursor::Available(moved_cursor),
        )
        .unwrap();

        let (message, _, _) = action.into_inner();
        assert!(message.is_none());
        let expected = vec![
            (OutputId(1), Point { x: 0, y: 0 }),
            (OutputId(3), Point { x: 1_920, y: 0 }),
            (OutputId(2), Point { x: 3_840, y: 0 }),
        ];
        let drag = state.as_ref().unwrap();
        assert_eq!(drag.cursor_origin, press);
        assert_eq!(drag.cursor_position, moved_cursor);
        assert_eq!(drag.logical_origin, Point { x: 0, y: 0 });
        assert_eq!(drag.last_valid_position, Point { x: 1_920, y: 0 });
        assert_eq!(drag.pending_positions.as_ref(), Some(&expected));
        assert_eq!(drag.preview, DragPreview::Logical(drag.logical_origin));

        let before = arrangement.screen_rects(transform);
        let preview = arrangement.screen_rects_with_preview(transform, state.as_ref());
        let dragged_before = before
            .iter()
            .find(|(candidate, _)| *candidate == OutputId(3))
            .unwrap()
            .1;
        let dragged_preview = preview.last().unwrap();
        assert_eq!(dragged_preview.0, OutputId(3));
        assert_eq!(dragged_preview.1, dragged_before);
        for id in [OutputId(1), OutputId(2)] {
            assert_eq!(
                before.iter().find(|(candidate, _)| *candidate == id),
                preview.iter().find(|(candidate, _)| *candidate == id)
            );
        }

        let released = <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(moved_cursor),
        )
        .unwrap();
        let (message, _, _) = released.into_inner();
        assert!(matches!(
            message,
            Some(Message::Arrange(ref positions)) if positions == &expected
        ));
        assert!(state.is_none());
    }

    #[test]
    fn dragging_a_bridge_to_an_attached_row_compacts_in_one_action() {
        let snapshot = crate::test_support::snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 980.0,
            height: 600.0,
        };
        let transform = arrangement.canvas_transform(bounds);
        let press = arrangement
            .screen_rects(transform)
            .into_iter()
            .find(|(id, _)| *id == OutputId(2))
            .unwrap()
            .1
            .center();
        let mut state = None;
        <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(press),
        )
        .unwrap();
        let moved_cursor = CanvasPoint::new(press.x, press.y - 1_080.0 * transform.scale_y);
        let action = <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: moved_cursor,
            }),
            bounds,
            mouse::Cursor::Available(moved_cursor),
        )
        .unwrap();

        let (message, _, _) = action.into_inner();
        assert!(message.is_none());
        let expected = vec![
            (OutputId(1), Point { x: 0, y: 1_080 }),
            (OutputId(2), Point { x: 1_920, y: 0 }),
            (OutputId(3), Point { x: 1_920, y: 1_080 }),
        ];
        assert_eq!(
            state.as_ref().unwrap().pending_positions.as_ref(),
            Some(&expected)
        );

        let released = <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(moved_cursor),
        )
        .unwrap();
        let (message, _, _) = released.into_inner();
        assert!(matches!(
            message,
            Some(Message::Arrange(ref positions)) if positions == &expected
        ));
    }

    #[test]
    fn dragging_from_an_upper_row_crosses_the_lower_row_center_before_collision() {
        let snapshot = crate::test_support::snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let upper = crate::domain::move_selected_positions(
            &snapshot,
            &configuration,
            OutputId(1),
            crate::domain::MoveDirection::Up,
        )
        .unwrap();
        for (id, position) in upper {
            configuration.outputs.get_mut(&id).unwrap().position = position;
        }
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 980.0,
            height: 600.0,
        };
        let transform = arrangement.canvas_transform(bounds);
        let press = arrangement
            .screen_rects(transform)
            .into_iter()
            .find(|(id, _)| *id == OutputId(1))
            .unwrap()
            .1
            .center();
        let mut state = None;
        <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(press),
        )
        .unwrap();
        let moved_cursor = CanvasPoint::new(
            press.x,
            transform.origin.y + (1_621 - transform.logical_top) as f32 * transform.scale_y,
        );
        let action = <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: moved_cursor,
            }),
            bounds,
            mouse::Cursor::Available(moved_cursor),
        )
        .unwrap();

        let (message, _, _) = action.into_inner();
        assert!(message.is_none());
        let expected = vec![
            (OutputId(1), Point { x: 0, y: 0 }),
            (OutputId(2), Point { x: 1_920, y: 0 }),
            (OutputId(3), Point { x: 3_840, y: 0 }),
        ];
        assert_eq!(
            state.as_ref().unwrap().pending_positions.as_ref(),
            Some(&expected)
        );

        let released = <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(moved_cursor),
        )
        .unwrap();
        let (message, _, _) = released.into_inner();
        assert!(matches!(
            message,
            Some(Message::Arrange(ref positions)) if positions == &expected
        ));
    }

    #[test]
    fn dragging_an_output_away_from_every_edge_keeps_the_last_layout() {
        let snapshot = crate::test_support::snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 980.0,
            height: 600.0,
        };
        let transform = arrangement.canvas_transform(bounds);
        let press = arrangement
            .screen_rects(transform)
            .into_iter()
            .find(|(id, _)| *id == OutputId(1))
            .unwrap()
            .1
            .center();
        let mut state = None;
        <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Available(press),
        )
        .unwrap();
        let moved_cursor = CanvasPoint::new(press.x, press.y - 1_200.0 * transform.scale_y);
        let action = <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: moved_cursor,
            }),
            bounds,
            mouse::Cursor::Available(moved_cursor),
        )
        .unwrap();

        let (message, _, _) = action.into_inner();
        assert!(message.is_none());
        assert_eq!(state.unwrap().last_valid_position, Point { x: 0, y: 0 });
    }

    #[test]
    fn releasing_outside_the_canvas_finishes_the_drag() {
        let snapshot = crate::test_support::snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let arrangement = Arrangement {
            snapshot: &snapshot,
            configuration: &configuration,
            visibility: OutputVisibility::ALL,
            selected: None,
        };
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 980.0,
            height: 280.0,
        };
        let mut state = Some(DragState {
            output: OutputId(1),
            cursor_origin: CanvasPoint::new(100.0, 100.0),
            cursor_position: CanvasPoint::new(100.0, 100.0),
            logical_origin: Point { x: 0, y: 0 },
            last_valid_position: Point { x: 0, y: 0 },
            pending_positions: None,
            release_position: Point { x: 0, y: 0 },
            preview: DragPreview::Cursor,
            transform: arrangement.canvas_transform(bounds),
        });

        let action = <Arrangement<'_> as canvas::Program<Message, cosmic::Theme>>::update(
            &arrangement,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            bounds,
            mouse::Cursor::Unavailable,
        );

        assert!(state.is_none());
        assert!(action.is_some());
    }

    #[test]
    fn drag_stops_at_the_first_horizontal_obstacle() {
        let snapshot = crate::test_support::snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);

        assert_eq!(
            constrain_drag_position(
                &snapshot,
                &configuration,
                OutputId(1),
                Point { x: 0, y: 0 },
                Point { x: 2_500, y: 0 },
            ),
            Point { x: 0, y: 0 }
        );
    }

    #[test]
    fn drag_cannot_tunnel_through_an_obstacle() {
        let snapshot = crate::test_support::snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);

        assert_eq!(
            constrain_drag_position(
                &snapshot,
                &configuration,
                OutputId(3),
                Point { x: 3_840, y: 0 },
                Point { x: -1_000, y: 0 },
            ),
            Point { x: 3_840, y: 0 }
        );
    }

    #[test]
    fn drag_stops_at_vertical_obstacle_edges_in_both_directions() {
        let snapshot = crate::test_support::snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 0, y: 1_080 };

        assert_eq!(
            constrain_drag_position(
                &snapshot,
                &configuration,
                OutputId(1),
                Point { x: 0, y: 0 },
                Point { x: 0, y: 500 },
            ),
            Point { x: 0, y: 0 }
        );
        assert_eq!(
            constrain_drag_position(
                &snapshot,
                &configuration,
                OutputId(2),
                Point { x: 0, y: 1_080 },
                Point { x: 0, y: -500 },
            ),
            Point { x: 0, y: 1_080 }
        );
    }

    #[test]
    fn drag_slides_along_an_obstacle_and_can_move_around_it() {
        let snapshot = crate::test_support::snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);

        let alongside = constrain_drag_position(
            &snapshot,
            &configuration,
            OutputId(1),
            Point { x: 0, y: 0 },
            Point { x: 400, y: 1_080 },
        );
        assert_eq!(alongside, Point { x: 400, y: 1_080 });

        assert_eq!(
            constrain_drag_position(
                &snapshot,
                &configuration,
                OutputId(1),
                alongside,
                Point { x: 2_400, y: 1_080 },
            ),
            Point { x: 2_400, y: 1_080 }
        );
    }

    #[test]
    fn drag_collision_uses_rotated_fractionally_scaled_geometry() {
        let snapshot = crate::test_support::snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let first = configuration.outputs.get_mut(&OutputId(1)).unwrap();
        first.scale = crate::domain::Scale::new(1_250).unwrap();
        first.transform = crate::domain::Transform::Rotate90;
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = Point { x: 864, y: 0 };

        assert_eq!(
            constrain_drag_position(
                &snapshot,
                &configuration,
                OutputId(1),
                Point { x: 0, y: 0 },
                Point { x: 500, y: 0 },
            ),
            Point { x: 0, y: 0 }
        );
    }

    #[test]
    fn canvas_geometry_rounds_fractional_logical_sizes_up_like_the_domain() {
        let snapshot = crate::test_support::snapshot(1);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let configured = configuration.outputs.get_mut(&OutputId(1)).unwrap();
        configured.scale = crate::domain::Scale::new(1_333).unwrap();
        configured.transform = crate::domain::Transform::Rotate90;

        assert_eq!(
            logical_rectangle(&snapshot.outputs[&OutputId(1)], configured),
            Some(LogicalRectangle {
                x: 0,
                y: 0,
                width: 811,
                height: 1_441,
            })
        );
    }

    #[test]
    fn drag_keeps_the_last_valid_position_if_configuration_already_overlaps() {
        let snapshot = crate::test_support::snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .position = Point { x: 1_920, y: 0 };

        assert_eq!(
            constrain_drag_position(
                &snapshot,
                &configuration,
                OutputId(1),
                Point { x: 1_920, y: 0 },
                Point { x: 2_000, y: 0 },
            ),
            Point { x: 1_920, y: 0 }
        );
    }
}
