//! Prompt wrapping, output layout, and card measurement.

use super::card::{
    ATTACHMENT_ROW_HEIGHT, COLLAPSED_PROMPT_LINES, EXPANDED_PROMPT_LINES, MEDIA_GAP, MEDIA_INSET,
    MEDIA_WIDTH, PROMPT_LINE_HEIGHT, PROMPT_WRAP_COLUMNS, SHOW_MORE_HEIGHT, TILE_GAP,
};
use crate::model::{BoardNode, NodeStatus};
use std::collections::HashMap;
use unicode_segmentation::UnicodeSegmentation;

const PROMPT_PADDING: f32 = 24.;
const METADATA_ROW_HEIGHT: f32 = 26.;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputCell {
    pub index: usize,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum OutputLayout {
    None,
    Tiles {
        height: f32,
        cells: Vec<OutputCell>,
    },
    Filmstrip {
        height: f32,
        hero_height: f32,
        compact_count: usize,
        hidden_count: usize,
        strip_cell_width: f32,
    },
}

impl OutputLayout {
    pub fn height(&self) -> f32 {
        match self {
            Self::None => 0.,
            Self::Tiles { height, .. } | Self::Filmstrip { height, .. } => *height,
        }
    }
}

pub fn card_height(node: &BoardNode, expanded: bool, ratios: &HashMap<String, f32>) -> f32 {
    CardLayout::new(
        node,
        expanded,
        wrap_prompt(&node.prompt, PROMPT_WRAP_COLUMNS).len(),
        output_layout(node, ratios).height(),
    )
    .height()
}

/// Vertical positions used both when measuring the board and drawing each card.
pub(super) struct CardLayout {
    pub visible_lines: usize,
    pub can_expand: bool,
    pub prompt_height: f32,
    pub metadata_top: f32,
    pub media_top: f32,
    pub status_top: f32,
    pub status_height: f32,
}

impl CardLayout {
    pub fn new(node: &BoardNode, expanded: bool, total_lines: usize, output_height: f32) -> Self {
        let line_limit = if expanded {
            EXPANDED_PROMPT_LINES
        } else {
            COLLAPSED_PROMPT_LINES
        };
        let visible_lines = total_lines.clamp(1, line_limit);
        let can_expand = total_lines > COLLAPSED_PROMPT_LINES;
        let prompt_height = PROMPT_PADDING
            + visible_lines as f32 * PROMPT_LINE_HEIGHT
            + if can_expand { SHOW_MORE_HEIGHT } else { 0. };
        let metadata_top = prompt_height
            + if node.attachments.is_empty() {
                0.
            } else {
                ATTACHMENT_ROW_HEIGHT
            };
        let media_top = metadata_top + METADATA_ROW_HEIGHT + MEDIA_GAP;
        Self {
            visible_lines,
            can_expand,
            prompt_height,
            metadata_top,
            media_top,
            status_top: media_top + output_height,
            status_height: status_area_height(node),
        }
    }

    pub fn height(&self) -> f32 {
        self.status_top + self.status_height
    }
}

/// Strip Markdown formatting and collapse consecutive blank lines for display.
fn display_prompt(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut previous_blank = true;
    for line in value.split('\n') {
        let trimmed = line.trim_start();
        let heading = trimmed.trim_start_matches('#');
        let line = if heading.len() < trimmed.len() && heading.starts_with(' ') {
            heading.trim_start()
        } else {
            line
        };
        let line = line.replace("**", "").replace("__", "").replace('`', "");
        let blank = line.trim().is_empty();
        if blank && previous_blank {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        if !blank {
            out.push_str(&line);
        }
        previous_blank = blank;
    }
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

pub fn wrap_prompt(value: &str, max_graphemes: usize) -> Vec<String> {
    assert!(max_graphemes > 0, "prompt wrap width must be non-zero");
    let mut lines = Vec::new();
    let value = display_prompt(value);

    for paragraph in value.split('\n') {
        if paragraph.is_empty() {
            lines.push(String::new());
            continue;
        }

        let mut current = String::new();
        let mut current_len = 0;
        for word in paragraph.split_whitespace() {
            let grapheme_count = word.graphemes(true).count();
            if grapheme_count <= max_graphemes {
                let separator_len = usize::from(!current.is_empty());
                if current_len + separator_len + grapheme_count <= max_graphemes {
                    if separator_len == 1 {
                        current.push(' ');
                    }
                    current.push_str(word);
                    current_len += separator_len + grapheme_count;
                } else {
                    lines.push(std::mem::take(&mut current));
                    current.push_str(word);
                    current_len = grapheme_count;
                }
                continue;
            }

            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                current_len = 0;
            }
            for grapheme in word.graphemes(true) {
                current.push_str(grapheme);
                current_len += 1;
                if current_len == max_graphemes {
                    lines.push(std::mem::take(&mut current));
                    current_len = 0;
                }
            }
        }

        if !current.is_empty() {
            lines.push(current);
        } else if paragraph.chars().all(char::is_whitespace) {
            lines.push(String::new());
        }
    }

    lines
}

pub fn displayed_urls(node: &BoardNode) -> &[String] {
    if node.images.is_empty() {
        node.attempts
            .last()
            .map(std::slice::from_ref)
            .unwrap_or_default()
    } else {
        &node.images
    }
}

pub fn output_layout(node: &BoardNode, ratios: &HashMap<String, f32>) -> OutputLayout {
    let urls = displayed_urls(node);
    match urls.len() {
        // Reserve the requested aspect ratio to avoid a layout jump on completion.
        0 if node.status == NodeStatus::Running => OutputLayout::Tiles {
            height: image_height(
                MEDIA_WIDTH,
                parse_aspect_ratio(&node.aspect)
                    .unwrap_or(1.)
                    .clamp(0.2, 5.),
            ),
            cells: Vec::new(),
        },
        0 => OutputLayout::None,
        1 => {
            let height = image_height(MEDIA_WIDTH, output_ratio(node, &urls[0], ratios));
            OutputLayout::Tiles {
                height,
                cells: vec![OutputCell {
                    index: 0,
                    x: MEDIA_INSET,
                    y: 0.,
                    width: MEDIA_WIDTH,
                    height,
                }],
            }
        }
        2..=4 => {
            let rows: &[usize] = match urls.len() {
                2 => &[2],
                3 => &[1, 2],
                _ => &[2, 2],
            };
            let mut cells = Vec::with_capacity(urls.len());
            let mut y = 0.;
            let mut index = 0;
            for &columns in rows {
                let cell_width = (MEDIA_WIDTH - TILE_GAP * (columns - 1) as f32) / columns as f32;
                let row_height = urls[index..index + columns]
                    .iter()
                    .map(|url| image_height(cell_width, output_ratio(node, url, ratios)))
                    .fold(0_f32, f32::max);
                for column in 0..columns {
                    cells.push(OutputCell {
                        index: index + column,
                        x: MEDIA_INSET + column as f32 * (cell_width + TILE_GAP),
                        y,
                        width: cell_width,
                        height: row_height,
                    });
                }
                index += columns;
                y += row_height;
                if index < urls.len() {
                    y += TILE_GAP;
                }
            }
            OutputLayout::Tiles { height: y, cells }
        }
        _ => {
            let hero_height = image_height(MEDIA_WIDTH, output_ratio(node, &urls[0], ratios));
            let compact_count = if urls.len() > 6 {
                4
            } else {
                (urls.len() - 1).min(5)
            };
            let hidden_count = urls.len() - compact_count - 1;
            let strip_cells = compact_count + usize::from(hidden_count > 0);
            let strip_cell_width = (MEDIA_WIDTH - TILE_GAP * strip_cells.saturating_sub(1) as f32)
                / strip_cells as f32;
            OutputLayout::Filmstrip {
                height: hero_height + TILE_GAP + strip_cell_width,
                hero_height,
                compact_count,
                hidden_count,
                strip_cell_width,
            }
        }
    }
}

pub const ATTACHED_TEXT_HEIGHT: f32 = 20.;

/// Extra space for attached text on failed or stopped cards.
pub fn attached_text_height(node: &BoardNode) -> f32 {
    if node.attached_text().is_some() {
        ATTACHED_TEXT_HEIGHT
    } else {
        0.
    }
}

pub fn status_area_height(node: &BoardNode) -> f32 {
    let has_images = !displayed_urls(node).is_empty();
    let base = match node.status {
        NodeStatus::Running | NodeStatus::Done => 42.,
        NodeStatus::Error if has_images => 64.,
        NodeStatus::Error => 132.,
        NodeStatus::Stopped => 52.,
    };
    base + attached_text_height(node)
}

fn output_ratio(node: &BoardNode, url: &str, ratios: &HashMap<String, f32>) -> f32 {
    ratios
        .get(url)
        .copied()
        .or_else(|| parse_aspect_ratio(&node.aspect))
        .unwrap_or(1.)
        .clamp(0.2, 5.)
}

fn parse_aspect_ratio(aspect: &str) -> Option<f32> {
    let (width, height) = aspect.split_once(':')?;
    let (Ok(width), Ok(height)) = (width.parse::<f32>(), height.parse::<f32>()) else {
        return None;
    };
    (width.is_finite() && height.is_finite() && width > 0. && height > 0.).then_some(width / height)
}

fn image_height(width: f32, ratio: f32) -> f32 {
    (width / ratio).clamp(width * 0.28, width * 2.)
}

#[cfg(test)]
mod tests {
    use super::{
        CardLayout, OutputLayout, PROMPT_WRAP_COLUMNS, card_height, output_layout,
        status_area_height, wrap_prompt,
    };
    use crate::layout::CARD_WIDTH;
    use crate::model::{BoardNode, NodeStatus};
    use std::collections::HashMap;
    use unicode_segmentation::UnicodeSegmentation;

    fn node(images: usize, status: NodeStatus) -> BoardNode {
        BoardNode {
            id: "node".into(),
            parent_id: None,
            merged_from: Vec::new(),
            prompt: "A concise prompt that should preserve its line shape while zooming".into(),
            aspect: "auto".into(),
            source_images: Vec::new(),
            attachments: Vec::new(),
            images: (0..images).map(|index| format!("/{index}.png")).collect(),
            image_labels: Vec::new(),
            attempts: Vec::new(),
            text: String::new(),
            status,
            error: None,
            stop_reason: None,
            x: None,
            y: None,
            created_at: 0,
            run_started_at: None,
            finished_at: None,
            usage: None,
            chat: Vec::new(),
            previous_chats: Vec::new(),
        }
    }

    #[test]
    fn four_outputs_form_two_non_overlapping_columns() {
        let node = node(4, NodeStatus::Done);
        let ratios = HashMap::from([
            ("/0.png".into(), 1.0),
            ("/1.png".into(), 0.5),
            ("/2.png".into(), 2.0),
            ("/3.png".into(), 1.0),
        ]);
        let OutputLayout::Tiles { height, cells } = output_layout(&node, &ratios) else {
            panic!("expected tiled layout")
        };
        assert_eq!(cells.len(), 4);
        assert_eq!(cells[0].x, super::MEDIA_INSET);
        assert!(cells[3].x + cells[3].width <= super::MEDIA_INSET + super::MEDIA_WIDTH + 0.01);
        assert!(cells[1].x > cells[0].x + cells[0].width);
        assert!(cells[2].y > cells[0].y);
        assert!(height >= cells[3].y + cells[3].height);
    }

    #[test]
    fn large_output_sets_use_a_bounded_hero_and_filmstrip() {
        let node = node(9, NodeStatus::Done);
        let OutputLayout::Filmstrip {
            hero_height,
            compact_count,
            hidden_count,
            strip_cell_width,
            ..
        } = output_layout(&node, &HashMap::new())
        else {
            panic!("expected filmstrip layout")
        };
        assert_eq!(compact_count, 4);
        assert_eq!(hidden_count, 4);
        assert!(hero_height <= CARD_WIDTH * 2.);
        assert!(strip_cell_width < CARD_WIDTH / 4.);
    }

    #[test]
    fn empty_error_state_reserves_more_space_than_a_done_footer() {
        let error = node(0, NodeStatus::Error);
        let done = node(0, NodeStatus::Done);
        assert!(
            card_height(&error, false, &HashMap::new())
                > card_height(&done, false, &HashMap::new())
        );
    }

    #[test]
    fn attached_text_grows_the_error_status_area() {
        let plain = node(0, NodeStatus::Error);
        let mut with_text = node(0, NodeStatus::Error);
        with_text.text = "The agent explained what went wrong".into();
        assert!(status_area_height(&with_text) > status_area_height(&plain));

        // A summary reused as the error message is already visible.
        with_text.error = Some(with_text.text.clone());
        assert_eq!(status_area_height(&with_text), status_area_height(&plain));
    }

    #[test]
    fn prompt_wrap_is_deterministic_and_grapheme_safe() {
        let prompt = "alpha beta supercalifragilistic 🌍🌎🌏🌐";
        let lines = wrap_prompt(prompt, 8);
        assert!(lines.iter().all(|line| line.graphemes(true).count() <= 8));
        let source = prompt
            .chars()
            .filter(|character| !character.is_whitespace());
        let wrapped = lines
            .iter()
            .flat_map(|line| line.chars())
            .filter(|character| !character.is_whitespace());
        assert_eq!(source.collect::<String>(), wrapped.collect::<String>());
    }

    #[test]
    fn prompt_wrap_hides_markdown_syntax() {
        assert_eq!(
            wrap_prompt("# Ela — Character\n\n\n## 1. Identity\nEla, **16–17**", 40),
            vec!["Ela — Character", "", "1. Identity", "Ela, 16–17"]
        );
        assert_eq!(
            wrap_prompt("#FFFFFF backdrop", 40),
            vec!["#FFFFFF backdrop"]
        );
    }

    #[test]
    fn prompt_wrap_preserves_explicit_blank_lines() {
        assert_eq!(
            wrap_prompt("one two\n\nthree", 6),
            vec!["one", "two", "", "three"]
        );
    }

    #[test]
    fn expanded_prompt_height_uses_the_same_world_space_lines() {
        let mut node = node(0, NodeStatus::Done);
        node.prompt = std::iter::repeat_n("stable", 80)
            .collect::<Vec<_>>()
            .join(" ");
        let total_lines = wrap_prompt(&node.prompt, PROMPT_WRAP_COLUMNS).len();
        let collapsed = CardLayout::new(&node, false, total_lines, 0.);
        let expanded = CardLayout::new(&node, true, total_lines, 0.);
        assert_eq!(collapsed.visible_lines, 6);
        assert!(expanded.visible_lines > collapsed.visible_lines);
        assert!(collapsed.can_expand && expanded.can_expand);
    }
}
