//! User-initiated cleanup. Only consider files named by our importers inside
//! known boards. Keep one reviewable folder in the system Trash per cleanup.

use super::{Repository, TRASH_TTL, is_svg_embeddable_raster, now_ms};
use crate::model::{Board, BoardNode};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct UnusedImages {
    pub(crate) bytes: u64,
    // Relative to images/, with the size and modification time seen at preview.
    files: BTreeMap<PathBuf, (u64, SystemTime)>,
}

impl Repository {
    pub(crate) fn unused_images(&self, draft_urls: &[String]) -> Result<UnusedImages> {
        // A pending or failed save can leave the on-disk boards different from
        // the open ones. Both must agree that a file is unused.
        let mut unused = UnusedImages::default();
        if !self.paths.boards_file.try_exists()? || !real_directory(&self.paths.images)? {
            return Ok(unused);
        }
        let saved: Vec<Board> = serde_json::from_slice(&fs::read(&self.paths.boards_file)?)?;
        let mut keep = HashSet::new();
        for url in draft_urls {
            keep_image(&mut keep, url);
        }
        for board in &saved {
            keep_nodes(&mut keep, &board.nodes);
        }
        let legacy = self.paths.root.join("chats.json");
        if legacy.try_exists()? {
            keep_legacy_images(&mut keep, &serde_json::from_slice(&fs::read(legacy)?)?);
        }
        let boards = {
            let state = self.inner.read();
            let now = Instant::now();
            for entry in state.trash.values() {
                if entry.expires_at > now {
                    keep_nodes(&mut keep, &entry.nodes);
                }
            }
            state.boards.clone()
        };
        for board in &boards {
            keep_nodes(&mut keep, &board.nodes);
        }

        // Imports write files before attaching their URLs to a node. Their
        // names carry the import time even when a copy preserves an old mtime.
        let cutoff = now_ms() - TRASH_TTL.as_millis() as i64;
        for board in &boards {
            let id = &board.id;
            if Uuid::try_parse(id).is_err() || !saved.iter().any(|b| b.id == *id) {
                continue;
            }
            let directory = self.paths.images.join(id);
            if !real_directory(&directory)? {
                continue;
            }
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let Some(original) = imported_name(&name, cutoff) else {
                    continue;
                };
                if keep.contains(&format!("/images/{id}/{original}").to_ascii_lowercase()) {
                    continue;
                }
                // A base-36 stamp can also be a word (e.g. mountain-trip.png).
                // Only trust legacy names with a matching app thumbnail.
                if original.starts_with('m')
                    && !(directory.join(original).is_file()
                        && directory.join(format!("t_{original}")).is_file())
                {
                    continue;
                }
                let metadata = entry.metadata()?;
                if metadata.is_file() {
                    unused.bytes += metadata.len();
                    unused.files.insert(
                        Path::new(id).join(name),
                        (metadata.len(), metadata.modified()?),
                    );
                }
            }
        }
        Ok(unused)
    }

    /// Only move unchanged files that are still unused after confirmation.
    pub(super) fn stage_unused_images(
        &self,
        preview: &UnusedImages,
    ) -> Result<Option<(PathBuf, u64)>> {
        let mut files = self.unused_images(&[])?.files;
        files.retain(|path, info| preview.files.get(path) == Some(info));
        if files.is_empty() {
            return Ok(None);
        }
        let folder = self.paths.root.join(format!(
            "CodexImage unused images {}",
            chrono::Local::now().format("%Y-%m-%d %H%M%S%.3f")
        ));
        // Never use an auto-deleting tempdir here. Even after an interruption
        // or a full Trash, every moved file must remain recoverable.
        fs::create_dir(&folder)?;
        let mut moved = 0;
        for (relative, (size, _)) in files {
            let destination = folder.join("images").join(&relative);
            fs::create_dir_all(destination.parent().unwrap())
                .and_then(|()| fs::rename(self.paths.images.join(relative), destination))
                .with_context(|| {
                    format!("Cleanup stopped. Moved files are in {}", folder.display())
                })?;
            moved += size;
        }
        Ok(Some((folder, moved)))
    }

    pub(crate) fn trash_unused_images(&self, preview: &UnusedImages) -> Result<u64> {
        let Some((folder, bytes)) = self.stage_unused_images(preview)? else {
            return Ok(0);
        };
        #[cfg(target_os = "macos")]
        let result = {
            // Avoid a Finder automation permission prompt.
            use trash::macos::{DeleteMethod, TrashContextExtMacos};
            let mut context = trash::TrashContext::new();
            context.set_delete_method(DeleteMethod::NsFileManager);
            context.delete(&folder)
        };
        #[cfg(not(target_os = "macos"))]
        let result = trash::delete(&folder);
        result.with_context(|| format!("Could not move {} to Trash", folder.display()))?;
        Ok(bytes)
    }
}

fn real_directory(path: &Path) -> std::io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn keep_nodes(keep: &mut HashSet<String>, nodes: &[BoardNode]) {
    for url in nodes.iter().flat_map(BoardNode::image_urls) {
        keep_image(keep, url);
    }
}

fn keep_image(keep: &mut HashSet<String>, url: &str) {
    if let Some((directory, name)) = url.rsplit_once('/') {
        let original = imported_name(name, i64::MAX).unwrap_or(name);
        keep.insert(format!("{directory}/{original}").to_ascii_lowercase());
    }
}

fn keep_legacy_images(keep: &mut HashSet<String>, value: &serde_json::Value) {
    match value {
        serde_json::Value::String(url) if url.starts_with("/images/") => {
            keep_image(keep, url);
        }
        serde_json::Value::Array(items) => {
            for item in items {
                keep_legacy_images(keep, item);
            }
        }
        serde_json::Value::Object(fields) => {
            for item in fields.values() {
                keep_legacy_images(keep, item);
            }
        }
        _ => {}
    }
}

/// Map both thumbnail sizes and the Electron app's o_ copy to the original.
fn imported_name(name: &str, cutoff: i64) -> Option<&str> {
    let thumb = name.strip_prefix("t_").or_else(|| name.strip_prefix("s_"));
    let mut original = thumb.unwrap_or(name);
    // Apply the same grouping to a real file named *.bmp.png as to the
    // PNG thumbnails of a BMP. Either reference protects both.
    if let Some(base) = original.strip_suffix(".png")
        && !is_svg_embeddable_raster(Path::new(base))
        && image::ImageFormat::from_path(base).is_ok()
    {
        original = base;
    }
    let source = original.strip_prefix("o_").unwrap_or(original);
    let (stamp, rest) = source.split_once('-')?;
    let known = if stamp.len() == 13 && stamp.bytes().all(|c| c.is_ascii_digit()) {
        let (salt, _) = rest.split_once('-')?;
        stamp.parse::<i64>().ok()? < cutoff
            && salt.len() == 8
            && salt.bytes().all(|c| c.is_ascii_hexdigit())
    } else {
        // Legacy imports used a base-36 timestamp.
        stamp.len() == 8 && stamp.starts_with('m') && i64::from_str_radix(stamp, 36).ok()? < cutoff
    };
    (known && image::ImageFormat::from_path(source).is_ok()).then_some(source)
}
