//! The canvas surface: camera control, hit testing, node dragging, and the
//! elements layered over the painted board.

use super::app::AppView;
use super::app::Overlay;
use super::canvas::{
    CanvasConnector, CanvasNodeFrame, MAX_SPRITE_SOURCE_BUILDS_PER_FRAME, ToolbarButtonPaint,
    VIEWPORT_CULL_MARGIN, ZoomPhase, paint_canvas_node, paint_connectors, paint_dot_grid,
    paint_node_toolbar, rect_is_visible,
};
use super::card::{
    ATTACHMENT_ROW_HEIGHT, COLLAPSED_PROMPT_LINES, CanvasNode, CardRect, EXPANDED_PROMPT_LINES,
    MEDIA_GAP, OutputLayout, PROMPT_LINE_HEIGHT, SHOW_MORE_HEIGHT, TILE_GAP, attached_text_height,
    filmstrip_cell_x, status_area_height,
};
use super::icons::Icon;
use super::keymap::{FitCanvas, ResetZoom, ZoomIn, ZoomOut, platform_shortcut};
use super::theme;
use super::tooltip::{tip, tip_with_shortcut};
use crate::layout::{CARD_WIDTH, Position, compute_positions};
use crate::model::{BoardNode, NodeStatus};
use crate::storage::now_ms;
use gpui::{
    AnyElement, Bounds, ClipboardItem, Context, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PinchEvent, Pixels, Point, Role, ScrollEvent, SharedString, Window, canvas, div,
    fill, point, prelude::*, px, size,
};
use image::Pixel;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) const NODE_TOOLBAR_HEIGHT: f32 = 36.;
/// World-space toolbar metrics; everything scales with the canvas zoom so the
/// toolbar keeps a fixed size relative to its card.
const TOOLBAR_BUTTON_HEIGHT: f32 = 26.;
const TOOLBAR_GAP: f32 = 2.;
/// Entrance timing of the hovered card's action bar, in seconds.
const TOOLBAR_STAGGER: f32 = 0.025;
const TOOLBAR_BUTTON_APPEAR: f32 = 0.2;
const TOOLBAR_EXIT: f32 = 0.14;
const TOOLBAR_CARD_GAP: f32 = 6.;
const TOOLBAR_RIGHT_MARGIN: f32 = 4.;
const MIN_ZOOM: f32 = 0.08;
const MAX_ZOOM: f32 = 2.;
/// How long zoom must hold still before sprites re-render for the new tier.
const ZOOM_SETTLE_DELAY: Duration = Duration::from_millis(150);
/// Only the elapsed-time label needs a clock. Generation activity arrives
/// through repository events; no decorative animation keeps the canvas busy.
const RUNNING_STATUS_INTERVAL: Duration = Duration::from_secs(1);
const MINIMAP_WIDTH: f32 = 142.;
const MINIMAP_HEIGHT: f32 = 96.;
const MINIMAP_RIGHT: f32 = 18.;
const MINIMAP_BOTTOM: f32 = 24.;
/// Vertical band reserved for the board switcher and gallery button.
const HEADER_CLEARANCE: f32 = 60.;
/// Vertical band the composer covers at the bottom of the canvas.
const COMPOSER_CLEARANCE: f32 = 100.;
/// Long enough to show where the camera went, short enough not to wait on.
const CAMERA_GLIDE: Duration = Duration::from_millis(220);

#[derive(Clone, Copy, PartialEq)]
pub(in crate::ui) struct Camera {
    x: f32,
    y: f32,
    zoom: f32,
}

/// A finite move of the camera to a destination, for jumps the user did not
/// steer by hand. Any direct pan or zoom cancels it.
pub(in crate::ui) struct CameraGlide {
    from: Camera,
    to: Camera,
    started: Instant,
}

/// Board order is also paint order. Keep the geometry packed so panning and
/// hit testing skip off-screen cards without chasing IDs or loading prompts.
#[derive(Default)]
pub(super) struct CanvasScene {
    pub(super) by_id: HashMap<String, usize>,
    pub(super) image_count: usize,
    cards: Vec<Option<CardBounds>>,
    edges: Vec<(usize, usize, bool)>,
}

#[derive(Clone, Copy)]
struct CardBounds {
    position: Position,
    height: f32,
    status: NodeStatus,
}

type DraggedCard = Option<(usize, Position)>;

impl CanvasScene {
    pub(super) fn new(nodes: &[BoardNode], cards: &[Arc<CanvasNode>]) -> Self {
        let by_id: HashMap<_, _> = nodes
            .iter()
            .enumerate()
            .map(|(i, node)| (node.id.clone(), i))
            .collect();
        let positions = compute_positions(nodes, |i| cards[i].scene.height);
        let cards = positions
            .into_iter()
            .zip(cards)
            .map(|(position, card)| {
                Some(CardBounds {
                    position: position?,
                    height: card.scene.height,
                    status: card.node.status,
                })
            })
            .collect();
        let mut edges = Vec::new();
        let mut image_count = 0;
        for (child, node) in nodes.iter().enumerate() {
            image_count += node.images.len();
            let parent = node.parent_id.iter().map(|id| (id, false));
            let merged = node.merged_from.iter().map(|id| (id, true));
            for (id, merged) in parent.chain(merged) {
                if let Some(&parent) = by_id.get(id) {
                    edges.push((parent, child, merged));
                }
            }
        }
        Self {
            by_id,
            image_count,
            cards,
            edges,
        }
    }

    pub(super) fn occupied(&self) -> impl Iterator<Item = (Position, f32)> + '_ {
        self.cards
            .iter()
            .flatten()
            .map(|card| (card.position, card.height))
    }

    fn card(&self, index: usize, drag: DraggedCard) -> Option<(Position, f32)> {
        let card = self.cards[index]?;
        let position = match drag {
            Some((dragged, current)) if dragged == index => current,
            _ => card.position,
        };
        Some((position, card.height))
    }

    fn bounds(&self, drag: DraggedCard) -> Option<(f32, f32, f32, f32)> {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for i in 0..self.cards.len() {
            let Some((position, height)) = self.card(i, drag) else {
                continue;
            };
            min_x = min_x.min(position.x);
            min_y = min_y.min(position.y);
            max_x = max_x.max(position.x + CARD_WIDTH);
            max_y = max_y.max(position.y + height);
        }
        (min_x.is_finite() && min_y.is_finite()).then_some((min_x, min_y, max_x, max_y))
    }

    fn connectors(&self, drag: DraggedCard) -> impl Iterator<Item = CanvasConnector> {
        self.edges
            .iter()
            .filter_map(move |&(parent, child, merged)| {
                let (from, height) = self.card(parent, drag)?;
                let (to, _) = self.card(child, drag)?;
                Some(CanvasConnector {
                    from_x: from.x + CARD_WIDTH / 2.,
                    from_y: from.y + height,
                    to_x: to.x + CARD_WIDTH / 2.,
                    to_y: to.y,
                    merged,
                })
            })
    }
}

pub(super) struct MinimapScene {
    min_x: f32,
    min_y: f32,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
    markers: Option<(f32, Arc<gpui::RenderImage>)>,
}

