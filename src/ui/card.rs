//! World-space card data shared by direct painting and SVG sprites.

use crate::model::BoardNode;
use gpui::{Image, ImageFormat, SharedString};
use std::path::Path;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU8;

pub use super::card_layout::{
    OutputLayout, card_height, displayed_urls, output_layout, wrap_prompt,
};
pub use super::card_scene::{
    CardImageFit, CardPrimitive, CardRect, CardScene, CardTarget, build_card_scene,
};
pub use super::card_svg::card_scene_svg;

pub const PROMPT_LINE_HEIGHT: f32 = 18.;
pub const SHOW_MORE_HEIGHT: f32 = 18.;
pub const ATTACHMENT_ROW_HEIGHT: f32 = 44.;
pub const PROMPT_WRAP_COLUMNS: usize = 42;
pub const COLLAPSED_PROMPT_LINES: usize = 6;
pub const EXPANDED_PROMPT_LINES: usize = 18;
pub const MEDIA_GAP: f32 = 1.;
/// Outputs sit inset from the card edge on rounded tiles.
pub const MEDIA_INSET: f32 = 10.;
pub const MEDIA_WIDTH: f32 = crate::layout::CARD_WIDTH - 2. * MEDIA_INSET;
pub const MEDIA_RADIUS: f32 = 12.;
/// Space between tiles of a multi-image card.
pub const TILE_GAP: f32 = 4.;

/// GPUI rasterizes each SVG at 2×. Above the last tier, cards paint directly.
pub const CARD_SPRITE_WIDTHS: [f32; 3] = [42.5, 85., 170.];
pub const FINEST_SPRITE_TIER: usize = CARD_SPRITE_WIDTHS.len() - 1;
pub const NO_SPRITE_TIER: u8 = u8::MAX;

#[derive(Clone, PartialEq, Eq)]
pub struct CanvasImageAsset {
    pub original: Arc<Path>,
    pub thumbnail: Arc<Path>,
    /// The `s_` thumbnail used for sprites and small images.
    pub sprite: Arc<Path>,
}

pub struct CanvasImage {
    pub url: String,
    pub asset: CanvasImageAsset,
}

pub struct CanvasNode {
    pub node: BoardNode,
    pub expanded: bool,
    pub prompt_lines: Arc<[SharedString]>,
    pub output_layout: OutputLayout,
    pub displayed_images: Vec<CanvasImage>,
    pub attachment_images: Vec<CanvasImageAsset>,
    pub scene: CardScene,
    /// Encode only the tiers that become visible.
    sprite_images: [OnceLock<Arc<Image>>; CARD_SPRITE_WIDTHS.len()],
    pub last_ready_sprite_tier: AtomicU8,
}

impl CanvasNode {
    /// Builds a world-space scene. [`Self::sprite_image`] encodes each tier on demand.
    pub fn build(
        node: &BoardNode,
        prompt_lines: Arc<[SharedString]>,
        output_layout: OutputLayout,
        expanded: bool,
        mut asset_for: impl FnMut(&str) -> CanvasImageAsset,
    ) -> Self {
        let prompt_lines = if prompt_lines.is_empty() {
            Arc::from([SharedString::default()])
        } else {
            prompt_lines
        };
        let mut card = Self {
            displayed_images: displayed_urls(node)
                .iter()
                .map(|url| CanvasImage {
                    url: url.clone(),
                    asset: asset_for(url),
                })
                .collect(),
            attachment_images: node.attachments.iter().map(|url| asset_for(url)).collect(),
            prompt_lines,
            output_layout,
            expanded,
            node: node.clone(),
            scene: CardScene::default(),
            sprite_images: std::array::from_fn(|_| OnceLock::new()),
            last_ready_sprite_tier: AtomicU8::new(NO_SPRITE_TIER),
        };
        card.scene = build_card_scene(&card);
        card
    }

    pub fn sprite_image(&self, tier: usize) -> Option<Arc<Image>> {
        let width = *CARD_SPRITE_WIDTHS.get(tier)?;
        Some(
            self.sprite_images[tier]
                .get_or_init(|| {
                    Arc::new(Image::from_bytes(
                        ImageFormat::Svg,
                        card_scene_svg(&self.scene, width).into_bytes(),
                    ))
                })
                .clone(),
        )
    }

    pub fn ready_sprite_image(&self, tier: usize) -> Option<&Image> {
        self.sprite_images.get(tier)?.get().map(AsRef::as_ref)
    }

