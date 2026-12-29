//! An empty thumbnail path marks a pending job so the canvas skips the original.

use super::app::AppView;
use super::card::{CanvasImageAsset, CanvasNode};
use crate::model::BoardNode;
use crate::storage::{create_thumbnail, sprite_thumbnail_path_for, thumbnail_path_for};
use gpui::{Context, Task};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct BoardImages {
    pub(super) assets: HashMap<String, CanvasImageAsset>,
    pub(super) ratios: HashMap<String, f32>,
    tasks: Vec<Task<()>>,
}

struct ResolvedImage {
    url: String,
    thumbnail: Option<PathBuf>,
    sprite: Option<PathBuf>,
    size: Option<[u32; 2]>,
}

struct ImageJob {
    url: String,
    original: Arc<Path>,
    thumbnail: Option<PathBuf>,
    read_size: bool,
}

fn resolve_image_job(job: ImageJob) -> ResolvedImage {
    let mut thumbnail = job.thumbnail.filter(|path| path.exists());
    let mut size = None;
    if thumbnail.is_none()
        && let Ok(created) = create_thumbnail(&job.original)
    {
        thumbnail = thumbnail_path_for(&job.original).filter(|path| path.exists());
        size = Some(created);
    }
    let sprite = sprite_thumbnail_path_for(&job.original).filter(|path| path.exists());
    if job.read_size && size.is_none() {
        size = image::image_dimensions(&job.original)
            .ok()
            .map(|(width, height)| [width, height]);
    }
    ResolvedImage {
        url: job.url,
        thumbnail,
        sprite,
        size,
    }
}

/// Limit concurrent full-resolution decodes to the available cores.
fn resolve_image_jobs(batch: Vec<ImageJob>) -> Vec<ResolvedImage> {
    if batch.len() <= 1 {
        return batch.into_iter().map(resolve_image_job).collect();
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, |count| count.get())
        .min(batch.len());
    let jobs = std::sync::Mutex::new(batch.into_iter());
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut resolved = Vec::new();
                    loop {
                        // Release the lock before decoding so workers can run in parallel.
                        let job = jobs.lock().unwrap().next();
                        let Some(job) = job else { break };
                        resolved.push(resolve_image_job(job));
                    }
                    resolved
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap_or_default())
            .collect()
    })
}

fn ratio_of([width, height]: [u32; 2]) -> Option<f32> {
    (width > 0 && height > 0).then(|| width as f32 / height as f32)
}

impl AppView {
    pub(super) fn refresh_image_metadata(&mut self, cx: &mut Context<Self>) {
        let Some(board) = self.board.as_ref() else {
            self.images = BoardImages::default();
            return;
        };
        let board_id = &board.id;
        let repository = self.engine.repository();
        let mut jobs = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for url in board.nodes.iter().flat_map(BoardNode::image_urls) {
            if !seen.insert(url.as_str()) {
                continue;
            }
            if self.images.assets.contains_key(url) {
                continue;
            }
            let Some(original) = repository.image_path(board_id, url) else {
                continue;
            };
            // Resolve existing files before the first sprite rasterization.
            let original: Arc<Path> = Arc::from(original);
            let thumbnail_path = thumbnail_path_for(&original);
            let ready_thumbnail = thumbnail_path.as_ref().filter(|path| path.is_file());
            let ready_sprite = sprite_thumbnail_path_for(&original).filter(|path| path.is_file());
            if let Some(ratio) = board.image_sizes.get(url).and_then(|size| ratio_of(*size)) {
                self.images.ratios.insert(url.clone(), ratio);
            }
            let read_size = !self.images.ratios.contains_key(url);
            let thumbnail: Arc<Path> =
                Arc::from(ready_thumbnail.map_or(Path::new(""), PathBuf::as_path));
            if ready_thumbnail.is_none() || read_size {
                jobs.push(ImageJob {
                    url: url.clone(),
                    original: original.clone(),
                    thumbnail: thumbnail_path,
                    read_size,
                });
            }
            self.images.assets.insert(
                url.clone(),
                CanvasImageAsset {
                    sprite: ready_sprite
                        .map(Arc::from)
                        .unwrap_or_else(|| thumbnail.clone()),
                    thumbnail,
                    original,
                },
            );
        }
        self.images
            .assets
            .retain(|url, _| seen.contains(url.as_str()));
        self.images
            .ratios
            .retain(|url, _| seen.contains(url.as_str()));
        drop(seen);
        self.spawn_image_jobs(board_id.to_owned(), jobs, cx);
    }

