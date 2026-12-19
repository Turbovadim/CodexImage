mod unused;
mod writer;

pub(crate) use unused::UnusedImages;

use crate::model::{
    AttachmentEdit, Board, BoardNode, BoardSummary, ChatMessage, ChatRole, MAX_ATTACHMENT_BYTES,
    MAX_ATTACHMENT_TOTAL_BYTES, MAX_ATTACHMENTS, MAX_CHAT_MESSAGES, NewNodesRequest, NodeStatus,
    StopReason,
};
use anyhow::{Context, Result, bail};
use chrono::Utc;
use parking_lot::RwLock;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

const TRASH_TTL: Duration = Duration::from_secs(5 * 60);
// Sized so a full-width card image at zoom 1 on a retina display (680 physical
// px) is served entirely by its thumbnail, and so the canvas decodes the file's
// own pixels with no resize. Full originals decode only past that zoom.
pub const THUMBNAIL_MAX_DIMENSION: u32 = 680;
// A second, tiny thumbnail (`s_`) embedded by the small card-sprite tiers and
// painted at far-out zoom, where the media area is at most ~320 physical px.
// Rasterizing hundreds of cards during a zoom-out then decodes ~40 KB files
// instead of the full-size thumbnails.
pub const SPRITE_THUMBNAIL_MAX_DIMENSION: u32 = 320;
const THUMBNAIL_SWEEP_VERSION: u8 = 2;

#[derive(Clone, Debug)]
pub enum RepositoryEvent {
    Changed,
    ImagesRewritten,
    Activity {
        node_id: String,
        text: String,
    },
    /// Saving the board list failed. Emitted by the background writer, which
    /// has no caller left to return an error to.
    PersistFailed(String),
    /// A generation or chat started or finished.
    WorkChanged,
}

#[derive(Clone)]
pub struct Repository {
    inner: Arc<RwLock<RepositoryState>>,
    paths: Arc<DataPaths>,
    events: async_channel::Sender<RepositoryEvent>,
    writer: Arc<writer::BoardWriter>,
    cleanup: Arc<writer::CleanupWorker>,
}

#[derive(Debug)]
struct RepositoryState {
    // Boards are copy-on-write so the background writer can snapshot a few
    // cheap handles and serialize without holding the repository lock. A
    // mutation only clones its board when a write of the previous revision is
    // still in flight.
    boards: Vec<Arc<Board>>,
    trash: HashMap<String, TrashEntry>,
}

#[derive(Debug)]
struct TrashEntry {
    board_id: String,
    nodes: Vec<BoardNode>,
    expires_at: Instant,
}

#[derive(Debug)]
pub struct DataPaths {
    pub root: PathBuf,
    pub boards_file: PathBuf,
    pub images: PathBuf,
    /// Per-image conditioning markers. Older versions also archived the raw
    /// generation here; the directory keeps its name so their markers stay
    /// valid.
    pub conditioning_markers: PathBuf,
    pub workspaces: PathBuf,
    pub logs: PathBuf,
    pub output_schema: PathBuf,
    pub generated_images: PathBuf,
}

impl DataPaths {
    fn discover() -> Result<Self> {
        let root = std::env::var_os("CODEXIMAGE_DATA")
            .map(PathBuf::from)
            .or_else(crate::platform::data_root)
            .context("could not determine the CodexImage data directory")?;
        let generated_images = std::env::var_os("CODEXIMAGE_GENERATED_IMAGES")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|home| home.join(".codex/generated_images")))
            .context("could not determine the Codex generated-images directory")?;
        Ok(Self::at(root, generated_images))
    }

    pub fn at(root: PathBuf, generated_images: PathBuf) -> Self {
        Self {
            boards_file: root.join("boards.json"),
            images: root.join("images"),
            conditioning_markers: root.join("generated-originals"),
            workspaces: root.join("workspaces"),
            logs: root.join("logs"),
            output_schema: root.join("output-manifest.schema.json"),
            root,
            generated_images,
        }
    }
}

impl Repository {
    pub fn open(events: async_channel::Sender<RepositoryEvent>) -> Result<Self> {
        Self::open_at(DataPaths::discover()?, events)
    }

    pub fn open_at(
        paths: DataPaths,
        events: async_channel::Sender<RepositoryEvent>,
    ) -> Result<Self> {
        for directory in [
            &paths.root,
            &paths.images,
            &paths.conditioning_markers,
            &paths.workspaces,
            &paths.logs,
        ] {
            fs::create_dir_all(directory)
                .with_context(|| format!("failed to create {}", directory.display()))?;
        }
        write_if_changed(
            &paths.output_schema,
            serde_json::to_vec_pretty(&crate::manifest::schema())?.as_slice(),
        )?;

        let mut boards = load_boards(&paths.boards_file)?;
        let mut changed = false;
        for board in &mut boards {
            // Sizes outlive the nodes that used them; drop the leftovers so
            // every save stops serializing them.
            let referenced: HashSet<&str> = board
                .nodes
                .iter()
                .flat_map(BoardNode::image_urls)
                .map(String::as_str)
                .collect();
            let sizes = board.image_sizes.len();
            board
                .image_sizes
                .retain(|url, _| referenced.contains(url.as_str()));
            changed |= board.image_sizes.len() != sizes;
            for node in &mut board.nodes {
                if node.attempts.is_empty() && !node.images.is_empty() {
                    node.attempts.clone_from(&node.images);
                    changed = true;
                }
                if node.image_labels.len() != node.images.len() {
                    node.image_labels = node
                        .images
                        .iter()
                        .enumerate()
                        .map(|(index, _)| format!("Output {}", index + 1))
                        .collect();
                    changed = true;
                }
                if node.status == NodeStatus::Running {
                    node.status = NodeStatus::Error;
                    node.error = Some(
                        "Generation was interrupted because CodexImage closed unexpectedly.".into(),
                    );
                    node.finished_at = Some(now_ms());
                    changed = true;
                }
            }
        }
        let paths = Arc::new(paths);
        // The startup migration runs before the app can observe anything, so
        // it writes inline; every later save goes through the writer thread.
        if changed {
            write_boards(&paths.boards_file, &boards)?;
        }
        let state = Arc::new(RwLock::new(RepositoryState {
            boards: boards.into_iter().map(Arc::new).collect(),
            trash: HashMap::new(),
        }));
        let writer = Arc::new(writer::BoardWriter::spawn(
            Arc::clone(&state),
            paths.boards_file.clone(),
            events.clone(),
        ));
        let cleanup = Arc::new(
            writer::CleanupWorker::spawn().context("failed to start storage cleanup worker")?,
        );
        Ok(Self {
            inner: state,
            paths,
            events,
            writer,
            cleanup,
        })
    }

    pub fn paths(&self) -> &DataPaths {
        &self.paths
    }

    pub fn board(&self, board_id: &str) -> Option<Board> {
        self.board_snapshot(board_id)
            .map(|board| board.as_ref().clone())
    }

    /// Cheap immutable board snapshot for background generation work.
    pub(crate) fn board_snapshot(&self, board_id: &str) -> Option<Arc<Board>> {
        self.inner
            .read()
            .boards
            .iter()
            .find(|board| board.id == board_id)
            .cloned()
    }

