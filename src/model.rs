use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_ATTACHMENTS: usize = 8;
pub const MAX_ATTACHMENT_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_ATTACHMENT_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_ACTIVE_PER_BOARD: usize = 20;
pub const MAX_CHAT_MESSAGES: usize = 200;
/// Recent chat turns included in the next Codex request.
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

/// Transcript role, including failed turns preserved as `Error`.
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
    /// Additional parents whose images and prompt histories feed this node.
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
    /// Card messages, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chat: Vec<ChatMessage>,
    /// Inactive conversations, most recently used first. Only chat goes into the prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_chats: Vec<Vec<ChatMessage>>,
}

fn default_aspect() -> String {
    "auto".into()
}

impl BoardNode {
    pub fn switch_chat(&mut self, previous: Option<usize>) {
        let next = match previous {
            Some(index) if index < self.previous_chats.len() => self.previous_chats.remove(index),
            Some(_) => return,
            None => Vec::new(),
        };
        let old = std::mem::replace(&mut self.chat, next);
        if !old.is_empty() {
            self.previous_chats.insert(0, old);
        }
    }

    /// All stored images the node needs, including previous takes and shared inputs.
    pub fn image_urls(&self) -> impl Iterator<Item = &String> {
        self.images
            .iter()
            .chain(&self.attempts)
            .chain(&self.attachments)
            .chain(&self.source_images)
    }

    /// Extra text for stopped or failed runs, excluding duplicate error messages.
    pub fn attached_text(&self) -> Option<&str> {
        if self.text.is_empty()
            || !matches!(self.status, NodeStatus::Error | NodeStatus::Stopped)
            || self.error.as_deref() == Some(self.text.as_str())
        {
            return None;
        }
        Some(&self.text)
    }

    /// Whether the image is exclusively an attached reference.
    pub fn is_reference(&self, image: &str) -> bool {
        let matches = |url: &String| url == image;
        !self.images.iter().any(matches) && self.attachments.iter().any(matches)
    }

    /// Compare outputs with the edited image or first attachment.
    /// References have no comparison source.
    pub fn compare_source(&self, image: &str) -> Option<&str> {
        if self.is_reference(image) {
            return None;
        }
        self.source_images
            .first()
            .or_else(|| self.attachments.first())
            .map(String::as_str)
    }

    /// The gallery containing this image, either references or outputs.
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
    /// Cached `[width, height]` in pixels, keyed by image URL.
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

/// Keep these reference URLs in order, then import the new files.
#[derive(Clone, Debug, Default)]
pub struct AttachmentEdit {
    pub keep: Vec<String>,
    pub add: Vec<std::path::PathBuf>,
}

#[derive(Clone, Debug)]
pub struct NewNodesRequest {
    pub prompt: String,
    pub parent_id: Option<String>,
    /// Additional parents, ignored without a primary parent.
    pub merged_from: Vec<String>,
    /// The parent's image first, then one image per merged parent.
    pub source_images: Option<Vec<String>>,
    pub aspect: String,
    pub count: usize,
    pub attachment_paths: Vec<std::path::PathBuf>,
    pub attachment_urls: Vec<String>,
    /// Canvas position of the first new card. `None` uses automatic layout.
    pub position: Option<(f32, f32)>,
}