    /// Apply each batch together to limit layout passes.
    fn spawn_image_jobs(&mut self, board_id: String, jobs: Vec<ImageJob>, cx: &mut Context<Self>) {
        const BATCH: usize = 64;
        if jobs.is_empty() {
            return;
        }
        self.images.tasks.retain(|task| !task.is_ready());
        let task = cx.spawn(async move |weak, cx| {
            let mut jobs = jobs.into_iter();
            while !jobs.as_slice().is_empty() {
                let batch: Vec<_> = jobs.by_ref().take(BATCH).collect();
                let resolved = smol::unblock(move || resolve_image_jobs(batch)).await;
                if weak
                    .update(cx, |view, cx| {
                        view.apply_image_metadata(&board_id, resolved, cx)
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        self.images.tasks.push(task);
    }

    fn apply_image_metadata(
        &mut self,
        board_id: &str,
        resolved: Vec<ResolvedImage>,
        cx: &mut Context<Self>,
    ) {
        if self.board_id().ok() != Some(board_id) {
            return;
        }
        let mut assets_changed = false;
        let mut layout_changed = false;
        let mut learned_sizes = Vec::new();
        for image in resolved {
            let Some(asset) = self.images.assets.get_mut(&image.url) else {
                continue;
            };
            let thumbnail = image
                .thumbnail
                .map(Arc::from)
                .unwrap_or_else(|| asset.original.clone());
            if asset.thumbnail != thumbnail {
                asset.thumbnail = thumbnail;
                assets_changed = true;
            }
            let sprite = image
                .sprite
                .map(Arc::from)
                .unwrap_or_else(|| asset.thumbnail.clone());
            if asset.sprite != sprite {
                asset.sprite = sprite;
                assets_changed = true;
            }
            let Some(size) = image.size else { continue };
            if let Some(ratio) = ratio_of(size)
                && self.images.ratios.insert(image.url.clone(), ratio) != Some(ratio)
            {
                layout_changed = true;
            }
            learned_sizes.push((image.url, size));
        }
        if !learned_sizes.is_empty() {
            // Persist missing dimensions to avoid rereading headers on the next open.
            self.engine
                .repository()
                .record_image_sizes(board_id, learned_sizes);
        }
        if layout_changed {
            self.refresh_layout(cx);
            cx.notify();
        } else if assets_changed {
            self.refresh_canvas_assets(cx);
            cx.notify();
        }
    }

    /// A path change alone leaves card geometry intact.
    fn refresh_canvas_assets(&mut self, cx: &mut Context<Self>) {
        let cards = self
            .canvas_nodes
            .iter()
            .map(|card| {
                if self.canvas_node_assets_are_current(card) {
                    return Arc::clone(card);
                }
                Arc::new(CanvasNode::build(
                    &card.node,
                    card.prompt_lines.clone(),
                    card.output_layout.clone(),
                    card.expanded,
                    |url| self.image_asset(url),
                ))
            })
            .collect();
        self.canvas_nodes = Arc::new(cards);
        self.refresh_overlay_data(cx);
    }

    pub(super) fn canvas_node_assets_are_current(&self, canvas_node: &CanvasNode) -> bool {
        let unchanged = |url: &str, used: &CanvasImageAsset| {
            self.images
                .assets
                .get(url)
                .is_none_or(|current| current == used)
        };
        canvas_node
            .displayed_images
            .iter()
            .all(|image| unchanged(&image.url, &image.asset))
            && canvas_node
                .node
                .attachments
                .iter()
                .zip(&canvas_node.attachment_images)
                .all(|(url, asset)| unchanged(url, asset))
    }

    pub(super) fn image_asset(&self, url: &str) -> CanvasImageAsset {
        self.images.assets.get(url).cloned().unwrap_or_else(|| {
            let path: Arc<Path> = Arc::from(
                self.board_id()
                    .ok()
                    .and_then(|id| self.engine.repository().image_path(id, url))
                    .unwrap_or_default(),
            );
            CanvasImageAsset {
                thumbnail: path.clone(),
                sprite: path.clone(),
                original: path,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_support::test_window;
    use gpui::TestAppContext;

    #[gpui::test]
    fn references_share_paths_and_late_results_do_not_restore_removed_images(
        cx: &mut TestAppContext,
    ) {
        let (_directory, handle) = test_window(cx);
        handle
            .update(cx, |view, _, cx| {
                let url = "/images/board/reference.png";
                let original = view.engine.repository().image_path("board", url).unwrap();
                std::fs::create_dir_all(original.parent().unwrap()).unwrap();
                let thumbnail = thumbnail_path_for(&original).unwrap();
                std::fs::write(&thumbnail, []).unwrap();
                let board = Arc::make_mut(view.board.as_mut().unwrap());
                board.image_sizes.insert(url.into(), [640, 320]);
                board.nodes[0].images.push(url.into());
                board.nodes[0].attachments.push(url.into());
                view.refresh_image_metadata(cx);
                view.refresh_layout(cx);
                let card = &view.canvas_nodes[0];
                let asset = &card.displayed_images[0].asset;
                assert_eq!(view.images.ratios[url], 2.);
                assert_eq!(asset.thumbnail.as_ref(), thumbnail.as_path());
                assert!(Arc::ptr_eq(
                    &asset.thumbnail,
                    &card.attachment_images[0].thumbnail
                ));
                assert!(view.images.tasks.is_empty());

                Arc::make_mut(view.board.as_mut().unwrap()).nodes.clear();
                view.refresh_image_metadata(cx);
                view.apply_image_metadata(
                    "board",
                    vec![ResolvedImage {
                        url: url.into(),
                        thumbnail: Some(thumbnail),
                        sprite: None,
                        size: Some([10, 10]),
                    }],
                    cx,
                );
                assert!(view.images.assets.is_empty());
                assert!(view.images.ratios.is_empty());
            })
            .unwrap();
    }
}