    pub fn node(&self, board_id: &str, node_id: &str) -> Option<BoardNode> {
        self.inner
            .read()
            .boards
            .iter()
            .find(|board| board.id == board_id)?
            .nodes
            .iter()
            .find(|node| node.id == node_id)
            .cloned()
    }

    pub fn summaries(&self) -> Vec<BoardSummary> {
        let mut summaries: Vec<_> = self
            .inner
            .read()
            .boards
            .iter()
            .map(|board| {
                let nodes = &board.nodes;
                BoardSummary {
                    id: board.id.clone(),
                    title: board.title.clone(),
                    updated_at: nodes
                        .iter()
                        .map(|node| node.created_at)
                        .max()
                        .unwrap_or(board.created_at),
                    image_count: nodes.iter().map(|node| node.images.len()).sum(),
                    last_image: nodes
                        .iter()
                        .rev()
                        .find_map(|node| node.images.last().cloned()),
                    total_tokens: nodes.iter().map(BoardNode::token_count).sum(),
                }
            })
            .collect();
        summaries.sort_by_key(|summary| std::cmp::Reverse(summary.updated_at));
        summaries
    }

    pub fn create_board(&self) -> Result<Board> {
        let board = Board {
            id: Uuid::new_v4().to_string(),
            title: "New board".into(),
            created_at: now_ms(),
            nodes: Vec::new(),
            image_sizes: BTreeMap::new(),
        };
        self.inner.write().boards.push(Arc::new(board.clone()));
        self.persist_and_notify();
        Ok(board)
    }

    pub fn rename_board(&self, board_id: &str, title: &str) -> Result<()> {
        let title = title.trim().chars().take(120).collect::<String>();
        if title.is_empty() {
            return Ok(());
        }
        let mut state = self.inner.write();
        board_mut(&mut state, board_id)?.title = title;
        drop(state);
        self.persist_and_notify();
        Ok(())
    }

    pub fn delete_board(&self, board_id: &str) -> Result<()> {
        let mut state = self.inner.write();
        let before = state.boards.len();
        state.boards.retain(|board| board.id != board_id);
        if state.boards.len() == before {
            bail!("Board not found");
        }
        state.trash.retain(|_, entry| entry.board_id != board_id);
        drop(state);
        self.persist_and_notify();
        let directories = [
            self.paths.images.join(board_id),
            self.paths.conditioning_markers.join(board_id),
            self.paths.workspaces.join(board_id),
        ];
        let log = self.paths.logs.join(format!("{board_id}.jsonl"));
        self.cleanup.request(directories, log);
        Ok(())
    }

    pub fn add_nodes(&self, board_id: &str, request: NewNodesRequest) -> Result<Vec<BoardNode>> {
        let prompt = request.prompt.trim().to_owned();
        if prompt.is_empty() {
            bail!("Empty prompt");
        }
        let count = request.count.clamp(1, 4);
        if request.attachment_paths.len() + request.attachment_urls.len() > MAX_ATTACHMENTS {
            bail!("Too many attachments (max {MAX_ATTACHMENTS})");
        }
        let (parent, merged_from) = {
            let state = self.inner.read();
            let board = state
                .boards
                .iter()
                .find(|board| board.id == board_id)
                .context("Board not found")?;
            let parent = request
                .parent_id
                .as_deref()
                .map(|parent_id| {
                    board
                        .nodes
                        .iter()
                        .find(|node| node.id == parent_id)
                        .cloned()
                        .context("Parent node not found")
                })
                .transpose()?;
            let mut merged_from = Vec::new();
            if let Some(parent) = &parent {
                merged_from = request.merged_from;
                merged_from
                    .retain(|id| *id != parent.id && board.nodes.iter().any(|node| node.id == *id));
                merged_from.dedup();
            }
            (parent, merged_from)
        };
        let source_images = match (&parent, request.source_images) {
            (Some(_), Some(images)) => images,
            (Some(parent), None) => parent.images.clone(),
            (None, _) => Vec::new(),
        }
        .into_iter()
        .filter(|url| self.image_path(board_id, url).is_some())
        .collect::<Vec<_>>();

        let mut attachments = self.import_attachments(board_id, &request.attachment_paths)?;
        attachments.extend(
            request
                .attachment_urls
                .into_iter()
                .filter(|url| self.image_path(board_id, url).is_some()),
        );

        let run_started_at = now_ms();
        let nodes: Vec<_> = (0..count)
            .map(|index| BoardNode {
                id: Uuid::new_v4().to_string(),
                parent_id: parent.as_ref().map(|parent| parent.id.clone()),
                merged_from: merged_from.clone(),
                prompt: prompt.clone(),
                aspect: if request.aspect.is_empty() {
                    "auto".into()
                } else {
                    request.aspect.clone()
                },
                source_images: source_images.clone(),
                attachments: attachments.clone(),
                images: Vec::new(),
                image_labels: Vec::new(),
                attempts: Vec::new(),
                text: String::new(),
                status: NodeStatus::Running,
                error: None,
                stop_reason: None,
                x: request
                    .position
                    .map(|(x, _)| x + crate::layout::COLUMN_STEP * index as f32),
                y: request.position.map(|(_, y)| y),
                created_at: run_started_at + index as i64,
                run_started_at: Some(run_started_at),
                finished_at: None,
                usage: None,
                chat: Vec::new(),
            })
            .collect();
        let mut state = self.inner.write();
        let board = board_mut(&mut state, board_id)?;
        if board.nodes.is_empty() {
            board.title = board_title_from_prompt(&prompt);
        }
        board.nodes.extend(nodes.clone());
        drop(state);
        self.persist_and_notify();
        Ok(nodes)
    }

    pub fn regenerate_node(
        &self,
        board_id: &str,
        node_id: &str,
        prompt: Option<String>,
        aspect: Option<String>,
        attachments: Option<AttachmentEdit>,
    ) -> Result<BoardNode> {
        // Storage cleanup checks references across cards before moving files.
        let attachments = attachments
            .map(|edit| {
                if edit.keep.len() + edit.add.len() > MAX_ATTACHMENTS {
                    bail!("Too many attachments (max {MAX_ATTACHMENTS})");
                }
                let imported = self.import_attachments(board_id, &edit.add)?;
                Ok((edit.keep, imported))
            })
            .transpose()?;
        self.mutate_node(board_id, node_id, |node| {
            if let Some((keep, imported)) = attachments {
                node.attachments.retain(|url| keep.contains(url));
                node.attachments.extend(imported);
            }
            if let Some(prompt) = prompt {
                let prompt = prompt.trim();
                if !prompt.is_empty() {
                    node.prompt = prompt.to_owned();
                }
            }
            if let Some(aspect) = aspect {
                node.aspect = aspect;
            }
            node.images.clear();
            node.image_labels.clear();
            node.attempts.clear();
            node.text.clear();
            node.status = NodeStatus::Running;
            node.error = None;
            node.stop_reason = None;
            node.run_started_at = Some(now_ms());
            node.finished_at = None;
            node.usage = None;
            node.clone()
        })
    }