impl MinimapScene {
    pub(super) fn new(scene: &CanvasScene) -> Option<Self> {
        const PADDING: f32 = 6.;
        if scene.cards.len() < 2 {
            return None;
        }
        let (min_x, min_y, max_x, max_y) = scene.bounds(None)?;
        let world_width = (max_x - min_x).max(1.);
        let world_height = (max_y - min_y).max(1.);
        let scale = ((MINIMAP_WIDTH - PADDING * 2.) / world_width)
            .min((MINIMAP_HEIGHT - PADDING * 2.) / world_height);
        Some(Self {
            min_x,
            min_y,
            scale,
            offset_x: (MINIMAP_WIDTH - world_width * scale) / 2.,
            offset_y: (MINIMAP_HEIGHT - world_height * scale) / 2.,
            markers: None,
        })
    }

    /// The markers change only with the board or the display scale. Paint the
    /// moving viewport separately so camera motion costs one image and one quad.
    fn markers(&mut self, scene: &CanvasScene, density: f32) -> Arc<gpui::RenderImage> {
        if let Some((scale, image)) = &self.markers
            && *scale == density
        {
            return image.clone();
        }
        let px = |value: f32| (value * density).round() as u32;
        let mut pixels = image::RgbaImage::new(px(MINIMAP_WIDTH), px(MINIMAP_HEIGHT));
        for &CardBounds {
            position,
            height,
            status,
        } in scene.cards.iter().flatten()
        {
            let x = self.offset_x + (position.x - self.min_x) * self.scale;
            let y = self.offset_y + (position.y - self.min_y) * self.scale;
            let right = px(x + (CARD_WIDTH * self.scale).max(2.)).min(pixels.width());
            let bottom = px(y + (height * self.scale).max(2.)).min(pixels.height());
            let color = match status {
                NodeStatus::Running => theme::ACCENT,
                NodeStatus::Error => theme::DANGER,
                _ => theme::DIM,
            };
            // GPUI takes straight-alpha BGRA. Blend overlapping markers in board order.
            let [b, g, r, _] = color.to_le_bytes();
            let marker = image::Rgba([b, g, r, (0.78_f32 * 255.).round() as u8]);
            for row in px(y)..bottom {
                for col in px(x)..right {
                    let pixel = pixels.get_pixel_mut(col, row);
                    if pixel[3] == 0 {
                        *pixel = marker;
                    } else {
                        pixel.blend(&marker);
                    }
                }
            }
        }
        let image = Arc::new(gpui::RenderImage::new(vec![image::Frame::new(pixels)]));
        self.markers = Some((density, image.clone()));
        image
    }
}

#[derive(Clone, PartialEq)]
pub(super) enum CanvasClickTarget {
    Image {
        node_id: String,
        url: String,
    },
    TogglePrompt(String),
    Retry(String),
    NodeText(String),
    Toolbar {
        node_id: String,
        action: ToolbarAction,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ToolbarAction {
    Stop,
    Branch,
    Combine,
    Chat,
    Edit,
    Retry,
    Copy,
    Duplicate,
    Delete,
}

impl ToolbarAction {
    fn icon(self) -> Icon {
        match self {
            Self::Stop => Icon::Stop,
            Self::Branch => Icon::Branch,
            Self::Combine => Icon::Mix,
            Self::Chat => Icon::Chat,
            Self::Edit => Icon::Pencil,
            Self::Retry => Icon::Retry,
            Self::Copy => Icon::Copies,
            Self::Duplicate => Icon::Duplicate,
            Self::Delete => Icon::Trash,
        }
    }

    /// The name shown in the hover label above the icon button.
    fn hint(self) -> &'static str {
        match self {
            Self::Stop => "Stop generating",
            Self::Branch => "Branch (B)",
            Self::Combine => "Mix with another card (C)",
            Self::Chat => "Chat (T)",
            Self::Edit => "Edit prompt (E)",
            Self::Retry => "Regenerate (R)",
            Self::Copy => "Copy prompt",
            Self::Duplicate => "Duplicate (D)",
            Self::Delete => "Delete",
        }
    }

    fn color(self) -> gpui::Hsla {
        match self {
            Self::Stop | Self::Delete => theme::danger(),
            Self::Branch => theme::accent(),
            _ => theme::dim(),
        }
    }
}

const RUNNING_TOOLBAR_ACTIONS: [ToolbarAction; 5] = [
    ToolbarAction::Stop,
    ToolbarAction::Chat,
    ToolbarAction::Copy,
    ToolbarAction::Duplicate,
    ToolbarAction::Delete,
];
const IDLE_TOOLBAR_ACTIONS: [ToolbarAction; 8] = [
    ToolbarAction::Branch,
    ToolbarAction::Combine,
    ToolbarAction::Chat,
    ToolbarAction::Edit,
    ToolbarAction::Retry,
    ToolbarAction::Copy,
    ToolbarAction::Duplicate,
    ToolbarAction::Delete,
];

fn toolbar_button_width(_: ToolbarAction) -> f32 {
    TOOLBAR_BUTTON_HEIGHT + 4.
}

/// The card-local world-space rectangles of the hovered card's action buttons,
/// right-aligned above the card (or below it near the viewport top). Yields
/// rather than collects: hit testing walks this on every mouse move.
fn toolbar_layout(
    running: bool,
    below: bool,
    card_height: f32,
) -> impl Iterator<Item = (ToolbarAction, CardRect)> {
    let actions: &'static [ToolbarAction] = if running {
        &RUNNING_TOOLBAR_ACTIONS
    } else {
        &IDLE_TOOLBAR_ACTIONS
    };
    let total = actions
        .iter()
        .copied()
        .map(toolbar_button_width)
        .sum::<f32>()
        + TOOLBAR_GAP * actions.len().saturating_sub(1) as f32;
    let y = if below {
        card_height + TOOLBAR_CARD_GAP
    } else {
        -(TOOLBAR_CARD_GAP + TOOLBAR_BUTTON_HEIGHT)
    };
    let mut x = CARD_WIDTH - TOOLBAR_RIGHT_MARGIN - total;
    actions.iter().map(move |&action| {
        let width = toolbar_button_width(action);
        let rect = CardRect::new(x, y, width, TOOLBAR_BUTTON_HEIGHT);
        x += width + TOOLBAR_GAP;
        (action, rect)
    })
}

pub(super) enum DragState {
    Canvas {
        start: Point<Pixels>,
        origin: (f32, f32),
    },
    Lightbox {
        start: Point<Pixels>,
        origin: (f32, f32),
    },
    Node {
        id: String,
        start: Point<Pixels>,
        origin: Position,
        current: Option<Position>,
    },
    NodeClick {
        target: CanvasClickTarget,
        start: Point<Pixels>,
    },
}

fn pointer_moved(start: Point<Pixels>, position: Point<Pixels>) -> bool {
    f32::from(position.x - start.x).powi(2) + f32::from(position.y - start.y).powi(2) >= 9.
}

impl AppView {
    fn dragged_card(&self) -> DraggedCard {
        let DragState::Node {
            id,
            current: Some(position),
            ..
        } = self.drag.as_ref()?
        else {
            return None;
        };
        Some((*self.canvas_scene.by_id.get(id)?, *position))
    }

    pub(super) fn current_position(&self, id: &str) -> Option<Position> {
        let index = *self.canvas_scene.by_id.get(id)?;
        Some(self.canvas_scene.card(index, self.dragged_card())?.0)
    }

