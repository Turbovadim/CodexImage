use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_ATTACHMENTS: usize = 8;
pub const MAX_ATTACHMENT_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_ATTACHMENT_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_ACTIVE_PER_BOARD: usize = 20;
pub const MAX_CHAT_MESSAGES: usize = 200;
/// Turns of a card's conversation replayed to Codex on the next chat turn.
pub const CHAT_CONTEXT_TURNS: usize = 16;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeStatus {
    Running,
    #[default]
    Done,
    Error,
    Stopped,
}

/// Who wrote one line of a card's conversation. `Error` carries a failed turn
/// so the transcript keeps showing why it stopped.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    User,
    Agent,
    Error,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub role: ChatRole,
    pub text: String,
    pub at: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StopReason {
    User,
    AppQuit,
    Deleted,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardNode {
    pub id: String,
    pub parent_id: Option<String>,
    /// Extra parents whose images are combined with the parent's. Their
    /// chains are described to Codex alongside the parent's.
    #[serde(default)]
    pub merged_from: Vec<String>,
    pub prompt: String,
    #[serde(default = "default_aspect")]
    pub aspect: String,
    #[serde(default)]
    pub source_images: Vec<String>,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub images: Vec<String>,
    #[serde(default)]
    pub image_labels: Vec<String>,
    #[serde(default)]
    pub attempts: Vec<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub status: NodeStatus,
    pub error: Option<String>,
    pub stop_reason: Option<StopReason>,
    pub x: Option<f32>,
    pub y: Option<f32>,
    pub created_at: i64,
    pub run_started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub usage: Option<BTreeMap<String, u64>>,
    /// The side conversation held about this card, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chat: Vec<ChatMessage>,
}

fn default_aspect() -> String {
    "auto".into()
}

impl BoardNode {
    /// All stored images the node needs, including previous takes and shared inputs.
    pub fn image_urls(&self) -> impl Iterator<Item = &String> {
        self.images
            .iter()
            .chain(&self.attempts)
            .chain(&self.attachments)
            .chain(&self.source_images)
    }

    /// Text the agent attached that the card does not already show elsewhere:
    /// the done footer covers `Done`, and the error line covers a summary that
    /// was reused as the error message.
    pub fn attached_text(&self) -> Option<&str> {
        if self.text.is_empty()
            || !matches!(self.status, NodeStatus::Error | NodeStatus::Stopped)
            || self.error.as_deref() == Some(self.text.as_str())
        {
            return None;
        }
        Some(&self.text)
    }

    /// Whether `image` is one of the attached references rather than an output.
    pub fn is_reference(&self, image: &str) -> bool {
        let matches = |url: &String| url == image;
        !self.images.iter().any(matches) && self.attachments.iter().any(matches)
    }

    /// What `image` was made from, for a before/after comparison: the image
    /// the card edited, else its first attached reference. A reference itself
    /// has none.
    pub fn compare_source(&self, image: &str) -> Option<&str> {
        if self.is_reference(image) {
            return None;
        }
        self.source_images
            .first()
            .or_else(|| self.attachments.first())
            .map(String::as_str)
    }

    /// The list `image` is browsed within: the attached references when it is
    /// one of them, otherwise the generated images.
    pub fn image_set(&self, image: &str) -> &[String] {
        if self.is_reference(image) {
            &self.attachments
        } else {
            &self.images
        }
    }

    pub fn token_count(&self) -> u64 {
        let Some(usage) = &self.usage else { return 0 };
        usage.get("input_tokens").copied().unwrap_or(0)
            + usage.get("output_tokens").copied().unwrap_or(0)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Board {
    pub id: String,
    pub title: String,
    pub created_at: i64,
    #[serde(default)]
    pub nodes: Vec<BoardNode>,
    /// Pixel size of each stored image by URL, recorded at import so opening
    /// a board never reads image headers to lay its cards out.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub image_sizes: BTreeMap<String, [u32; 2]>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BoardSummary {
    pub id: String,
    pub title: String,
    pub updated_at: i64,
    pub image_count: usize,
    pub last_image: Option<String>,
    pub total_tokens: u64,
}

/// Replaces a node's reference images: stored URLs to keep, in order, then
/// files to import.
#[derive(Clone, Debug, Default)]
pub struct AttachmentEdit {
    pub keep: Vec<String>,
    pub add: Vec<std::path::PathBuf>,
}

#[derive(Clone, Debug)]
pub struct NewNodesRequest {
    pub prompt: String,
    pub parent_id: Option<String>,
    /// Extra parents to combine with; ignored without a parent.
    pub merged_from: Vec<String>,
    /// The parent's image first, then one image per merged parent.
    pub source_images: Option<Vec<String>>,
    pub aspect: String,
    pub count: usize,
    pub attachment_paths: Vec<std::path::PathBuf>,
    pub attachment_urls: Vec<String>,
    /// Pins the new nodes in a row starting at this canvas position instead
    /// of letting the tree layout place them.
    pub position: Option<(f32, f32)>,
}