    pub fn sprite_image_is_initialized(&self, tier: usize) -> bool {
        self.sprite_images
            .get(tier)
            .is_some_and(|image| image.get().is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CARD_SPRITE_WIDTHS, CanvasImageAsset, CanvasNode, CardPrimitive, CardTarget, OutputLayout,
        PROMPT_WRAP_COLUMNS, output_layout, wrap_prompt,
    };
    use crate::layout::CARD_WIDTH;
    use crate::model::{BoardNode, NodeStatus};
    use gpui::SharedString;
    use std::path::Path;
    use std::sync::Arc;

    fn node() -> BoardNode {
        BoardNode {
            id: "node".into(),
            parent_id: None,
            merged_from: Vec::new(),
            prompt: "A quiet mountain lake".into(),
            aspect: "auto".into(),
            source_images: Vec::new(),
            attachments: Vec::new(),
            images: Vec::new(),
            image_labels: Vec::new(),
            attempts: Vec::new(),
            text: String::new(),
            status: NodeStatus::Done,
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
    fn sprite_sources_are_created_only_for_requested_tiers() {
        let card = CanvasNode::build(
            &node(),
            Arc::from([SharedString::from("A quiet mountain lake")]),
            OutputLayout::None,
            false,
            |_| unreachable!("test node has no image assets"),
        );

        assert!((0..CARD_SPRITE_WIDTHS.len()).all(|tier| !card.sprite_image_is_initialized(tier)));
        let image = card.sprite_image(2).expect("valid sprite tier");
        assert!(card.sprite_image_is_initialized(2));
        assert!(
            (0..CARD_SPRITE_WIDTHS.len())
                .filter(|&tier| tier != 2)
                .all(|tier| !card.sprite_image_is_initialized(tier))
        );
        assert!(Arc::ptr_eq(
            &image,
            &card.sprite_image(2).expect("cached sprite tier")
        ));
    }

    fn build(node: &BoardNode, expanded: bool) -> CanvasNode {
        let lines = wrap_prompt(&node.prompt, PROMPT_WRAP_COLUMNS)
            .into_iter()
            .map(SharedString::from)
            .collect();
        let layout = output_layout(node, &Default::default());
        CanvasNode::build(node, lines, layout, expanded, |url| {
            let path: Arc<Path> = Arc::from(Path::new(url));
            CanvasImageAsset {
                original: path.clone(),
                thumbnail: path.clone(),
                sprite: path,
            }
        })
    }

    #[test]
    fn prompt_and_images_are_clickable_where_they_are_drawn() {
        let mut node = node();
        node.prompt = "# Title\n\n".to_owned() + &"More details\n".repeat(20);
        node.attachments = vec!["a".into(), "b".into()];
        for count in [1, 2, 3, 4, 5, 6, 9] {
            node.images = (0..count).map(|i| format!("{i}.png")).collect();
            for expanded in [false, true] {
                let scene = build(&node, expanded).scene;
                let hits = scene
                    .primitives
                    .iter()
                    .filter_map(|primitive| {
                        let bounds = match primitive {
                            CardPrimitive::Image { bounds, .. } => bounds,
                            CardPrimitive::Text { text, bounds, .. }
                                if text.starts_with("Show ") =>
                            {
                                bounds
                            }
                            _ => return None,
                        };
                        scene.target_at(bounds.x + bounds.width / 2., bounds.y + bounds.height / 2.)
                    })
                    .collect::<Vec<_>>();
                let mut expected = vec![
                    CardTarget::TogglePrompt,
                    CardTarget::Attachment(0),
                    CardTarget::Attachment(1),
                ];
                let visible = if count > 6 { 5 } else { count };
                expected.extend((0..visible).map(CardTarget::Output));
                assert_eq!(hits, expected);
            }
        }
    }

    #[test]
    fn a_full_row_of_references_fits_inside_the_card() {
        let mut node = node();
        node.attachments = (0..crate::model::MAX_ATTACHMENTS)
            .map(|i| format!("{i}.png"))
            .collect();
        let scene = build(&node, false).scene;
        let mut right = 0.;
        let mut count = 0;
        for (bounds, target) in scene.targets {
            if let CardTarget::Attachment(_) = target {
                assert!(bounds.x >= right);
                right = bounds.x + bounds.width;
                count += 1;
            }
        }
        assert_eq!(count, crate::model::MAX_ATTACHMENTS);
        assert!(right <= CARD_WIDTH - 14.);
    }

    #[test]
    fn retry_takes_precedence_over_the_full_message() {
        let mut node = node();
        node.status = NodeStatus::Error;
        node.error = Some("Generation failed".into());
        node.text = "More details".into();
        let scene = build(&node, false).scene;
        assert_eq!(
            scene.target_at(CARD_WIDTH / 2., scene.height - 30.),
            Some(CardTarget::Retry)
        );
        assert_eq!(
            scene.target_at(20., scene.height - 30.),
            Some(CardTarget::NodeText)
        );

        node.images.push("previous.png".into());
        let scene = build(&node, false).scene;
        assert_eq!(
            scene.target_at(CARD_WIDTH - 20., scene.height - 2.),
            Some(CardTarget::Retry)
        );
        assert_eq!(
            scene.target_at(20., scene.height - 2.),
            Some(CardTarget::NodeText)
        );
    }
}