    fn fit_canvas(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some((min_x, min_y, max_x, max_y)) = self.canvas_scene.bounds(self.dragged_card())
        else {
            return;
        };
        // Fit into what the header and composer leave uncovered.
        let viewport = window.viewport_size();
        let width = f32::from(viewport.width) - 100.;
        let height = f32::from(viewport.height) - HEADER_CLEARANCE - COMPOSER_CLEARANCE - 40.;
        let zoom = (width / (max_x - min_x).max(1.))
            .min(height / (max_y - min_y).max(1.))
            .clamp(MIN_ZOOM, 1.);
        let free_centre_y =
            (HEADER_CLEARANCE + f32::from(viewport.height) - COMPOSER_CLEARANCE) / 2.;
        self.glide_camera_to(
            Camera {
                x: (f32::from(viewport.width) - (max_x - min_x) * zoom) / 2. - min_x * zoom,
                y: free_centre_y - (max_y - min_y) * zoom / 2. - min_y * zoom,
                zoom,
            },
            cx,
        );
    }

    /// Where the camera is, or where it is headed while a glide runs, so
    /// repeated zoom steps compound instead of restarting from mid-flight.
    fn camera_destination(&self) -> Camera {
        self.camera_glide.as_ref().map_or(
            Camera {
                x: self.camera_x,
                y: self.camera_y,
                zoom: self.zoom,
            },
            |glide| glide.to,
        )
    }

    fn glide_camera_to(&mut self, to: Camera, cx: &mut Context<Self>) {
        let from = Camera {
            x: self.camera_x,
            y: self.camera_y,
            zoom: self.zoom,
        };
        if from == to {
            return;
        }
        if from.zoom != to.zoom {
            // Sprites wait for the zoom to land, exactly as during a pinch.
            self.zoom_settled = false;
            self.zoom_settle_task.take();
        }
        self.camera_glide = Some(CameraGlide {
            from,
            to,
            started: Instant::now(),
        });
        cx.notify();
    }

    /// Hands the camera back to the user mid-glide.
    fn stop_camera_glide(&mut self, cx: &mut Context<Self>) {
        if self.camera_glide.take().is_some() && !self.zoom_settled {
            self.schedule_zoom_settle(cx);
        }
    }

    /// Moves the camera one frame along its glide. The world point under the
    /// viewport centre travels in a straight line while the zoom eases
    /// geometrically, which keeps the motion from swinging sideways.
    fn advance_camera_glide(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(glide) = &self.camera_glide else {
            return;
        };
        let (from, to) = (glide.from, glide.to);
        let progress = glide.started.elapsed().as_secs_f32() / CAMERA_GLIDE.as_secs_f32();
        if progress >= 1. {
            self.camera_glide = None;
            (self.camera_x, self.camera_y, self.zoom) = (to.x, to.y, to.zoom);
            if !self.zoom_settled {
                self.schedule_zoom_settle(cx);
            }
            return;
        }
        let eased = 1. - (1. - progress).powi(3);
        let viewport = window.viewport_size();
        let centre = (
            f32::from(viewport.width) / 2.,
            f32::from(viewport.height) / 2.,
        );
        let world = |camera: Camera| {
            (
                (centre.0 - camera.x) / camera.zoom,
                (centre.1 - camera.y) / camera.zoom,
            )
        };
        let (from_world, to_world) = (world(from), world(to));
        self.zoom = from.zoom * (to.zoom / from.zoom).powf(eased);
        self.camera_x = centre.0 - (from_world.0 + (to_world.0 - from_world.0) * eased) * self.zoom;
        self.camera_y = centre.1 - (from_world.1 + (to_world.1 - from_world.1) * eased) * self.zoom;
        window.request_animation_frame();
    }

    /// One zoom step about the viewport centre, for the buttons and shortcuts.
    fn zoom_step(&mut self, factor: f32, window: &Window, cx: &mut Context<Self>) {
        let camera = self.camera_destination();
        let zoom = (camera.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let viewport = window.viewport_size();
        let centre = (
            f32::from(viewport.width) / 2.,
            f32::from(viewport.height) / 2.,
        );
        self.glide_camera_to(
            Camera {
                x: centre.0 - (centre.0 - camera.x) / camera.zoom * zoom,
                y: centre.1 - (centre.1 - camera.y) / camera.zoom * zoom,
                zoom,
            },
            cx,
        );
    }

    pub(super) fn fit_action(
        &mut self,
        _: &FitCanvas,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.overlay, Overlay::None) {
            self.fit_canvas(window, cx)
        }
    }

    pub(super) fn zoom_in(&mut self, _: &ZoomIn, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_step(1.25, window, cx);
    }

    pub(super) fn zoom_out(&mut self, _: &ZoomOut, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_step(0.8, window, cx);
    }