    pub fn move_nodes(&self, board_id: &str, positions: &[(String, f32, f32)]) -> Result<()> {
        if positions
            .iter()
            .any(|(_, x, y)| !x.is_finite() || !y.is_finite())
        {
            bail!("invalid node position");
        }
        let mut state = self.inner.write();
        let board = board_mut(&mut state, board_id)?;
        let positions_by_id: HashMap<&str, (f32, f32)> = positions
            .iter()
            .map(|(id, x, y)| (id.as_str(), (*x, *y)))
            .collect();
        for node in &mut board.nodes {
            if let Some((x, y)) = positions_by_id.get(node.id.as_str()) {
                node.x = Some(*x);
                node.y = Some(*y);
            }
        }
        drop(state);
        self.persist_and_notify();
        Ok(())
    }

    /// Mutates a node without cloning it for a return value. Generation event
    /// handling uses this for frequent status, usage, and artifact updates.
    pub(crate) fn mutate_node<T>(
        &self,
        board_id: &str,
        node_id: &str,
        update: impl FnOnce(&mut BoardNode) -> T,
    ) -> Result<T> {
        let mut state = self.inner.write();
        let node = board_mut(&mut state, board_id)?
            .nodes
            .iter_mut()
            .find(|node| node.id == node_id)
            .context("Node not found")?;
        let result = update(node);
        drop(state);
        self.persist_and_notify();
        Ok(result)
    }

    pub fn delete_subtree(&self, board_id: &str, node_id: &str) -> Result<(Vec<String>, String)> {
        let mut state = self.inner.write();
        purge_expired_trash(&mut state);
        let board = board_mut(&mut state, board_id)?;
        if !board.nodes.iter().any(|node| node.id == node_id) {
            bail!("Node not found");
        }
        let mut children_by_parent: HashMap<&str, Vec<&str>> = HashMap::new();
        for node in &board.nodes {
            if let Some(parent_id) = node.parent_id.as_deref() {
                children_by_parent
                    .entry(parent_id)
                    .or_default()
                    .push(&node.id);
            }
        }
        let mut ids = HashSet::new();
        let mut pending = vec![node_id];
        while let Some(id) = pending.pop() {
            if !ids.insert(id.to_owned()) {
                continue;
            }
            if let Some(children) = children_by_parent.get(id) {
                pending.extend(children.iter().copied());
            }
        }
        drop(children_by_parent);
        let mut deleted = Vec::new();
        board.nodes.retain(|node| {
            if ids.contains(&node.id) {
                deleted.push(node.clone());
                false
            } else {
                true
            }
        });
        let deleted_ids = deleted.iter().map(|node| node.id.clone()).collect();
        let undo_id = Uuid::new_v4().to_string();
        state.trash.insert(
            undo_id.clone(),
            TrashEntry {
                board_id: board_id.to_owned(),
                nodes: deleted,
                expires_at: Instant::now() + TRASH_TTL,
            },
        );
        drop(state);
        self.persist_and_notify();
        Ok((deleted_ids, undo_id))
    }

    pub fn undo_delete(&self, board_id: &str, undo_id: &str) -> Result<Vec<String>> {
        let mut state = self.inner.write();
        purge_expired_trash(&mut state);
        let entry = state.trash.remove(undo_id).context("Nothing to undo")?;
        if entry.board_id != board_id {
            bail!("Nothing to undo");
        }
        let board = board_mut(&mut state, board_id)?;
        let existing: HashSet<_> = board.nodes.iter().map(|node| node.id.as_str()).collect();
        let restored: Vec<_> = entry
            .nodes
            .into_iter()
            .filter(|node| !existing.contains(node.id.as_str()))
            .collect();
        drop(existing);
        let ids = restored.iter().map(|node| node.id.clone()).collect();
        board.nodes.extend(restored);
        drop(state);
        self.persist_and_notify();
        Ok(ids)
    }

    pub fn mark_stopped(&self, board_id: &str, node_id: &str, reason: StopReason) -> Result<()> {
        self.mutate_node(board_id, node_id, |node| {
            if node.status == NodeStatus::Running {
                node.status = NodeStatus::Stopped;
                node.stop_reason = Some(reason);
                node.finished_at = Some(now_ms());
            }
        })
    }

    /// Appends one line to a card's side conversation, keeping the stored
    /// transcript bounded; the prompt only ever carries its tail.
    pub fn append_chat(
        &self,
        board_id: &str,
        node_id: &str,
        role: ChatRole,
        text: String,
    ) -> Result<()> {
        self.mutate_node(board_id, node_id, |node| {
            node.chat.push(ChatMessage {
                role,
                text,
                at: now_ms(),
            });
            let excess = node.chat.len().saturating_sub(MAX_CHAT_MESSAGES);
            node.chat.drain(..excess);
        })
    }

    pub fn image_path(&self, board_id: &str, url: &str) -> Option<PathBuf> {
        let name = url
            .strip_prefix("/images/")?
            .strip_prefix(board_id)?
            .strip_prefix('/')?;
        if Path::new(name).components().count() != 1 {
            return None;
        }
        Some(self.paths.images.join(board_id).join(name))
    }

    pub fn thumbnail_path(&self, board_id: &str, url: &str) -> Option<PathBuf> {
        let path = self.image_path(board_id, url)?;
        thumbnail_path_for(&path)
    }

    pub fn sprite_thumbnail_path(&self, board_id: &str, url: &str) -> Option<PathBuf> {
        let path = self.image_path(board_id, url)?;
        sprite_thumbnail_path_for(&path)
    }

    /// Conditions generated images saved by older app versions in place. A
    /// per-image marker makes the sweep a one-time cost.
    pub fn condition_existing_generated_images(&self) {
        if !crate::generation::conditioner::enabled() {
            return;
        }
        let candidates = {
            let state = self.inner.read();
            let mut seen = HashSet::new();
            let mut candidates = Vec::new();
            for board in &state.boards {
                for url in board.nodes.iter().flat_map(|node| &node.attempts) {
                    if seen.insert((board.id.as_str(), url.as_str())) {
                        candidates.push((board.id.clone(), url.clone()));
                    }
                }
            }
            candidates
        };

        let mut rewritten = false;
        for (board_id, url) in candidates {
            rewritten |= self
                .condition_existing_generated_image(&board_id, &url)
                .unwrap_or(false);
        }
        if rewritten {
            let _ = self.events.try_send(RepositoryEvent::ImagesRewritten);
        }
    }

    fn condition_existing_generated_image(&self, board_id: &str, url: &str) -> Result<bool> {
        let source = self
            .image_path(board_id, url)
            .filter(|path| path.is_file())
            .context("stored generated image was missing")?;
        let marker = self.conditioning_marker_path(board_id, &source)?;
        if marker.exists() {
            return Ok(false);
        }

        let temporary = source.with_file_name(format!(
            ".conditioned-{}-{}",
            Uuid::new_v4(),
            source.file_name().unwrap_or_default().to_string_lossy()
        ));
        let result = (|| -> Result<bool> {
            let applied =
                crate::generation::conditioner::condition_generated_image(&source, &temporary)?;
            if applied {
                crate::platform::replace_file(&temporary, &source)?;
                remove_thumbnails(&source);
                create_thumbnail(&source)?;
            }
            write_marker(&marker, b"conditioned-v1\n")?;
            Ok(applied)
        })();
        let _ = fs::remove_file(&temporary);
        result.with_context(|| format!("failed to condition {}", source.display()))
    }

