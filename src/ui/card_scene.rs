//! World-space drawing primitives and hit areas for a card.

use super::card::{
    CanvasImageAsset, CanvasNode, MEDIA_GAP, MEDIA_INSET, MEDIA_RADIUS, MEDIA_WIDTH, OutputLayout,
    PROMPT_LINE_HEIGHT, SHOW_MORE_HEIGHT, TILE_GAP, wrap_prompt,
};
use super::card_layout::{ATTACHED_TEXT_HEIGHT, CardLayout, attached_text_height};
use super::format::{attached_text_excerpt, done_footer, format_date, status_message};
use super::theme;
use crate::layout::CARD_WIDTH;
use crate::model::NodeStatus;
use gpui::{SharedString, TextAlign};

/// Corner radius of the smaller tiles in grids and the filmstrip.
const TILE_RADIUS: f32 = 8.;
const PROMPT_TOP: f32 = 13.;

/// Minimum logical font size in pixels for direct and SVG text rendering.
pub const MIN_LEGIBLE_FONT_SIZE: f32 = 3.;

#[derive(Clone, Copy)]
pub struct CardRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl CardRect {
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn contains(self, x: f32, y: f32) -> bool {
        (self.x..=self.x + self.width).contains(&x) && (self.y..=self.y + self.height).contains(&y)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CardTarget {
    TogglePrompt,
    Attachment(usize),
    Output(usize),
    Retry,
    NodeText,
}

#[derive(Clone, Copy)]
pub enum CardColor {
    Transparent,
    Background82,
    Raised,
    Hover,
    Line,
    Ink,
    Dim,
    Faint,
    Accent,
    Accent45,
    Danger,
}

impl CardColor {
    /// Shared sRGB colour and opacity for both renderers.
    const fn parts(self) -> (u32, f32) {
        match self {
            Self::Transparent => (0x000000, 0.),
            Self::Background82 => (theme::BACKGROUND, 0.82),
            Self::Raised => (theme::RAISED, 1.),
            Self::Hover => (theme::HOVER, 1.),
            Self::Line => (theme::LINE, 1.),
            Self::Ink => (theme::INK, 1.),
            Self::Dim => (theme::DIM, 1.),
            Self::Faint => (theme::FAINT, 1.),
            Self::Accent => (theme::ACCENT, 1.),
            Self::Accent45 => (theme::ACCENT, 0.45),
            Self::Danger => (theme::DANGER, 1.),
        }
    }

    pub fn hsla(self) -> gpui::Hsla {
        let (color, opacity) = self.parts();
        gpui::Hsla::from(gpui::rgb(color)).opacity(opacity)
    }

    /// Separate fill and opacity values for SVG attributes.
    pub fn svg(self) -> (u32, f32) {
        self.parts()
    }
}

#[derive(Clone, Copy)]
pub enum CardImageFit {
    Contain,
    Cover,
}

pub enum CardPrimitive {
    Quad {
        bounds: CardRect,
        radius: f32,
        fill: CardColor,
        border: Option<(f32, CardColor)>,
    },
    Text {
        text: SharedString,
        bounds: CardRect,
        font_size: f32,
        line_height: f32,
        color: CardColor,
        align: TextAlign,
    },
    Image {
        asset: CanvasImageAsset,
        bounds: CardRect,
        fit: CardImageFit,
        radius: f32,
        /// Blur intermediate generation attempts.
        blurred: bool,
    },
}

#[derive(Default)]
pub struct CardScene {
    pub height: f32,
    pub primitives: Vec<CardPrimitive>,
    /// Card-local hit areas in click priority order. A button can overlap the footer.
    pub(super) targets: Vec<(CardRect, CardTarget)>,
    /// Precomputed to avoid scanning primitives on each frame.
    pub has_blurred_images: bool,
    pub max_high_resolution_dimension: f32,
}

impl CardScene {
    pub fn target_at(&self, x: f32, y: f32) -> Option<CardTarget> {
        self.targets
            .iter()
            .find_map(|(bounds, target)| bounds.contains(x, y).then_some(*target))
    }

    fn retry_button(&mut self, bounds: CardRect, target: CardRect) {
        self.quad(
            bounds,
            7.,
            CardColor::Transparent,
            Some((1., CardColor::Line)),
        );
        self.text(
            "Retry",
            bounds,
            10.5,
            bounds.height,
            CardColor::Dim,
            TextAlign::Center,
        );
        self.targets.push((target, CardTarget::Retry));
    }

    pub(super) fn quad(
        &mut self,
        bounds: CardRect,
        radius: f32,
        fill: CardColor,
        border: Option<(f32, CardColor)>,
    ) {
        self.primitives.push(CardPrimitive::Quad {
            bounds,
            radius,
            fill,
            border,
        });
    }

    pub(super) fn text(
        &mut self,
        text: impl Into<SharedString>,
        bounds: CardRect,
        font_size: f32,
        line_height: f32,
        color: CardColor,
        align: TextAlign,
    ) {
        self.primitives.push(CardPrimitive::Text {
            text: text.into(),
            bounds,
            font_size,
            line_height,
            color,
            align,
        });
    }

    pub(super) fn image(
        &mut self,
        asset: CanvasImageAsset,
        bounds: CardRect,
        fit: CardImageFit,
        radius: f32,
        blurred: bool,
    ) {
        self.has_blurred_images |= blurred;
        if !blurred && asset.original.as_ref() != asset.thumbnail.as_ref() {
            self.max_high_resolution_dimension = self
                .max_high_resolution_dimension
                .max(bounds.width.max(bounds.height));
        }
        self.primitives.push(CardPrimitive::Image {
            asset,
            bounds,
            fit,
            radius,
            blurred,
        });
    }
}

/// Wrap at grapheme boundaries and mark truncated text with an ellipsis.
fn clamp_lines(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    let mut lines = wrap_prompt(text, width);
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        if let Some(last) = lines.last_mut() {
            last.push('…');
        }
    }
    lines
}

pub fn build_card_scene(canvas_node: &CanvasNode) -> CardScene {
    let node = &canvas_node.node;
    let expanded = canvas_node.expanded;
    let layout = CardLayout::new(
        node,
        expanded,
        canvas_node.prompt_lines.len(),
        canvas_node.output_layout.height(),
    );
    let mut scene = CardScene {
        height: layout.height(),
        ..Default::default()
    };
    let running = node.status == NodeStatus::Running;
    let blur_outputs = running && node.images.is_empty();
    let border = if running {
        CardColor::Accent45
    } else {
        CardColor::Line
    };
    scene.quad(
        CardRect::new(0., 0., CARD_WIDTH, scene.height),
        20.,
        CardColor::Raised,
        Some((1., border)),
    );

    let visible_prompt_lines = &canvas_node.prompt_lines[..layout.visible_lines];
    // The first paragraph is the card title.
    let title_lines = visible_prompt_lines
        .iter()
        .position(|line| line.trim().is_empty())
        .unwrap_or(visible_prompt_lines.len());
    for (index, line) in visible_prompt_lines.iter().enumerate() {
        let color = if index < title_lines {
            CardColor::Ink
        } else {
            CardColor::Dim
        };
        let line = if !expanded && layout.can_expand && index + 1 == layout.visible_lines {
            SharedString::from(format!("{line}…"))
        } else {
            line.clone()
        };
        scene.text(
            line,
            CardRect::new(
                14.,
                PROMPT_TOP + index as f32 * PROMPT_LINE_HEIGHT,
                CARD_WIDTH - 28.,
                PROMPT_LINE_HEIGHT,
            ),
            12.5,
            PROMPT_LINE_HEIGHT,
            color,
            TextAlign::Left,
        );
    }
    if layout.can_expand {
        let y = PROMPT_TOP + layout.visible_lines as f32 * PROMPT_LINE_HEIGHT;
        scene.targets.push((
            CardRect::new(0., y, CARD_WIDTH, layout.prompt_height - y),
            CardTarget::TogglePrompt,
        ));
        scene.text(
            if expanded { "Show less" } else { "Show more" },
            CardRect::new(14., y, CARD_WIDTH - 28., SHOW_MORE_HEIGHT),
            10.5,
            SHOW_MORE_HEIGHT,
            CardColor::Accent,
            TextAlign::Left,
        );
    }

    // Reduce spacing to fit up to eight attachments.
    let attachment_step = ((CARD_WIDTH - 28. - 36.)
        / canvas_node.attachment_images.len().saturating_sub(1).max(1) as f32)
        .min(42.);
    for (index, asset) in canvas_node.attachment_images.iter().enumerate() {
        let bounds = CardRect::new(
            14. + index as f32 * attachment_step,
            layout.prompt_height + 8.,
            36.,
            36.,
        );
        scene.image(asset.clone(), bounds, CardImageFit::Cover, 6., false);
        scene.targets.push((bounds, CardTarget::Attachment(index)));
    }

    let metadata_top = layout.metadata_top;
    let image_count = node.images.len();
    let (dot, status) = match node.status {
        NodeStatus::Running => (CardColor::Accent, "Generating".to_owned()),
        NodeStatus::Done if image_count == 1 => (CardColor::Accent45, "1 image".to_owned()),
        NodeStatus::Done => (CardColor::Accent45, format!("{image_count} images")),
        NodeStatus::Error => (CardColor::Danger, "Failed".to_owned()),
        NodeStatus::Stopped => (CardColor::Faint, "Stopped".to_owned()),
    };
    scene.quad(CardRect::new(15., metadata_top + 6., 6., 6.), 3., dot, None);
    let status_width = status.chars().count() as f32 * 6. + 4.;
    scene.text(
        status,
        CardRect::new(27., metadata_top, status_width, 18.),
        10.5,
        18.,
        CardColor::Dim,
        TextAlign::Left,
    );
    if node.aspect != "auto" {
        let pill_width = (node.aspect.len() as f32 * 6.2 + 8.).max(28.);
        let pill = CardRect::new(27. + status_width + 6., metadata_top + 1., pill_width, 16.);
        scene.quad(
            pill,
            8.,
            CardColor::Transparent,
            Some((1., CardColor::Line)),
        );
        scene.text(
            node.aspect.clone(),
            pill,
            10.5,
            16.,
            CardColor::Faint,
            TextAlign::Center,
        );
    }
    scene.text(
        format_date(node.created_at),
        CardRect::new(140., metadata_top, CARD_WIDTH - 154., 18.),
        10.5,
        18.,
        CardColor::Faint,
        TextAlign::Right,
    );

    if matches!(canvas_node.output_layout, OutputLayout::None) {
        scene.quad(
            CardRect::new(0., layout.media_top - MEDIA_GAP, CARD_WIDTH, MEDIA_GAP),
            0.,
            CardColor::Line,
            None,
        );
    }
    let media_top = layout.media_top;

    match &canvas_node.output_layout {
        OutputLayout::None => {}
        OutputLayout::Tiles { height, cells } => {
            let media = CardRect::new(MEDIA_INSET, media_top, MEDIA_WIDTH, *height);
            if cells.is_empty() {
                scene.quad(media, MEDIA_RADIUS, CardColor::Hover, None);
                scene.text(
                    "Generating…",
                    media,
                    12.,
                    *height,
                    CardColor::Faint,
                    TextAlign::Center,
                );
            }
            for cell in cells {
                let Some(image) = canvas_node.displayed_images.get(cell.index) else {
                    continue;
                };
                let bounds = CardRect::new(cell.x, media_top + cell.y, cell.width, cell.height);
                let radius = if cells.len() == 1 {
                    MEDIA_RADIUS
                } else {
                    TILE_RADIUS
                };
                scene.targets.push((bounds, CardTarget::Output(cell.index)));
                scene.quad(bounds, radius, CardColor::Hover, None);
                scene.image(
                    image.asset.clone(),
                    bounds,
                    CardImageFit::Contain,
                    radius,
                    blur_outputs,
                );
            }
            if node.images.is_empty() && !canvas_node.displayed_images.is_empty() {
                let badge = CardRect::new(
                    MEDIA_INSET + MEDIA_WIDTH - 76.,
                    media_top + *height - 27.,
                    68.,
                    19.,
                );
                scene.quad(badge, 5., CardColor::Background82, None);
                scene.text(
                    "Unfinalized",
                    badge,
                    10.,
                    19.,
                    CardColor::Dim,
                    TextAlign::Center,
                );
            }
        }
        OutputLayout::Filmstrip {
            hero_height,
            compact_count,
            hidden_count,
            strip_cell_width,
            ..
        } => {
            if let Some(hero) = canvas_node.displayed_images.first() {
                let hero_bounds = CardRect::new(MEDIA_INSET, media_top, MEDIA_WIDTH, *hero_height);
                // The hero's click target includes both side margins.
                scene.targets.push((
                    CardRect {
                        x: 0.,
                        width: CARD_WIDTH,
                        ..hero_bounds
                    },
                    CardTarget::Output(0),
                ));
                scene.quad(hero_bounds, MEDIA_RADIUS, CardColor::Hover, None);
                scene.image(
                    hero.asset.clone(),
                    hero_bounds,
                    CardImageFit::Contain,
                    MEDIA_RADIUS,
                    blur_outputs,
                );
            }
            let badge = CardRect::new(
                MEDIA_INSET + MEDIA_WIDTH - 57.,
                media_top + *hero_height - 25.,
                49.,
                19.,
            );
            scene.quad(badge, 5., CardColor::Background82, None);
            scene.text(
                format!("1 / {}", canvas_node.displayed_images.len()),
                badge,
                10.,
                19.,
                CardColor::Ink,
                TextAlign::Center,
            );
            let strip_y = media_top + *hero_height + TILE_GAP;
            for compact_index in 0..*compact_count {
                let Some(image) = canvas_node.displayed_images.get(compact_index + 1) else {
                    continue;
                };
                let bounds = CardRect::new(
                    MEDIA_INSET + compact_index as f32 * (*strip_cell_width + TILE_GAP),
                    strip_y,
                    *strip_cell_width,
                    *strip_cell_width,
                );
                scene
                    .targets
                    .push((bounds, CardTarget::Output(compact_index + 1)));
                scene.quad(bounds, TILE_RADIUS, CardColor::Hover, None);
                scene.image(
                    image.asset.clone(),
                    bounds,
                    CardImageFit::Cover,
                    TILE_RADIUS,
                    blur_outputs,
                );
            }
            if *hidden_count > 0 {
                let hidden = CardRect::new(
                    MEDIA_INSET + MEDIA_WIDTH - *strip_cell_width,
                    strip_y,
                    *strip_cell_width,
                    *strip_cell_width,
                );
                scene.quad(hidden, TILE_RADIUS, CardColor::Hover, None);
                scene.text(
                    format!("+{hidden_count}"),
                    hidden,
                    12.,
                    *strip_cell_width,
                    CardColor::Dim,
                    TextAlign::Center,
                );
            }
        }
    }

    let status_top = layout.status_top;
    let status_height = layout.status_height;
    match node.status {
        NodeStatus::Running => {}
        NodeStatus::Done => scene.text(
            done_footer(node),
            CardRect::new(14., status_top, CARD_WIDTH - 28., status_height),
            10.5,
            status_height,
            CardColor::Dim,
            TextAlign::Left,
        ),
        NodeStatus::Error if canvas_node.displayed_images.is_empty() => {
            scene.text(
                "!",
                CardRect::new(0., status_top + 17., CARD_WIDTH, 24.),
                18.,
                24.,
                CardColor::Danger,
                TextAlign::Center,
            );
            // Centre one or two lines in the 32px message block.
            let lines = clamp_lines(&status_message(node), 50, 2);
            let first_y = status_top + 45. + (2 - lines.len().min(2)) as f32 * 8.;
            for (index, line) in lines.into_iter().enumerate() {
                scene.text(
                    line,
                    CardRect::new(18., first_y + index as f32 * 16., CARD_WIDTH - 36., 16.),
                    11.5,
                    16.,
                    CardColor::Danger,
                    TextAlign::Center,
                );
            }
            let text_offset = attached_text_height(node);
            if text_offset > 0. {
                scene.text(
                    attached_text_excerpt(node),
                    CardRect::new(18., status_top + 81., CARD_WIDTH - 36., 18.),
                    10.5,
                    16.,
                    CardColor::Dim,
                    TextAlign::Center,
                );
            }
            let retry = CardRect::new(
                CARD_WIDTH / 2. - 29.,
                status_top + 88. + text_offset,
                58.,
                26.,
            );
            scene.retry_button(retry, retry);
        }
        NodeStatus::Error | NodeStatus::Stopped => {
            let message_height = status_height - attached_text_height(node);
            scene.text(
                clamp_lines(&status_message(node), 44, 1)
                    .pop()
                    .unwrap_or_default(),
                CardRect::new(14., status_top, CARD_WIDTH - 90., message_height),
                10.8,
                message_height,
                if node.status == NodeStatus::Error {
                    CardColor::Danger
                } else {
                    CardColor::Faint
                },
                TextAlign::Left,
            );
            if message_height < status_height {
                scene.text(
                    attached_text_excerpt(node),
                    CardRect::new(
                        14.,
                        status_top + message_height - 8.,
                        CARD_WIDTH - 28.,
                        ATTACHED_TEXT_HEIGHT - 2.,
                    ),
                    10.5,
                    16.,
                    CardColor::Dim,
                    TextAlign::Left,
                );
            }
            let retry = CardRect::new(
                CARD_WIDTH - 68.,
                status_top + (message_height - 26.) * 0.5,
                54.,
                26.,
            );
            // The compact retry target spans the full footer height.
            let column = CardRect::new(retry.x, status_top, retry.width, status_height);
            scene.retry_button(retry, column);
        }
    }
    let has_message = !node.text.is_empty() || node.error.as_ref().is_some_and(|s| !s.is_empty());
    if node.status != NodeStatus::Running && has_message {
        scene.targets.push((
            CardRect::new(0., status_top, CARD_WIDTH, status_height),
            CardTarget::NodeText,
        ));
    }
    scene
}