    /// Returns the canvas to 1:1 without moving what is under the viewport centre.
    pub(super) fn reset_zoom(
        &mut self,
        _: &ResetZoom,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.overlay, Overlay::None) {
            return;
        }
        self.zoom_step(1. / self.camera_destination().zoom, window, cx);
    }

    fn zoom_at(&mut self, position: Point<Pixels>, factor: f32, cx: &mut Context<Self>) {
        self.stop_camera_glide(cx);
        let old = self.zoom;
        let new = (old * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        if new == old {
            return;
        }
        let world_x = (f32::from(position.x) - self.camera_x) / old;
        let world_y = (f32::from(position.y) - self.camera_y) / old;
        self.camera_x = f32::from(position.x) - world_x * new;
        self.camera_y = f32::from(position.y) - world_y * new;
        self.zoom = new;
        self.schedule_zoom_settle(cx);
        cx.notify();
    }

    fn schedule_zoom_settle(&mut self, cx: &mut Context<Self>) {
        self.zoom_settled = false;
        self.zoom_settle_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(ZOOM_SETTLE_DELAY).await;
            let _ = weak.update(cx, |view, cx| {
                view.zoom_settled = true;
                cx.notify();
            });
        }));
    }

    pub(super) fn locate_node(&mut self, node_id: &str, window: &Window, cx: &mut Context<Self>) {
        let Some(position) = self.current_position(node_id) else {
            return;
        };
        self.overlay = Overlay::None;
        self.glide_camera_to(
            Camera {
                x: f32::from(window.viewport_size().width) / 2. - (position.x + CARD_WIDTH / 2.),
                y: 100. - position.y,
                zoom: 1.,
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn render_canvas(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        self.advance_camera_glide(window, cx);
        let viewport = window.viewport_size();
        let minimap = self.render_minimap(window, cx);
        let zoom_controls = self.render_zoom_controls(cx);
        let viewport_width = f32::from(viewport.width);
        let viewport_height = f32::from(viewport.height);
        let now = now_ms();
        let drag = self.dragged_card();
        let scene = self.canvas_scene.clone();
        let visible_nodes = (0..scene.cards.len())
            .filter_map(|node_index| {
                let (position, height) = scene.card(node_index, drag)?;
                let screen_x = self.camera_x + position.x * self.zoom;
                let screen_y = self.camera_y + position.y * self.zoom;
                let height = height * self.zoom;
                rect_is_visible(
                    screen_x,
                    screen_y,
                    CARD_WIDTH * self.zoom,
                    height,
                    viewport_width,
                    viewport_height,
                    VIEWPORT_CULL_MARGIN,
                )
                .then(|| {
                    let node = &self.canvas_nodes[node_index].node;
                    CanvasNodeFrame {
                        node_index,
                        screen_x,
                        screen_y,
                        height,
                        targeted: self.targets.iter().any(|target| target.node_id == node.id),
                        status_line: (node.status == NodeStatus::Running)
                            .then(|| self.running_status_line(node, now)),
                    }
                })
            })
            .collect::<Vec<_>>();
        self.sync_running_tick(
            visible_nodes
                .iter()
                .any(|frame| frame.status_line.is_some())
                && window.is_window_active(),
            cx,
        );

        let toolbar_for = |node_id: &str, exit: Option<f32>| {
            visible_nodes.iter().find_map(|frame| {
                let node = self.canvas_nodes.get(frame.node_index)?;
                (node.node.id == node_id).then(|| self.toolbar_paint_buttons(node, frame, exit))
            })
        };
        // A bar that is fading out paints first, under any bar fading in.
        let exiting_toolbar = self.toolbar_exit.as_ref().and_then(|(node_id, left_at)| {
            let elapsed = left_at.elapsed().as_secs_f32();
            (elapsed < TOOLBAR_EXIT).then(|| toolbar_for(node_id, Some(elapsed)))?
        });
        let toolbar_buttons = self
            .hovered_node
            .as_deref()
            .and_then(|hovered_id| toolbar_for(hovered_id, None));
        if exiting_toolbar.is_none() {
            self.toolbar_exit = None;
        }
        let canvas_nodes = self.canvas_nodes.clone();
        let image_cache = self.image_cache.clone();
        let sprite_cache = self.sprite_cache.clone();
        let zoom = self.zoom;
        let phase = ZoomPhase::new(self.zoom_settled, visible_nodes.len());
        let camera_x = self.camera_x;
        let camera_y = self.camera_y;
        let background = canvas(
            |_, _, _| (),
            move |bounds, _, window, cx| {
                paint_dot_grid(bounds, camera_x, camera_y, zoom, window);
                paint_connectors(
                    scene.connectors(drag),
                    camera_x,
                    camera_y,
                    zoom,
                    viewport_width,
                    viewport_height,
                    window,
                );
                let mut sprite_source_budget = MAX_SPRITE_SOURCE_BUILDS_PER_FRAME;
                let mut deferred_sprite_source = false;
                for frame in &visible_nodes {
                    if let Some(node) = canvas_nodes.get(frame.node_index) {
                        deferred_sprite_source |= paint_canvas_node(
                            frame,
                            node,
                            zoom,
                            phase,
                            &image_cache,
                            &sprite_cache,
                            &mut sprite_source_budget,
                            window,
                            cx,
                        );
                    }
                }
                if deferred_sprite_source {
                    let entity = window.current_view();
                    window.on_next_frame(move |_, cx| cx.notify(entity));
                }
                if let Some(buttons) = &exiting_toolbar {
                    paint_node_toolbar(buttons, zoom, window, cx);
                }
                if let Some(buttons) = &toolbar_buttons {
                    paint_node_toolbar(buttons, zoom, window, cx);
                }
            },
        )
        .size_full();

        let cursor = match &self.drag {
            Some(DragState::Canvas { .. }) => gpui::CursorStyle::ClosedHand,
            Some(DragState::Node { .. }) => gpui::CursorStyle::ClosedHand,
            Some(DragState::NodeClick { .. }) => gpui::CursorStyle::PointingHand,
            _ if self.hovered_node.is_some() => gpui::CursorStyle::PointingHand,
            _ => gpui::CursorStyle::OpenHand,
        };
        let mut layer = div()
            .id("canvas")
            .absolute()
            .inset_0()
            .overflow_hidden()
            .bg(theme::background())
            .cursor(cursor)
            .on_scroll(
                cx.listener(|this, event: &ScrollEvent, _, cx| this.scroll_canvas(event, cx)),
            )
            // Capture phase: bubble-phase pinch only fires when the canvas itself
            // is hovered, so any chrome on top would block zooming. `pinch_canvas`
            // stays inert while an overlay owns the screen.
            .capture_pinch(
                cx.listener(|this, event: &PinchEvent, _, cx| this.pinch_canvas(event, cx)),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.canvas_mouse_down(event, window, cx);
                }),
            )
            .child(background);
        if let Some(minimap) = minimap {
            layer = layer.child(minimap);
        }
        layer.child(zoom_controls).into_any_element()
    }

    /// Update elapsed time only while running cards are visible in the active window.
    pub(super) fn sync_running_tick(&mut self, active: bool, cx: &mut Context<Self>) {
        if !active {
            self.running_tick_task.take();
            return;
        }
        if self.running_tick_task.is_some() {
            return;
        }

        self.running_tick_task = Some(cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(RUNNING_STATUS_INTERVAL)
                    .await;
                if weak.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        }));
    }

    fn running_status_line(&self, node: &BoardNode, now: i64) -> SharedString {
        let started = node.run_started_at.unwrap_or(node.created_at);
        let activity = self
            .activity
            .get(&node.id)
            .map(|activity| friendly_activity(activity))
            .unwrap_or_else(|| "Working".into());
        format!(
            "{} · {activity}",
            format_elapsed((now - started).max(0) / 1_000)
        )
        .into()
    }

    /// The zoom readout doubles as a reset button. The cluster lives in the
    /// bottom-left corner, the only edge the composer and minimap leave free.
    fn render_zoom_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .role(Role::Button)
                .flex()
                .items_center()
                .justify_center()
                .size(px(24.))
                .rounded_md()
                .text_sm()
                .text_color(theme::dim())
                .cursor_pointer()
                .hover(|style| style.bg(theme::hover()).text_color(theme::ink()))
                .child(label)
        };
        div()
            .id("zoom-controls")
            .absolute()
            .left(px(MINIMAP_RIGHT))
            .bottom(px(MINIMAP_BOTTOM))
            .flex()
            .items_center()
            .gap_1()
            .rounded_lg()
            .border_1()
            .border_color(theme::line())
            .bg(theme::raised().opacity(0.94))
            .p(px(3.))
            .block_mouse_except_scroll()
            .child(
                button("zoom-out", "−")
                    .aria_label("Zoom out")
                    .tooltip(tip_with_shortcut(
                        "Zoom out",
                        Some(platform_shortcut("⌘−", "Ctrl+−")),
                    ))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.zoom_out(&ZoomOut, window, cx)),
                    ),
            )
            .child(
                div()
                    .id("zoom-level")
                    .role(Role::Button)
                    .aria_label("Reset zoom to actual size")
                    .px_1()
                    .min_w(px(42.))
                    .text_center()
                    .text_xs()
                    .text_color(theme::dim())
                    .cursor_pointer()
                    .hover(|style| style.text_color(theme::ink()))
                    .tooltip(tip_with_shortcut(
                        "Actual size",
                        Some(platform_shortcut("⌘0", "Ctrl+0")),
                    ))
                    .child(format!("{}%", (self.zoom * 100.).round() as i32))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.reset_zoom(&ResetZoom, window, cx)),
                    ),
            )
            .child(
                button("zoom-in", "+")
                    .aria_label("Zoom in")
                    .tooltip(tip_with_shortcut(
                        "Zoom in",
                        Some(platform_shortcut("⌘+", "Ctrl++")),
                    ))
                    .on_click(cx.listener(|this, _, window, cx| this.zoom_in(&ZoomIn, window, cx))),
            )
            .child(
                button("zoom-fit", "⤢")
                    .aria_label("Fit board to view")
                    .tooltip(tip_with_shortcut("Fit board to view", Some("F")))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.fit_action(&FitCanvas, window, cx)),
                    ),
            )
            .into_any_element()
    }

    /// Cards near the top of the viewport carry their toolbar underneath, so it
    /// is never clipped off screen or buried under the board switcher.
    pub(super) fn node_toolbar_is_below(&self, screen_y: f32) -> bool {
        screen_y - NODE_TOOLBAR_HEIGHT * self.zoom < HEADER_CLEARANCE
    }

    /// Screen-space paint data for the hovered card's toolbar.
    /// The hovered card's bar, or with `exit` (seconds since the pointer
    /// left) the same bar fading out without hover highlights.
    fn toolbar_paint_buttons(
        &self,
        canvas_node: &CanvasNode,
        frame: &CanvasNodeFrame,
        exit: Option<f32>,
    ) -> Vec<ToolbarButtonPaint> {
        let running = canvas_node.node.status == NodeStatus::Running;
        let elapsed = self
            .toolbar_appeared_at
            .map_or(f32::INFINITY, |shown| shown.elapsed().as_secs_f32());
        let below = self.node_toolbar_is_below(frame.screen_y);
        let card_height = self.card_height(&canvas_node.node);
        toolbar_layout(running, below, card_height)
            .enumerate()
            .map(|(index, (action, rect))| ToolbarButtonPaint {
                // Buttons pop in one after another.
                appear: match exit {
                    Some(exit) => 1. - (exit / TOOLBAR_EXIT).clamp(0., 1.),
                    None => ((elapsed - index as f32 * TOOLBAR_STAGGER) / TOOLBAR_BUTTON_APPEAR)
                        .clamp(0., 1.),
                },
                bounds: Bounds::new(
                    point(
                        px(frame.screen_x + rect.x * self.zoom),
                        px(frame.screen_y + rect.y * self.zoom),
                    ),
                    size(px(rect.width * self.zoom), px(rect.height * self.zoom)),
                ),
                hint: if action == ToolbarAction::Copy && !canvas_node.node.images.is_empty() {
                    "Copy image".into()
                } else {
                    action.hint().into()
                },
                icon: action.icon(),
                color: action.color(),
                hovered: exit.is_none() && self.hovered_toolbar_button == Some(index),
            })
            .collect()
    }

    /// Which toolbar button, if any, sits under `position` on this card.
    fn toolbar_action_at(
        &self,
        canvas_node: &CanvasNode,
        position: Point<Pixels>,
        world_position: Position,
    ) -> Option<(usize, ToolbarAction)> {
        let local_x = (f32::from(position.x) - self.camera_x) / self.zoom - world_position.x;
        let local_y = (f32::from(position.y) - self.camera_y) / self.zoom - world_position.y;
        let running = canvas_node.node.status == NodeStatus::Running;
        let screen_y = self.camera_y + world_position.y * self.zoom;
        let below = self.node_toolbar_is_below(screen_y);
        let card_height = self.card_height(&canvas_node.node);
        toolbar_layout(running, below, card_height)
            .enumerate()
            .find_map(|(index, (action, rect))| {
                (local_x >= rect.x
                    && local_x <= rect.x + rect.width
                    && local_y >= rect.y
                    && local_y <= rect.y + rect.height)
                    .then_some((index, action))
            })
    }

    fn render_minimap(&mut self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let viewport = window.viewport_size();
        let scene = self.minimap_scene.as_mut()?;
        let min_x = scene.min_x;
        let min_y = scene.min_y;
        let scale = scene.scale;
        let offset_x = scene.offset_x;
        let offset_y = scene.offset_y;
        let markers = scene.markers(&self.canvas_scene, window.scale_factor());
        let viewport_width = f32::from(viewport.width);
        let viewport_height = f32::from(viewport.height);
        let visible_world_x = -self.camera_x / self.zoom;
        let visible_world_y = -self.camera_y / self.zoom;
        let visible_rect = (
            offset_x + (visible_world_x - min_x) * scale,
            offset_y + (visible_world_y - min_y) * scale,
            viewport_width / self.zoom * scale,
            viewport_height / self.zoom * scale,
        );
        let map = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let image_bounds =
                    Bounds::new(bounds.origin, size(px(MINIMAP_WIDTH), px(MINIMAP_HEIGHT)));
                let _ = window.paint_image(bounds, image_bounds, px(0.).into(), markers, 0, false);
                window.paint_quad(fill(
                    Bounds::new(
                        point(
                            bounds.left() + px(visible_rect.0),
                            bounds.top() + px(visible_rect.1),
                        ),
                        size(px(visible_rect.2), px(visible_rect.3)),
                    ),
                    theme::accent().opacity(0.18),
                ));
            },
        )
        .size_full();
        let origin_x = viewport_width - MINIMAP_RIGHT - MINIMAP_WIDTH;
        let origin_y = viewport_height - MINIMAP_BOTTOM - MINIMAP_HEIGHT;
        Some(
            div()
                .id("minimap")
                .accessibility_id("codex-image.minimap")
                .role(Role::Button)
                .aria_label("Canvas minimap. Click to move the camera")
                .absolute()
                .right(px(MINIMAP_RIGHT))
                .bottom(px(MINIMAP_BOTTOM))
                .w(px(MINIMAP_WIDTH))
                .h(px(MINIMAP_HEIGHT))
                .overflow_hidden()
                .rounded_lg()
                .border_1()
                .border_color(theme::line())
                .bg(theme::raised().opacity(0.94))
                .cursor_pointer()
                .hover(|style| style.border_color(theme::faint()))
                .tooltip(tip("Click to jump the camera"))
                .block_mouse_except_scroll()
                .child(map)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        let local_x = f32::from(event.position.x) - origin_x;
                        let local_y = f32::from(event.position.y) - origin_y;
                        let world_x = min_x + (local_x - offset_x) / scale;
                        let world_y = min_y + (local_y - offset_y) / scale;
                        let zoom = this.camera_destination().zoom;
                        this.glide_camera_to(
                            Camera {
                                x: viewport_width / 2. - world_x * zoom,
                                y: viewport_height / 2. - world_y * zoom,
                                zoom,
                            },
                            cx,
                        );
                    }),
                )
                .into_any_element(),
        )
    }

    fn canvas_node_at(&self, position: Point<Pixels>) -> Option<(usize, Position)> {
        let x = f32::from(position.x);
        let y = f32::from(position.y);
        let drag = self.dragged_card();
        (0..self.canvas_scene.cards.len()).rev().find_map(|index| {
            let (world_position, height) = self.canvas_scene.card(index, drag)?;
            let screen_x = self.camera_x + world_position.x * self.zoom;
            let width = CARD_WIDTH * self.zoom;
            if x < screen_x || x > screen_x + width {
                return None;
            }
            let screen_y = self.camera_y + world_position.y * self.zoom;
            let height = height * self.zoom;
            // The toolbar scales with the card, so its strip matches the
            // card's width on whichever side of the card it is drawn.
            let toolbar_height = NODE_TOOLBAR_HEIGHT * self.zoom;
            let (top, bottom) = if self.node_toolbar_is_below(screen_y) {
                (screen_y, screen_y + height + toolbar_height)
            } else {
                (screen_y - toolbar_height, screen_y + height)
            };
            (y >= top && y <= bottom).then_some((index, world_position))
        })
    }

    fn canvas_click_target(
        &self,
        canvas_node: &CanvasNode,
        position: Point<Pixels>,
        world_position: Position,
    ) -> Option<CanvasClickTarget> {
        if let Some((_, action)) = self.toolbar_action_at(canvas_node, position, world_position) {
            return Some(CanvasClickTarget::Toolbar {
                node_id: canvas_node.node.id.clone(),
                action,
            });
        }
        let local_x = (f32::from(position.x) - self.camera_x) / self.zoom - world_position.x;
        let local_y = (f32::from(position.y) - self.camera_y) / self.zoom - world_position.y;
        let expanded = self.expanded_prompts.contains(&canvas_node.node.id);
        let prompt_clamped = canvas_node.prompt_lines.len() > COLLAPSED_PROMPT_LINES;
        let visible_lines = if expanded {
            canvas_node.prompt_lines.len().min(EXPANDED_PROMPT_LINES)
        } else {
            canvas_node
                .collapsed_prompt_lines
                .len()
                .min(COLLAPSED_PROMPT_LINES)
        }
        .max(1);
        let prompt_height = 24.
            + visible_lines as f32 * PROMPT_LINE_HEIGHT
            + if prompt_clamped { SHOW_MORE_HEIGHT } else { 0. };
        if prompt_clamped
            && local_y >= 13. + visible_lines as f32 * PROMPT_LINE_HEIGHT
            && local_y <= prompt_height
        {
            return Some(CanvasClickTarget::TogglePrompt(canvas_node.node.id.clone()));
        }

        let attachment_height = if canvas_node.attachment_images.is_empty() {
            0.
        } else {
            ATTACHMENT_ROW_HEIGHT
        };
        // Mirrors the 36px thumbnails `card_scene` paints every 42px.
        let thumb_x = local_x - 14.;
        if (prompt_height + 8. ..=prompt_height + 44.).contains(&local_y)
            && thumb_x >= 0.
            && thumb_x % 42. <= 36.
            && let Some(url) = canvas_node.node.attachments.get((thumb_x / 42.) as usize)
        {
            return Some(CanvasClickTarget::Image {
                node_id: canvas_node.node.id.clone(),
                url: url.clone(),
            });
        }
        let media_top = prompt_height + attachment_height + 26. + MEDIA_GAP;
        let media_y = local_y - media_top;
        if media_y >= 0. && media_y <= canvas_node.output_layout.height() {
            let image_index = match &canvas_node.output_layout {
                OutputLayout::None => None,
                OutputLayout::Tiles { cells, .. } => cells.iter().find_map(|cell| {
                    (local_x >= cell.x
                        && local_x <= cell.x + cell.width
                        && media_y >= cell.y
                        && media_y <= cell.y + cell.height)
                        .then_some(cell.index)
                }),
                OutputLayout::Filmstrip {
                    hero_height,
                    compact_count,
                    strip_cell_width,
                    ..
                } => {
                    if media_y <= *hero_height {
                        Some(0)
                    } else {
                        let strip_y = media_y - *hero_height - TILE_GAP;
                        if strip_y < 0. || strip_y > *strip_cell_width {
                            None
                        } else {
                            (0..*compact_count).find_map(|compact_index| {
                                let x = filmstrip_cell_x(compact_index, *strip_cell_width);
                                (local_x >= x && local_x <= x + *strip_cell_width)
                                    .then_some(compact_index + 1)
                            })
                        }
                    }
                }
            };
            if let Some(image) =
                image_index.and_then(|index| canvas_node.displayed_images.get(index))
            {
                return Some(CanvasClickTarget::Image {
                    node_id: canvas_node.node.id.clone(),
                    url: image.url.clone(),
                });
            }
        }

        let status_y = media_top + canvas_node.output_layout.height();
        let in_retry = match canvas_node.node.status {
            NodeStatus::Error if canvas_node.displayed_images.is_empty() => {
                let retry_top = status_y + 88. + attached_text_height(&canvas_node.node);
                (CARD_WIDTH / 2. - 29. ..=CARD_WIDTH / 2. + 29.).contains(&local_x)
                    && (retry_top..=retry_top + 26.).contains(&local_y)
            }
            NodeStatus::Error | NodeStatus::Stopped => {
                (CARD_WIDTH - 68. ..=CARD_WIDTH - 14.).contains(&local_x)
                    && (status_y..=status_y + status_area_height(&canvas_node.node))
                        .contains(&local_y)
            }
            NodeStatus::Running | NodeStatus::Done => false,
        };
        if in_retry {
            return Some(CanvasClickTarget::Retry(canvas_node.node.id.clone()));
        }
        // The status area shows only a truncated line; clicking it opens the
        // full text and error message in a popup.
        let has_message = !canvas_node.node.text.is_empty()
            || canvas_node
                .node
                .error
                .as_ref()
                .is_some_and(|e| !e.is_empty());
        if has_message
            && canvas_node.node.status != NodeStatus::Running
            && (status_y..=status_y + status_area_height(&canvas_node.node)).contains(&local_y)
        {
            return Some(CanvasClickTarget::NodeText(canvas_node.node.id.clone()));
        }
        None
    }

    fn canvas_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.overlay, Overlay::None) {
            return;
        }
        window.focus(&self.focus, cx);
        self.stop_camera_glide(cx);
        if let Some((index, origin)) = self.canvas_node_at(event.position) {
            let canvas_node = &self.canvas_nodes[index];
            self.drag = match self.canvas_click_target(canvas_node, event.position, origin) {
                Some(target) => Some(DragState::NodeClick {
                    target,
                    start: event.position,
                }),
                None => Some(DragState::Node {
                    id: canvas_node.node.id.clone(),
                    start: event.position,
                    origin,
                    current: None,
                }),
            };
        } else {
            self.drag = Some(DragState::Canvas {
                start: event.position,
                origin: (self.camera_x, self.camera_y),
            });
        }
        cx.notify();
    }

    fn scroll_canvas(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        if !matches!(self.overlay, Overlay::None) {
            return;
        }
        let delta = event.delta.pixel_delta(px(18.));
        if event.modifiers.control || event.modifiers.platform {
            let factor = (-f32::from(delta.y) * 0.004).exp();
            self.zoom_at(event.position, factor, cx);
        } else {
            self.stop_camera_glide(cx);
            self.camera_x += f32::from(delta.x);
            self.camera_y += f32::from(delta.y);
            cx.notify();
        }
    }

    fn pinch_canvas(&mut self, event: &PinchEvent, cx: &mut Context<Self>) {
        if matches!(self.overlay, Overlay::None) {
            self.zoom_at(event.position, 1. + event.delta, cx)
        }
    }

    pub(super) fn mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.overlay, Overlay::None) {
            return;
        }
        match &mut self.drag {
            Some(DragState::NodeClick { start, .. })
                if event.dragging() && pointer_moved(*start, event.position) =>
            {
                self.drag = None;
                cx.notify();
            }
            Some(DragState::Canvas { start, origin }) if event.dragging() => {
                self.camera_x = origin.0 + f32::from(event.position.x - start.x);
                self.camera_y = origin.1 + f32::from(event.position.y - start.y);
                cx.notify();
            }
            Some(DragState::Node {
                current,
                start,
                origin,
                ..
            }) if event.dragging() && pointer_moved(*start, event.position) => {
                *current = Some(Position {
                    x: origin.x + f32::from(event.position.x - start.x) / self.zoom,
                    y: origin.y + f32::from(event.position.y - start.y) / self.zoom,
                });
                cx.notify();
            }
            _ if !event.dragging() => {
                let hit = self.canvas_node_at(event.position);
                let hovered = hit
                    .and_then(|(index, _)| self.canvas_nodes.get(index))
                    .map(|node| node.node.id.clone());
                let hovered_button = hit.and_then(|(index, world_position)| {
                    let canvas_node = self.canvas_nodes.get(index)?;
                    self.toolbar_action_at(canvas_node, event.position, world_position)
                        .map(|(button_index, _)| button_index)
                });
                if hovered != self.hovered_node || hovered_button != self.hovered_toolbar_button {
                    if hovered != self.hovered_node {
                        let now = std::time::Instant::now();
                        self.toolbar_appeared_at = hovered.is_some().then_some(now);
                        // The bar being left fades out; returning to a card
                        // that is still fading out simply re-enters it.
                        self.toolbar_exit = self
                            .hovered_node
                            .take()
                            .filter(|previous| Some(previous) != hovered.as_ref())
                            .map(|previous| (previous, now));
                    }
                    self.hovered_node = hovered;
                    self.hovered_toolbar_button = hovered_button;
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    pub(super) fn mouse_up(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.overlay, Overlay::None) {
            self.drag = None;
            return;
        }
        let drag = self.drag.take();
        if let Some(DragState::Node {
            id,
            current: Some(position),
            ..
        }) = drag
        {
            self.on_board(cx, |this, board_id, cx| {
                // Pin every still-automatic card where it stands, not just
                // the dragged one. Otherwise the tree layout re-centres the
                // remaining cards and they flow into the space the user
                // just cleared.
                let mut positions: Vec<(String, f32, f32)> = this
                    .board
                    .iter()
                    .flat_map(|board| &board.nodes)
                    .filter(|node| node.id != id && (node.x.is_none() || node.y.is_none()))
                    .filter_map(|node| {
                        let current = this.current_position(&node.id)?;
                        Some((node.id.clone(), current.x, current.y))
                    })
                    .collect();
                positions.push((id.clone(), position.x, position.y));
                this.engine.repository().move_nodes(board_id, &positions)?;
                // Refresh the cheap immutable snapshot immediately so no
                // card falls back to its pre-drag slot while the async
                // repository event is still queued.
                this.board = this.engine.repository().board_snapshot(board_id);
                this.refresh_layout(cx);
                Ok(())
            });
        } else if let Some(DragState::NodeClick { target, start }) = drag {
            // A click commits only on the original target. Dragging away must
            // not open an image, retry a generation, or delete a node.
            let released_target =
                self.canvas_node_at(event.position)
                    .and_then(|(index, origin)| {
                        self.canvas_click_target(&self.canvas_nodes[index], event.position, origin)
                    });
            if pointer_moved(start, event.position) || released_target.as_ref() != Some(&target) {
                cx.notify();
                return;
            }
            match target {
                CanvasClickTarget::Image { node_id, url } => {
                    self.open_lightbox(node_id, url, window, cx);
                }
                CanvasClickTarget::TogglePrompt(node_id) => {
                    if !self.expanded_prompts.remove(&node_id) {
                        self.expanded_prompts.insert(node_id);
                    }
                    self.refresh_layout(cx);
                }
                CanvasClickTarget::Retry(node_id) => self.regenerate_node(&node_id, window, cx),
                CanvasClickTarget::NodeText(node_id) => {
                    self.overlay = Overlay::NodeText(node_id);
                }
                CanvasClickTarget::Toolbar { node_id, action } => {
                    self.run_toolbar_action(&node_id, action, window, cx)
                }
            }
        }
        cx.notify();
    }

    fn run_toolbar_action(
        &mut self,
        node_id: &str,
        action: ToolbarAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            ToolbarAction::Stop => self.engine.stop_node(node_id),
            ToolbarAction::Branch => self.branch_node(node_id, None, window, cx),
            ToolbarAction::Combine => self.combine_node(node_id, None, window, cx),
            ToolbarAction::Chat => self.open_chat(node_id, window, cx),
            ToolbarAction::Edit => self.edit_node(node_id, window, cx),
            ToolbarAction::Retry => self.regenerate_node(node_id, window, cx),
            ToolbarAction::Copy => {
                // A finished card copies its first image; otherwise the prompt.
                let image_path = self.node(node_id).and_then(|node| {
                    let url = node.images.first()?;
                    let board_id = self.board_id.as_deref()?;
                    self.engine.repository().image_path(board_id, url)
                });
                if let Some(path) = image_path {
                    self.copy_image(&path, cx);
                } else if let Some(node) = self.node(node_id) {
                    cx.write_to_clipboard(ClipboardItem::new_string(node.prompt.clone()));
                    self.show_toast("Prompt copied".into(), false, None, cx);
                }
            }
            ToolbarAction::Duplicate => self.duplicate_node(node_id, window, cx),
            ToolbarAction::Delete => self.delete_node(node_id, cx),
        }
    }
}