    /// Re-creates the thumbnails of every image a board still shows when they
    /// are not what `create_thumbnail` writes today: smaller or larger than
    /// the current sizes, or 16-bit. Then announces a change so open views
    /// pick the new files up. A one-time sweep after upgrades that change the
    /// thumbnail format; run it on a background thread, it decodes every
    /// affected original.
    pub fn refresh_stale_thumbnails(&self) {
        // Imports always create both current thumbnail sizes. This versioned
        // marker turns the upgrade scan into the one-time pass its contract
        // promises, while a dimension or algorithm change gets a new marker.
        let marker = self.paths.images.join(format!(
            ".thumbnail-sweep-v{THUMBNAIL_SWEEP_VERSION}-{THUMBNAIL_MAX_DIMENSION}-{SPRITE_THUMBNAIL_MAX_DIMENSION}"
        ));
        if marker.is_file() {
            return;
        }
        // Images no node refers to are never displayed, and a long-lived
        // board directory holds far more of those than live ones.
        let referenced: HashSet<PathBuf> = {
            let state = self.inner.read();
            state
                .boards
                .iter()
                .flat_map(|board| {
                    board
                        .nodes
                        .iter()
                        .flat_map(BoardNode::image_urls)
                        .filter_map(|url| self.image_path(&board.id, url))
                })
                .collect()
        };
        let mut regenerated = false;
        let mut complete = true;
        for path in referenced {
            if !path.is_file() {
                continue;
            }
            let (Some(thumbnail), Some(sprite)) =
                (thumbnail_path_for(&path), sprite_thumbnail_path_for(&path))
            else {
                continue;
            };
            let Ok((width, height)) = image::image_dimensions(&path) else {
                complete = false;
                continue;
            };
            // A missing or unreadable thumbnail beside a readable original
            // counts as stale and is rebuilt.
            let current = |candidate: &Path, target: u32| {
                thumbnail_header(candidate).is_some_and(|(long_edge, eight_bit)| {
                    eight_bit && long_edge <= target && long_edge >= width.max(height).min(target)
                })
            };
            let rebuilt = if !current(&thumbnail, THUMBNAIL_MAX_DIMENSION) {
                create_thumbnail(&path).map(drop)
            } else if !current(&sprite, SPRITE_THUMBNAIL_MAX_DIMENSION) {
                create_sprite_thumbnail(&path)
            } else {
                continue;
            };
            match rebuilt {
                Ok(()) => regenerated = true,
                Err(_) => complete = false,
            }
        }
        if complete {
            let _ = write_marker(&marker, b"complete\n");
        }
        if regenerated {
            // Thumbnail paths held by the view must be resolved again after a
            // sweep replaces files in place.
            let _ = self.events.try_send(RepositoryEvent::ImagesRewritten);
        }
    }

    pub fn emit_activity(&self, node_id: impl Into<String>, text: impl Into<String>) {
        let _ = self.events.try_send(RepositoryEvent::Activity {
            node_id: node_id.into(),
            text: text.into(),
        });
    }

    pub fn emit_work_changed(&self) {
        let _ = self.events.try_send(RepositoryEvent::WorkChanged);
    }

    fn import_attachments(&self, board_id: &str, paths: &[PathBuf]) -> Result<Vec<String>> {
        let mut total = 0_u64;
        let mut prepared = Vec::new();
        for path in paths {
            let metadata = fs::metadata(path)
                .with_context(|| format!("could not read attachment {}", path.display()))?;
            if !metadata.is_file() {
                bail!("{} is not a file", path.display());
            }
            if metadata.len() > MAX_ATTACHMENT_BYTES {
                bail!(
                    "Attachment exceeds {} MB",
                    MAX_ATTACHMENT_BYTES / 1024 / 1024
                );
            }
            total += metadata.len();
            if total > MAX_ATTACHMENT_TOTAL_BYTES {
                bail!(
                    "Attachments exceed {} MB total",
                    MAX_ATTACHMENT_TOTAL_BYTES / 1024 / 1024
                );
            }
            image::ImageFormat::from_path(path)
                .with_context(|| format!("{} is not a supported image", path.display()))?;
            prepared.push(path);
        }
        let mut imported = Vec::new();
        let mut created = Vec::new();
        for source in prepared {
            match self.copy_into_board(board_id, source) {
                Ok((destination, url)) => {
                    created.push(destination);
                    imported.push(url);
                }
                Err(error) => {
                    for path in created {
                        remove_image_and_thumbnail(&path);
                    }
                    return Err(error);
                }
            }
        }
        Ok(imported)
    }

    pub fn import_generated(&self, board_id: &str, source: &Path) -> Result<String> {
        let metadata = fs::metadata(source)
            .with_context(|| format!("generated image no longer exists: {}", source.display()))?;
        if !metadata.is_file() || metadata.len() == 0 {
            bail!("generated image was empty");
        }
        let directory = self.paths.images.join(board_id);
        fs::create_dir_all(&directory)?;
        let name = fresh_image_name(source);
        let destination = directory.join(&name);
        let marker = self.conditioning_marker_path(board_id, &destination)?;
        let result = (|| -> Result<String> {
            // Only the conditioned image is stored; Codex keeps the raw file
            // in its own generated-images directory.
            let applied =
                crate::generation::conditioner::condition_generated_image(source, &destination)?;
            if !applied {
                fs::copy(source, &destination)?;
            }
            let size = create_thumbnail(&destination)?;
            if crate::generation::conditioner::enabled() {
                write_marker(&marker, b"conditioned-v1\n")?;
            }
            let url = format!("/images/{board_id}/{name}");
            self.record_image_sizes(board_id, [(url.clone(), size)]);
            Ok(url)
        })();
        if result.is_err() {
            remove_image_and_thumbnail(&destination);
            let _ = fs::remove_file(&marker);
        }
        result
    }

    fn conditioning_marker_path(&self, board_id: &str, stored_image: &Path) -> Result<PathBuf> {
        let name = stored_image.file_name().context("image had no file name")?;
        Ok(self
            .paths
            .conditioning_markers
            .join(board_id)
            .join(format!("{}.conditioned-v1", name.to_string_lossy())))
    }

    /// Copies `source` into the board's image directory under a fresh name and
    /// builds its thumbnail, returning the stored path and its `/images/…` URL.
    fn copy_into_board(&self, board_id: &str, source: &Path) -> Result<(PathBuf, String)> {
        let directory = self.paths.images.join(board_id);
        fs::create_dir_all(&directory)?;
        let name = fresh_image_name(source);
        let destination = directory.join(&name);
        fs::copy(source, &destination)?;
        let size = match create_thumbnail(&destination) {
            Ok(size) => size,
            Err(error) => {
                remove_image_and_thumbnail(&destination);
                return Err(error);
            }
        };
        let url = format!("/images/{board_id}/{name}");
        self.record_image_sizes(board_id, [(url.clone(), size)]);
        Ok((destination, url))
    }