/// "45s", "1m 52s", "1h 03m".
fn format_elapsed(seconds: i64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

/// Turns Codex's raw activity (a reasoning headline or a shell command) into a
/// short phrase that fits the card footer.
fn friendly_activity(activity: &str) -> String {
    const MAX_CHARS: usize = 34;
    let phrase = if let Some(command) = activity.strip_prefix("Running: ") {
        if command.contains("--condition-image") {
            "Preparing a reference image".to_owned()
        } else {
            "Running a command".to_owned()
        }
    } else {
        activity
            .replace("**", "")
            .replace('`', "")
            .trim()
            .to_owned()
    };
    if phrase.chars().count() > MAX_CHARS {
        let cut: String = phrase.chars().take(MAX_CHARS - 1).collect();
        format!("{}…", cut.trim_end())
    } else if phrase.is_empty() {
        "Working".to_owned()
    } else {
        phrase
    }
}

#[cfg(test)]
mod bench;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        generation::GenerationEngine,
        storage::{DataPaths, Repository},
    };

    #[test]
    fn footer_activity_is_short_and_readable() {
        assert_eq!(
            friendly_activity("Running: /usr/bin/bash -lc 'cat /home/x/prompt.md'"),
            "Running a command"
        );
        assert_eq!(
            friendly_activity("Running: codex-image --condition-image a.png b.png"),
            "Preparing a reference image"
        );
        assert_eq!(
            friendly_activity("**Planning the illustration**"),
            "Planning the illustration"
        );
        assert!(friendly_activity(&"word ".repeat(30)).ends_with('…'));
        assert_eq!(format_elapsed(5), "5s");
        assert_eq!(format_elapsed(112), "1m 52s");
        assert_eq!(format_elapsed(3725), "1h 02m");
    }
    use gpui::TestAppContext;

    pub(super) fn test_engine() -> (
        tempfile::TempDir,
        GenerationEngine,
        async_channel::Receiver<crate::storage::RepositoryEvent>,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let paths = DataPaths::at(
            directory.path().to_owned(),
            directory.path().join("generated"),
        );
        std::fs::write(&paths.boards_file, serde_json::to_vec(&serde_json::json!([{
            "id": "board", "title": "Test board", "createdAt": 0,
            "nodes": [{"id": "node", "prompt": "A long prompt ".repeat(60), "createdAt": 0, "status": "done"}]
        }])).unwrap()).unwrap();
        let (sender, _repository_events) = async_channel::unbounded();
        let engine = GenerationEngine::new(Repository::open_at(paths, sender).unwrap());
        // These tests drive the view directly. Keep the real writer thread
        // from waking GPUI's deterministic foreground executor.
        let (_sender, receiver) = async_channel::unbounded();
        (directory, engine, receiver)
    }

    #[gpui::test]
    fn a_drag_follows_the_card_across_a_board_reorder(cx: &mut TestAppContext) {
        let (_directory, engine, receiver) = test_engine();
        let handle = cx.add_window(move |window, cx| AppView::new(engine, receiver, window, cx));
        handle
            .update(cx, |view, window, cx| {
                let start = point(px(view.camera_x + 20.), px(view.camera_y + 20.));
                view.canvas_mouse_down(
                    &MouseDownEvent {
                        position: start,
                        button: MouseButton::Left,
                        ..Default::default()
                    },
                    window,
                    cx,
                );
                let pointer = start + point(px(450.), px(50.));
                view.mouse_move(
                    &MouseMoveEvent {
                        position: pointer,
                        pressed_button: Some(MouseButton::Left),
                        ..Default::default()
                    },
                    window,
                    cx,
                );

                let board = Arc::make_mut(view.board.as_mut().unwrap());
                let mut child = board.nodes[0].clone();
                child.id = "child".into();
                child.parent_id = Some("node".into());
                board.nodes.insert(0, child);
                view.refresh_layout(cx);

                let moved = Position { x: 450., y: 50. };
                assert_eq!(view.canvas_node_at(pointer), Some((1, moved)));
                assert_eq!(view.canvas_node_at(start), None);
                let edge = view
                    .canvas_scene
                    .connectors(view.dragged_card())
                    .next()
                    .unwrap();
                assert_eq!(edge.from_x, moved.x + CARD_WIDTH / 2.);
                assert_eq!(edge.from_y, moved.y + view.canvas_nodes[1].scene.height);
                assert_eq!(edge.to_x, CARD_WIDTH / 2.);
            })
            .unwrap();
    }

    #[test]
    fn minimap_reuses_markers_at_the_same_scale_and_preserves_status_colors() {
        let marker = |x, status| {
            Some(CardBounds {
                position: Position { x, y: 0. },
                height: 300.,
                status,
            })
        };
        let scene = CanvasScene {
            cards: vec![
                marker(0., NodeStatus::Running),
                marker(500., NodeStatus::Error),
            ],
            ..Default::default()
        };
        let mut map = MinimapScene::new(&scene).unwrap();
        let image = map.markers(&scene, 1.);
        assert!(Arc::ptr_eq(&image, &map.markers(&scene, 1.)));
        let retina = map.markers(&scene, 2.);
        assert_eq!(retina.size(0).width.0, 2 * image.size(0).width.0);
        for color in [theme::ACCENT, theme::DANGER] {
            let [b, g, r, _] = color.to_le_bytes();
            let (pixels, _) = retina.as_bytes(0).unwrap().as_chunks::<4>();
            assert!(pixels.contains(&[b, g, r, 199]));
        }
    }

    #[gpui::test]
    fn zoom_preserves_pointer_anchor_and_waits_for_the_last_input(cx: &mut TestAppContext) {
        let (_directory, engine, receiver) = test_engine();
        let handle = cx.add_window(move |window, cx| AppView::new(engine, receiver, window, cx));
        let anchor = point(px(320.), px(240.));
        handle
            .update(cx, |view, _, cx| {
                let world = (
                    (320. - view.camera_x) / view.zoom,
                    (240. - view.camera_y) / view.zoom,
                );
                // Resting at zoom 1 prepares the finest tier for the next
                // gesture to scale; the coarser tiers wait for a settle.
                assert!(view.canvas_nodes[0].sprite_image_is_initialized(2));
                view.zoom_at(anchor, 0.25, cx);
                assert_eq!((320. - view.camera_x) / view.zoom, world.0);
                assert_eq!((240. - view.camera_y) / view.zoom, world.1);
                assert!(!view.zoom_settled);
            })
            .unwrap();
        cx.update_window(handle.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        handle
            .update(cx, |view, _, _| {
                assert!(!view.canvas_nodes[0].sprite_image_is_initialized(1));
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(100));
        handle
            .update(cx, |view, _, cx| view.zoom_at(anchor, 0.8, cx))
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        handle
            .update(cx, |view, _, _| assert!(!view.zoom_settled))
            .unwrap();
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        handle
            .update(cx, |view, _, _| assert!(view.zoom_settled))
            .unwrap();
        cx.update_window(handle.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        handle
            .update(cx, |view, _, _| {
                assert!(view.canvas_nodes[0].sprite_image_is_initialized(1));
            })
            .unwrap();
    }

    #[gpui::test]
    fn dragging_away_cancels_a_card_click_even_if_the_pointer_returns(cx: &mut TestAppContext) {
        let (_directory, engine, receiver) = test_engine();
        let handle = cx.add_window(move |window, cx| AppView::new(engine, receiver, window, cx));
        handle
            .update(cx, |view, window, cx| {
                let origin = view.current_position("node").unwrap();
                let start = point(
                    px(view.camera_x + origin.x + 20.),
                    px(view.camera_y + origin.y + 130.),
                );
                let down = MouseDownEvent {
                    position: start,
                    button: MouseButton::Left,
                    ..Default::default()
                };
                let up = MouseUpEvent {
                    position: start,
                    button: MouseButton::Left,
                    ..Default::default()
                };
                view.canvas_mouse_down(&down, window, cx);
                assert!(matches!(view.drag, Some(DragState::NodeClick { .. })));
                view.mouse_move(
                    &MouseMoveEvent {
                        position: start + point(px(30.), px(0.)),
                        pressed_button: Some(MouseButton::Left),
                        ..Default::default()
                    },
                    window,
                    cx,
                );
                view.mouse_up(&up, window, cx);
                assert!(!view.expanded_prompts.contains("node"));
                // A stationary click still opens the same disclosure.
                view.canvas_mouse_down(&down, window, cx);
                view.mouse_up(&up, window, cx);
                assert!(view.expanded_prompts.contains("node"));
            })
            .unwrap();
    }

    #[gpui::test]
    async fn attachment_checks_reserve_slots_and_reject_invalid_paths(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (directory, engine, receiver) = test_engine();
        let valid = directory.path().join("valid.png");
        std::fs::write(&valid, b"checked at import").unwrap();
        let folder = directory.path().join("folder.png");
        std::fs::create_dir(&folder).unwrap();
        let handle = cx.add_window(move |window, cx| AppView::new(engine, receiver, window, cx));
        handle
            .update(cx, |view, _, cx| {
                // Leave two slots, then submit overlapping batches before either
                // completion can update the composer.
                view.attachments = (0..crate::model::MAX_ATTACHMENTS - 2)
                    .map(|index| directory.path().join(format!("existing-{index}.png")))
                    .collect();
                view.queue_attachments(vec![folder, valid.clone(), valid.clone()], cx);
                view.queue_attachments(vec![valid.clone()], cx);
                assert_eq!(view.pending_attachment_writes, 2);
            })
            .unwrap();
        cx.condition(&handle.entity(cx).unwrap(), |view, _| {
            view.pending_attachment_writes == 0
        })
        .await;
        handle
            .update(cx, |view, _, _| {
                assert_eq!(view.attachments.len(), crate::model::MAX_ATTACHMENTS - 1);
                assert_eq!(
                    view.attachments
                        .iter()
                        .filter(|path| **path == valid)
                        .count(),
                    1
                );
            })
            .unwrap();
    }
}