    /// Remembers image pixel sizes so later opens skip the header reads. Saved
    /// without an event: nothing a view draws changes, it just loads faster.
    pub fn record_image_sizes(
        &self,
        board_id: &str,
        sizes: impl IntoIterator<Item = (String, [u32; 2])>,
    ) {
        let mut state = self.inner.write();
        let Ok(board) = board_mut(&mut state, board_id) else {
            return;
        };
        board.image_sizes.extend(sizes);
        drop(state);
        self.writer.request();
    }

    /// Queues the mutated state for saving and tells open views to re-read it.
    /// Saving is deliberately not awaited: it happens on the writer thread so
    /// no caller — least of all the render thread — blocks on `fsync`.
    fn persist_and_notify(&self) {
        self.writer.request();
        let _ = self.events.try_send(RepositoryEvent::Changed);
    }

    /// Blocks until every mutation so far is on disk. Call before quitting.
    pub fn flush(&self) {
        self.writer.flush();
    }
}

fn write_boards(path: &Path, boards: &[Board]) -> Result<()> {
    atomic_write(path, &serde_json::to_vec_pretty(boards)?)
}

fn load_boards(path: &Path) -> Result<Vec<Board>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let bytes = fs::read(path)?;
    match serde_json::from_slice::<Vec<Board>>(&bytes) {
        Ok(mut boards) => {
            // Older versions titled boards with the raw first 60 characters of
            // the prompt, markdown and line breaks included.
            for board in &mut boards {
                if looks_like_raw_prompt(&board.title) {
                    board.title = board_title_from_prompt(&board.title);
                }
            }
            Ok(boards)
        }
        Err(error) => {
            let backup = path.with_extension(format!("json.corrupt-{}", now_ms()));
            fs::copy(path, &backup).with_context(|| {
                format!(
                    "boards were corrupt and could not be backed up to {}",
                    backup.display()
                )
            })?;
            Err(error).context(format!(
                "boards.json is unreadable; the original was preserved at {}",
                backup.display()
            ))
        }
    }
}

const BOARD_TITLE_MAX_CHARS: usize = 48;

/// Names a board after its first prompt: the first meaningful line with
/// markdown syntax removed, shortened at a word boundary.
pub(crate) fn board_title_from_prompt(prompt: &str) -> String {
    let line = prompt
        .lines()
        .map(strip_markdown_line)
        .find(|line| line.chars().any(char::is_alphanumeric))
        .unwrap_or_default();
    let mut title = line.as_str();
    // "Ela — Character Prompt" reads better as "Ela — Character".
    for suffix in [" prompt", " Prompt", " PROMPT"] {
        if let Some(stripped) = title.strip_suffix(suffix)
            && stripped.chars().any(char::is_alphanumeric)
        {
            title = stripped.trim_end_matches([' ', '-', '—', '–', ':']);
        }
    }
    let title = shorten_at_word(title, BOARD_TITLE_MAX_CHARS);
    if title.is_empty() {
        "New board".into()
    } else {
        title
    }
}

fn looks_like_raw_prompt(title: &str) -> bool {
    title.contains('\n') || title.trim_start().starts_with('#') || title.contains("**")
}

fn strip_markdown_line(line: &str) -> String {
    let mut rest = line.trim();
    loop {
        let before = rest;
        rest = rest.trim_start_matches(['#', '>', ' ', '\t']);
        for marker in ["- ", "* ", "+ ", "• "] {
            rest = rest.strip_prefix(marker).unwrap_or(rest);
        }
        // Ordered list markers such as "1." or "2)".
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        if digits > 0 && rest[digits..].starts_with(['.', ')']) {
            rest = &rest[digits + 1..];
        }
        if rest == before {
            break;
        }
    }
    let cleaned: String = rest
        .chars()
        .filter(|c| !matches!(c, '*' | '_' | '`'))
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn shorten_at_word(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max_chars).collect();
    let cut = match cut.rfind(' ') {
        Some(space) if space > max_chars / 2 => &cut[..space],
        _ => cut.as_str(),
    };
    format!(
        "{}…",
        cut.trim_end_matches([' ', ',', '-', '—', '–', ':', ';'])
    )
}

fn board_mut<'a>(state: &'a mut RepositoryState, board_id: &str) -> Result<&'a mut Board> {
    let board = state
        .boards
        .iter_mut()
        .find(|board| board.id == board_id)
        .context("Board not found")?;
    Ok(Arc::make_mut(board))
}

fn purge_expired_trash(state: &mut RepositoryState) {
    let now = Instant::now();
    state.trash.retain(|_, entry| entry.expires_at > now);
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("file has no parent directory")?;
    fs::create_dir_all(parent)?;
    let temporary = path.with_extension(format!("tmp-{}", Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        crate::platform::replace_file(&temporary, path)?;
        crate::platform::sync_directory(parent)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.with_context(|| format!("failed to save {}", path.display()))
}

/// Writes a marker whose loss only repeats cheap work, so it skips the two
/// device flushes `atomic_write` pays.
fn write_marker(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<()> {
    if fs::read(path).is_ok_and(|current| current == bytes) {
        return Ok(());
    }
    atomic_write(path, bytes)
}

/// Builds both display thumbnails beside `source`: `t_` at
/// `THUMBNAIL_MAX_DIMENSION` and `s_` at `SPRITE_THUMBNAIL_MAX_DIMENSION`.
/// Returns the source's pixel size, which the full decode here makes free to
/// report.
pub fn create_thumbnail(source: &Path) -> Result<[u32; 2]> {
    let image = decode(source)?;
    let size = [image.width(), image.height()];
    // `thumbnail` scales up as readily as down; a small source keeps its size.
    let long_edge = size[0].max(size[1]);
    let thumbnail_edge = THUMBNAIL_MAX_DIMENSION.min(long_edge);
    let sprite_edge = SPRITE_THUMBNAIL_MAX_DIMENSION.min(long_edge);
    let thumbnail = image.thumbnail(thumbnail_edge, thumbnail_edge);
    let sprite = thumbnail.thumbnail(sprite_edge, sprite_edge);
    save_thumbnail(thumbnail, source, thumbnail_path_for(source))?;
    save_thumbnail(sprite, source, sprite_thumbnail_path_for(source))?;
    Ok(size)
}

/// Builds only the `s_` sprite thumbnail, downscaling the existing `t_` file
/// so a sweep never has to decode the full original twice.
fn create_sprite_thumbnail(source: &Path) -> Result<()> {
    let thumbnail = thumbnail_path_for(source).context("image had no file name")?;
    let sprite = decode(&thumbnail)?.thumbnail(
        SPRITE_THUMBNAIL_MAX_DIMENSION,
        SPRITE_THUMBNAIL_MAX_DIMENSION,
    );
    save_thumbnail(sprite, source, sprite_thumbnail_path_for(source))
}

/// A stored thumbnail's long edge and whether its channels are 8-bit, read
/// from the header alone.
fn thumbnail_header(path: &Path) -> Option<(u32, bool)> {
    use image::{ColorType, ImageDecoder};
    let decoder = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let (width, height) = decoder.dimensions();
    let eight_bit = matches!(
        decoder.color_type(),
        ColorType::L8 | ColorType::La8 | ColorType::Rgb8 | ColorType::Rgba8
    );
    Some((width.max(height), eight_bit))
}

fn decode(path: &Path) -> Result<image::DynamicImage> {
    image::ImageReader::open(path)?
        .with_guessed_format()?
        .decode()
        .with_context(|| format!("failed to decode {}", path.display()))
}

/// Saves a thumbnail as 8-bit and seeds the decoded cache with its pixels.
/// Conditioned originals are 16-bit, which would double a thumbnail's bytes
/// and decode time for no visible gain. Seeding the cache here makes the
/// first canvas paint of a fresh generation a sidecar hit instead of a decode.
fn save_thumbnail(
    image: image::DynamicImage,
    source: &Path,
    destination: Option<PathBuf>,
) -> Result<()> {
    use image::DynamicImage;

    let destination = destination.context("image had no file name")?;
    let image = match image {
        DynamicImage::ImageRgb8(_) | DynamicImage::ImageRgba8(_) => image,
        deep if deep.color().has_alpha() => DynamicImage::ImageRgba8(deep.into_rgba8()),
        deep => DynamicImage::ImageRgb8(deep.into_rgb8()),
    };
    let result = if is_svg_embeddable_raster(source) {
        image.save(&destination)
    } else {
        image.save_with_format(&destination, image::ImageFormat::Png)
    };
    result.with_context(|| format!("failed to create thumbnail {}", destination.display()))?;
    crate::disk_cache::store_rgba(
        &destination,
        Some(THUMBNAIL_MAX_DIMENSION),
        image.into_rgba8(),
    );
    Ok(())
}

fn remove_image_and_thumbnail(source: &Path) {
    let _ = fs::remove_file(source);
    remove_thumbnails(source);
}

fn remove_thumbnails(source: &Path) {
    if let Some(name) = source.file_name() {
        for prefix in ["t_", "s_"] {
            let name = name.to_string_lossy();
            let _ = fs::remove_file(source.with_file_name(format!("{prefix}{name}")));
            let _ = fs::remove_file(source.with_file_name(format!("{prefix}{name}.png")));
        }
    }
}

fn fresh_image_name(source: &Path) -> String {
    format!(
        "{}-{}-{}",
        now_ms(),
        &Uuid::new_v4().to_string()[..8],
        sanitize_filename(&source.file_name().unwrap_or_default().to_string_lossy())
    )
}

pub fn thumbnail_path_for(source: &Path) -> Option<PathBuf> {
    prefixed_thumbnail_path(source, "t_")
}

pub fn sprite_thumbnail_path_for(source: &Path) -> Option<PathBuf> {
    prefixed_thumbnail_path(source, "s_")
}

fn prefixed_thumbnail_path(source: &Path, prefix: &str) -> Option<PathBuf> {
    let name = source.file_name()?.to_string_lossy();
    let suffix = if is_svg_embeddable_raster(source) {
        String::new()
    } else {
        ".png".to_owned()
    };
    Some(source.with_file_name(format!("{prefix}{name}{suffix}")))
}

fn is_svg_embeddable_raster(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "gif" | "jpeg" | "jpg" | "png" | "webp"
            )
        })
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "image.png".into()
    } else {
        cleaned
    }
}

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::{
        DataPaths, Repository, RepositoryEvent, atomic_write, board_mut, board_title_from_prompt,
        create_thumbnail, thumbnail_path_for,
    };
    use crate::model::{AttachmentEdit, BoardNode, NewNodesRequest, NodeStatus};
    use async_channel::{Receiver, unbounded};
    use image::{ColorType, DynamicImage, ImageFormat, Rgba, RgbaImage};
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    #[test]
    fn board_titles_drop_markdown_and_line_breaks() {
        assert_eq!(
            board_title_from_prompt(
                "# Ela — Unified 4K Character Prompt\n\n## 1. Identity\nEla, **16–17**"
            ),
            "Ela — Unified 4K Character"
        );
        assert_eq!(
            board_title_from_prompt("\n\n- **A cozy cabin** in a snowy forest at dusk"),
            "A cozy cabin in a snowy forest at dusk"
        );
        assert_eq!(
            board_title_from_prompt(
                "Isometric illustration of a tiny home office with plants, pastel palette"
            ),
            "Isometric illustration of a tiny home office…"
        );
        assert_eq!(board_title_from_prompt("## \n***"), "New board");
    }

    fn repository(directory: &TempDir) -> (Repository, Receiver<RepositoryEvent>) {
        let generated = directory.path().join("generated");
        fs::create_dir_all(&generated).unwrap();
        let (sender, receiver) = unbounded();
        (
            Repository::open_at(
                DataPaths::at(directory.path().join("data"), generated),
                sender,
            )
            .unwrap(),
            receiver,
        )
    }

    fn save_patterned_image(path: &Path) {
        let image = RgbaImage::from_fn(64, 64, |x, y| {
            let offset = match (y % 2, x % 2) {
                (0, 0) => 1,
                (1, 1) => -1,
                _ => 0,
            };
            Rgba([
                (128_i16 + offset) as u8,
                (96_i16 + offset) as u8,
                (64_i16 + offset) as u8,
                255,
            ])
        });
        DynamicImage::ImageRgba8(image).save(path).unwrap();
    }

    fn node(id: impl Into<String>, parent_id: Option<String>) -> BoardNode {
        BoardNode {
            id: id.into(),
            parent_id,
            merged_from: Vec::new(),
            prompt: "test".into(),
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
        }
    }

    #[test]
    fn thumbnail_paths_preserve_svg_embeddable_formats() {
        assert_eq!(
            thumbnail_path_for(Path::new("/tmp/example.JPG")).as_deref(),
            Some(Path::new("/tmp/t_example.JPG"))
        );
        assert_eq!(
            thumbnail_path_for(Path::new("/tmp/example.webp")).as_deref(),
            Some(Path::new("/tmp/t_example.webp"))
        );
    }

    #[test]
    fn atomic_writes_replace_an_existing_file() {
        let directory = TempDir::new().unwrap();
        let destination = directory.path().join("boards.json");

        atomic_write(&destination, b"first").unwrap();
        atomic_write(&destination, b"second").unwrap();

        assert_eq!(fs::read(destination).unwrap(), b"second");
    }

    #[test]
    fn unsupported_sprite_formats_receive_png_thumbnails() {
        let directory = TempDir::new().expect("temporary directory");
        let source = directory.path().join("source.bmp");
        RgbaImage::from_pixel(8, 4, Rgba([23, 45, 67, 255]))
            .save_with_format(&source, ImageFormat::Bmp)
            .expect("BMP fixture");

        create_thumbnail(&source).expect("thumbnail");

        let thumbnail = directory.path().join("t_source.bmp.png");
        assert!(thumbnail.exists());
        assert_eq!(
            image::ImageReader::open(&thumbnail)
                .expect("open thumbnail")
                .with_guessed_format()
                .expect("detect thumbnail format")
                .format(),
            Some(ImageFormat::Png)
        );
    }

    #[test]
    fn cleanup_preserves_shared_inputs_attempts_and_undo_until_expiry() {
        let directory = TempDir::new().unwrap();
        let (repository, _) = repository(&directory);
        let id = repository.create_board().unwrap().id;
        let images = repository.paths.images.join(&id);
        fs::create_dir(&images).unwrap();
        let store = |name: &str| {
            let name = format!("1700000000000-01234567-{name}.png");
            for prefix in ["", "s_", "t_"] {
                fs::write(images.join(format!("{prefix}{name}")), [1]).unwrap();
            }
            format!("/images/{id}/{name}")
        };
        let mut kept = node("kept", None);
        kept.images.push(store("result"));
        kept.attempts.push(store("attempt"));
        kept.source_images.push(store("source"));
        kept.attachments.push(store("shared"));
        let mut removed = node("removed", None);
        removed.attachments = kept.attachments.clone();
        removed.images.push(store("discarded"));
        board_mut(&mut repository.inner.write(), &id).unwrap().nodes = vec![kept, removed];
        let (_, undo) = repository.delete_subtree(&id, "removed").unwrap();
        repository.flush();
        assert_eq!(repository.unused_images(&[]).unwrap().bytes, 0);

        repository
            .inner
            .write()
            .trash
            .get_mut(&undo)
            .unwrap()
            .expires_at = std::time::Instant::now();
        let preview = repository.unused_images(&[]).unwrap();
        assert_eq!(preview.bytes, 3);
        store("after-preview");
        let (folder, moved) = repository.stage_unused_images(&preview).unwrap().unwrap();
        assert_eq!(moved, 3);
        for prefix in ["", "s_", "t_"] {
            let name = format!("{prefix}1700000000000-01234567-discarded.png");
            assert!(folder.join("images").join(&id).join(&name).is_file());
            assert!(!images.join(name).exists());
        }
        assert_eq!(repository.unused_images(&[]).unwrap().bytes, 3);
    }

    #[test]
    fn cleanup_rechecks_disk_and_open_boards_and_skips_unmanaged_files() {
        let directory = TempDir::new().unwrap();
        let (repository, _) = repository(&directory);
        let id = repository.create_board().unwrap().id;
        let images = repository.paths.images.join(&id);
        fs::create_dir(&images).unwrap();
        let saved = "1700000000000-01234567-saved.png";
        let restored = "1700000000000-01234567-restored.png";
        let changed = "1700000000000-01234567-changed.png";
        let legacy = "mr9xyn0i-old.png";
        for name in [
            saved,
            restored,
            changed,
            legacy,
            "t_mr9xyn0i-old.png",
            "t_o_mr9xyn0i-old.png",
            "photo.png",
            "mountain-trip.png",
        ] {
            fs::write(images.join(name), [1]).unwrap();
        }
        fs::write(
            images.join(super::fresh_image_name(Path::new("upload.png"))),
            [1],
        )
        .unwrap();
        fs::write(
            repository.paths.root.join("chats.json"),
            format!(r#"[{{"messages":[{{"images":["/images/{id}/{legacy}"]}}]}}]"#),
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            images.join(saved),
            images.join("1700000000000-12345678-link.png"),
        )
        .unwrap();
        let mut card = node("one", None);
        card.images.push(format!("/images/{id}/{saved}"));
        board_mut(&mut repository.inner.write(), &id)
            .unwrap()
            .nodes
            .push(card);
        repository.flush();
        // Model a change in memory that hasn't been persisted.
        board_mut(&mut repository.inner.write(), &id).unwrap().nodes[0]
            .images
            .clear();
        let preview = repository.unused_images(&[]).unwrap();
        assert_eq!(preview.bytes, 2);
        board_mut(&mut repository.inner.write(), &id).unwrap().nodes[0]
            .attachments
            .push(format!("/images/{id}/{restored}"));
        fs::write(images.join(changed), [1, 2]).unwrap();
        assert!(repository.stage_unused_images(&preview).unwrap().is_none());
    }

    #[test]
    fn deleting_a_deep_subtree_visits_each_node_once() {
        let directory = TempDir::new().unwrap();
        let (repository, _) = repository(&directory);
        let board = repository.create_board().unwrap();
        {
            let mut state = repository.inner.write();
            let board = board_mut(&mut state, &board.id).unwrap();
            board.nodes = (0..1_000)
                .map(|index| {
                    node(
                        format!("node-{index}"),
                        (index > 0).then(|| format!("node-{}", index - 1)),
                    )
                })
                .collect();
        }

        let (deleted, _) = repository.delete_subtree(&board.id, "node-0").unwrap();

        assert_eq!(deleted.len(), 1_000);
        assert!(repository.board(&board.id).unwrap().nodes.is_empty());
    }

    /// Board mutations arrive from the main thread and from every generation
    /// worker at once, and they no longer write the file themselves. Closing
    /// the repository must still leave every one of them on disk.
    #[test]
    fn concurrent_mutations_all_survive_a_reopen() {
        let directory = TempDir::new().unwrap();
        let (open, _receiver) = repository(&directory);
        let boards: Vec<_> = (0..8).map(|_| open.create_board().unwrap().id).collect();

        std::thread::scope(|scope| {
            for (index, board_id) in boards.iter().enumerate() {
                let open = open.clone();
                scope.spawn(move || {
                    for revision in 0..20 {
                        open.rename_board(board_id, &format!("board {index} rev {revision}"))
                            .unwrap();
                    }
                });
            }
        });
        drop(open);

        let (reopened, _) = repository(&directory);
        for (index, board_id) in boards.iter().enumerate() {
            assert_eq!(
                reopened.board(board_id).unwrap().title,
                format!("board {index} rev 19")
            );
        }
    }

    #[test]
    fn imports_record_image_sizes_that_survive_a_reopen() {
        let directory = TempDir::new().unwrap();
        let attachment = directory.path().join("wide.png");
        DynamicImage::ImageRgba8(RgbaImage::new(48, 32))
            .save(&attachment)
            .unwrap();
        let (open, _receiver) = repository(&directory);
        let board = open.create_board().unwrap();
        let node = open
            .add_nodes(
                &board.id,
                NewNodesRequest {
                    prompt: "wide".into(),
                    parent_id: None,
                    merged_from: Vec::new(),
                    source_images: None,
                    aspect: "auto".into(),
                    count: 1,
                    attachment_paths: vec![attachment],
                    attachment_urls: Vec::new(),
                    position: None,
                },
            )
            .unwrap()
            .remove(0);
        let imported = node.attachments[0].clone();
        open.record_image_sizes(&board.id, [("/images/orphan".to_owned(), [7, 9])]);
        drop(open);

        let (reopened, _) = repository(&directory);
        let sizes = reopened.board(&board.id).unwrap().image_sizes;
        assert_eq!(sizes.get(&imported), Some(&[48, 32]));
        // A size no node refers to is dropped rather than saved forever.
        assert!(!sizes.contains_key("/images/orphan"));
    }

    #[test]
    fn the_thumbnail_sweep_rebuilds_oversized_thumbnails_of_referenced_images() {
        let directory = TempDir::new().unwrap();
        let attachment = directory.path().join("wide.png");
        DynamicImage::ImageRgba8(RgbaImage::new(48, 32))
            .save(&attachment)
            .unwrap();
        let (repository, _receiver) = repository(&directory);
        let board = repository.create_board().unwrap();
        let node = repository
            .add_nodes(
                &board.id,
                NewNodesRequest {
                    prompt: "wide".into(),
                    parent_id: None,
                    merged_from: Vec::new(),
                    source_images: None,
                    aspect: "auto".into(),
                    count: 1,
                    attachment_paths: vec![attachment],
                    attachment_urls: Vec::new(),
                    position: None,
                },
            )
            .unwrap()
            .remove(0);
        let thumbnail = repository
            .thumbnail_path(&board.id, &node.attachments[0])
            .unwrap();
        // A small source keeps its own size instead of being scaled up.
        assert_eq!(image::image_dimensions(&thumbnail).unwrap(), (48, 32));

        DynamicImage::ImageRgba8(RgbaImage::new(900, 600))
            .save(&thumbnail)
            .unwrap();
        repository.refresh_stale_thumbnails();

        assert_eq!(image::image_dimensions(&thumbnail).unwrap(), (48, 32));
    }

    #[test]
    fn regenerating_with_an_attachment_edit_replaces_the_references() {
        let directory = TempDir::new().unwrap();
        let files: Vec<_> = ["a.png", "b.png", "c.png"]
            .into_iter()
            .map(|name| {
                let path = directory.path().join(name);
                DynamicImage::ImageRgba8(RgbaImage::new(8, 8))
                    .save(&path)
                    .unwrap();
                path
            })
            .collect();
        let (open, _receiver) = repository(&directory);
        let board = open.create_board().unwrap();
        let node = open
            .add_nodes(
                &board.id,
                NewNodesRequest {
                    prompt: "references".into(),
                    parent_id: None,
                    merged_from: Vec::new(),
                    source_images: None,
                    aspect: "auto".into(),
                    count: 1,
                    attachment_paths: files[..2].to_vec(),
                    attachment_urls: Vec::new(),
                    position: None,
                },
            )
            .unwrap()
            .remove(0);

        let edit = AttachmentEdit {
            keep: vec![node.attachments[1].clone()],
            add: vec![files[2].clone()],
        };
        let edited = open
            .regenerate_node(&board.id, &node.id, None, None, Some(edit))
            .unwrap();

        assert_eq!(edited.attachments.len(), 2);
        assert_eq!(edited.attachments[0], node.attachments[1]);
        assert!(!node.attachments.contains(&edited.attachments[1]));
        assert!(open.image_path(&board.id, &edited.attachments[1]).is_some());

        // A plain retry leaves the references alone.
        let retried = open
            .regenerate_node(&board.id, &node.id, None, None, None)
            .unwrap();
        assert_eq!(retried.attachments, edited.attachments);
    }

    #[test]
    fn generated_import_conditions_in_place_without_archiving_the_raw_bytes() {
        let directory = TempDir::new().unwrap();
        let (repository, _) = repository(&directory);
        let board = repository.create_board().unwrap();
        let source = directory.path().join("generated/source.png");
        save_patterned_image(&source);

        let url = repository.import_generated(&board.id, &source).unwrap();
        let stored = repository.image_path(&board.id, &url).unwrap();
        let marker = repository
            .conditioning_marker_path(&board.id, &stored)
            .unwrap();

        assert!(marker.exists());
        assert!(!marker.with_file_name(stored.file_name().unwrap()).exists());
        assert_eq!(image::open(&stored).unwrap().color(), ColorType::Rgba16);
        // Thumbnails stay 8-bit: a 16-bit PNG doubles their decode time.
        let thumbnail = super::thumbnail_path_for(&stored).unwrap();
        assert_eq!(image::open(thumbnail).unwrap().color(), ColorType::Rgba8);
    }

    #[test]
    fn legacy_generated_images_are_conditioned_once_and_emit_a_cache_refresh() {
        let directory = TempDir::new().unwrap();
        let (repository, receiver) = repository(&directory);
        let board = repository.create_board().unwrap();
        let source = directory.path().join("legacy.png");
        save_patterned_image(&source);
        let (_, url) = repository.copy_into_board(&board.id, &source).unwrap();
        let node = repository
            .add_nodes(
                &board.id,
                NewNodesRequest {
                    prompt: "legacy".into(),
                    parent_id: None,
                    merged_from: Vec::new(),
                    source_images: None,
                    aspect: "auto".into(),
                    count: 1,
                    attachment_paths: Vec::new(),
                    attachment_urls: Vec::new(),
                    position: None,
                },
            )
            .unwrap()
            .remove(0);
        repository
            .mutate_node(&board.id, &node.id, |node| {
                node.attempts = vec![url.clone()];
                node.images = vec![url.clone()];
            })
            .unwrap();
        while receiver.try_recv().is_ok() {}

        repository.condition_existing_generated_images();

        let stored = repository.image_path(&board.id, &url).unwrap();
        let marker = repository
            .conditioning_marker_path(&board.id, &stored)
            .unwrap();
        assert!(marker.exists());
        assert!(!marker.with_file_name(stored.file_name().unwrap()).exists());
        assert_eq!(image::open(stored).unwrap().color(), ColorType::Rgba16);
        assert!(matches!(
            receiver.try_recv(),
            Ok(RepositoryEvent::ImagesRewritten)
        ));

        repository.condition_existing_generated_images();
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn combined_parents_must_exist_on_the_board_and_differ_from_the_parent() {
        let directory = TempDir::new().unwrap();
        let (repository, _receiver) = repository(&directory);
        let board = repository.create_board().unwrap();
        let request =
            |prompt: &str, parent_id: Option<String>, merged_from: Vec<String>| NewNodesRequest {
                prompt: prompt.into(),
                parent_id,
                merged_from,
                source_images: None,
                aspect: "auto".into(),
                count: 1,
                attachment_paths: Vec::new(),
                attachment_urls: Vec::new(),
                position: None,
            };
        let a = repository
            .add_nodes(&board.id, request("a", None, Vec::new()))
            .unwrap()
            .remove(0);
        let b = repository
            .add_nodes(&board.id, request("b", None, Vec::new()))
            .unwrap()
            .remove(0);

        let combined = repository
            .add_nodes(
                &board.id,
                request(
                    "a with b",
                    Some(a.id.clone()),
                    vec![a.id.clone(), b.id.clone(), "missing".into()],
                ),
            )
            .unwrap()
            .remove(0);
        assert_eq!(combined.merged_from, vec![b.id.clone()]);

        let root = repository
            .add_nodes(&board.id, request("root", None, vec![b.id.clone()]))
            .unwrap()
            .remove(0);
        assert!(root.merged_from.is_empty());
    }
}
