//! Decoded images and card sprites share an eviction policy based on decoded bytes and item count.

use gpui::{
    App, Asset, Context, Entity, EntityId, Image, ImageCache, ImageCacheError, ImgResourceLoader,
    RenderImage, Resource, Task, WeakEntity, Window,
};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

// The GPU atlas may hold a second copy of each decoded image.
pub const DECODED_IMAGE_CACHE_BUDGET: usize = 96 * 1024 * 1024;
const DECODED_IMAGE_CACHE_MAX_ITEMS: usize = 1_024;
// Keep small sprites resident during zoom-out to avoid rerasterizing the board.
pub const CARD_SPRITE_CACHE_BUDGET: usize = 48 * 1024 * 1024;
const CARD_SPRITE_CACHE_MAX_ITEMS: usize = 1_024;

/// Long-edge limit in pixels for originals until the lightbox requests native resolution.
pub const DECODED_LONG_EDGE_CAP: u32 = 2048;
/// Use the stored thumbnail size for all views so they share a decode.
pub const THUMBNAIL_DECODE_CAP: u32 = crate::storage::THUMBNAIL_MAX_DIMENSION;

/// Limit main-thread atlas uploads per frame when several decodes finish together.
const FIRST_PAINT_BYTES_PER_FRAME: usize = 16 * 1024 * 1024;

/// Capped and native decodes can coexist during lightbox zoom.
#[derive(Clone, PartialEq, Eq, Hash)]
struct DecodeKey {
    resource: Resource,
    max_dimension: Option<u32>,
}

type DecodeResult = Result<Arc<RenderImage>, ImageCacheError>;

fn load_capped(
    source: DecodeKey,
    cx: &mut App,
) -> impl Future<Output = DecodeResult> + Send + 'static {
    let load = ImgResourceLoader::load(source.resource.clone(), cx);
    let file_backed = matches!(&source.resource, Resource::Path(_));
    let decode = async move {
        if let Resource::Path(path) = &source.resource
            && let Some(image) = crate::disk_cache::load(path, source.max_dimension)
        {
            return Ok(Arc::new(image));
        }

        // ImageIO can downsample without allocating the full source bitmap.
        #[cfg(target_os = "macos")]
        if let Resource::Path(path) = &source.resource
            && prefers_direct_imageio(path, source.max_dimension)
            && let Ok(bytes) = std::fs::read(path)
            && let Some(image) = super::imageio::decode_render_image(bytes, source.max_dimension)
        {
            let image = Arc::new(image);
            store_sidecar_in_background(path.clone(), source.max_dimension, image.clone());
            return Ok(image);
        }

        let decoded = match load.await {
            Ok(image) => Ok(match source.max_dimension {
                Some(max_dimension) => downscale_to_fit(image, max_dimension),
                None => image,
            }),
            // ImageIO also supports formats GPUI cannot decode.
            Err(error) => {
                #[cfg(target_os = "macos")]
                if let Resource::Path(path) = &source.resource
                    && let Ok(bytes) = std::fs::read(path)
                    && let Some(image) =
                        super::imageio::decode_render_image(bytes, source.max_dimension)
                {
                    Ok(Arc::new(image))
                } else {
                    Err(error)
                }
                #[cfg(not(target_os = "macos"))]
                Err(error)
            }
        };
        if let (Ok(image), Resource::Path(path)) = (&decoded, &source.resource) {
            store_sidecar_in_background(path.clone(), source.max_dimension, image.clone());
        }
        decoded
    };
    async move {
        if file_backed {
            // Limit concurrent decodes before dispatching to the blocking pool.
            let _permit = decode_permits().acquire().await;
            // Both GPUI and the disk cache perform synchronous file reads.
            smol::unblock(move || smol::block_on(decode)).await
        } else {
            decode.await
        }
    }
}

fn decode_permits() -> &'static smol::lock::Semaphore {
    static PERMITS: std::sync::OnceLock<smol::lock::Semaphore> = std::sync::OnceLock::new();
    PERMITS.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        smol::lock::Semaphore::new(cores.saturating_sub(1).max(2))
    })
}

/// Sidecar writes benefit future reads and can finish after the current paint.
fn store_sidecar_in_background(
    path: Arc<std::path::Path>,
    max_dimension: Option<u32>,
    image: Arc<RenderImage>,
) {
    smol::unblock(move || crate::disk_cache::store(&path, max_dimension, &image)).detach();
}

#[cfg(target_os = "macos")]
fn prefers_direct_imageio(path: &std::path::Path, max_dimension: Option<u32>) -> bool {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    if extension
        .as_deref()
        .is_some_and(|extension| matches!(extension, "heic" | "heif" | "hif"))
    {
        // Skip GPUI's unsupported-format read for HEIC files.
        return true;
    }
    let Some(max_dimension) = max_dimension else {
        return false;
    };
    // Keep animated images and SVGs in GPUI's decoder.
    let supported_static = extension.as_deref().is_some_and(|extension| {
        matches!(extension, "png" | "jpg" | "jpeg" | "tif" | "tiff" | "bmp")
    });
    supported_static
        && image::image_dimensions(path)
            .is_ok_and(|(width, height)| width.max(height) > max_dimension.saturating_mul(2))
}

/// Resize oversized frames while preserving animation timing.
fn downscale_to_fit(image: Arc<RenderImage>, max: u32) -> Arc<RenderImage> {
    if image.frame_count() == 0
        || (0..image.frame_count()).all(|index| {
            let size = image.size(index);
            (size.width.0 as u32).max(size.height.0 as u32) <= max
        })
    {
        return image;
    }

    let mut frames = Vec::with_capacity(image.frame_count());
    for index in 0..image.frame_count() {
        let size = image.size(index);
        let (width, height) = (size.width.0 as u32, size.height.0 as u32);
        let Some(bytes) = image.as_bytes(index) else {
            return image;
        };
        let Some(buffer) =
            image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(width, height, bytes)
        else {
            return image;
        };
        let resized = if width == 0 || height == 0 || width.max(height) <= max {
            image::RgbaImage::from_raw(width, height, bytes.to_vec())
                .expect("the borrowed image buffer already validated its length")
        } else {
            let scale = max as f32 / width.max(height) as f32;
            let scaled_width = ((width as f32 * scale).round() as u32).max(1);
            let scaled_height = ((height as f32 * scale).round() as u32).max(1);
            // Per-channel filtering preserves BGRA order.
            image::imageops::resize(
                &buffer,
                scaled_width,
                scaled_height,
                image::imageops::FilterType::CatmullRom,
            )
        };
        frames.push(image::Frame::from_parts(resized, 0, 0, image.delay(index)));
    }
    Arc::new(RenderImage::new(frames))
}

struct CacheEntry {
    image: Option<DecodeResult>,
    decoded_bytes: usize,
    last_used: Access,
    load_serial: u64,
    notify_targets: Vec<EntityId>,
    unpainted: bool,
    /// Eviction drops the task to cancel pending work.
    _load: Option<Task<()>>,
}

/// Prefetches keep their LRU order but never protect an entry from eviction.
#[derive(Clone, Copy)]
enum Access {
    Prefetch(u64),
    Paint(u64),
}

struct Budget {
    decoded_bytes: usize,
    byte_budget: usize,
    max_items: usize,
    clock: u64,
    frame_start: u64,
}

impl Budget {
    fn new(byte_budget: usize, max_items: usize) -> Self {
        Self {
            decoded_bytes: 0,
            byte_budget,
            max_items,
            clock: 0,
            frame_start: 0,
        }
    }

    // Use the LRU clock to identify paints in this frame without a second key set.
    fn begin_frame(&mut self) {
        self.frame_start = self.clock;
    }

    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn add_bytes(&mut self, bytes: usize) {
        self.decoded_bytes = self.decoded_bytes.saturating_add(bytes);
    }

    fn remove_bytes(&mut self, bytes: usize) {
        self.decoded_bytes = self.decoded_bytes.saturating_sub(bytes);
    }
}

/// GPUI can replay a retained scene without calling `load`. Track usage only
/// across actual app renders so a replay cannot evict visible atlas tiles.
trait Weighted: 'static + Sized {
    type Key: Clone + 'static;

    fn budget(&self) -> &Budget;
    fn begin_frame(&mut self);
    fn accesses(&self) -> impl ExactSizeIterator<Item = (&Self::Key, Access)>;

    /// Returns whether the retained scene may reference the released tile.
    fn release(&mut self, key: &Self::Key, window: Option<&mut Window>, cx: &mut App) -> bool;

    fn over_limit(&self) -> bool {
        let budget = self.budget();
        budget.decoded_bytes > budget.byte_budget || self.accesses().len() > budget.max_items
    }

    /// Evict offscreen entries in LRU order. A true result requires a redraw.
    fn finish_frame(&mut self, mut window: Option<&mut Window>, cx: &mut App) -> bool {
        if !self.over_limit() {
            return false;
        }
        let frame_start = self.budget().frame_start;
        let mut candidates: Vec<_> = self
            .accesses()
            .filter_map(|(key, access)| match access {
                Access::Paint(stamp) if stamp > frame_start => None,
                Access::Paint(stamp) | Access::Prefetch(stamp) => Some((stamp, key.clone())),
            })
            .collect();
        candidates.sort_unstable_by_key(|(stamp, _)| *stamp);
        let mut evicted = false;
        for (_, oldest) in candidates {
            if !self.over_limit() {
                break;
            }
            evicted |= self.release(&oldest, window.as_deref_mut(), cx);
        }
        evicted
    }
}

/// Call at the start of the app render to trim both caches after paint.
pub(super) fn bracket_frame(
    image_cache: &Entity<DecodedImageCache>,
    sprite_cache: &Entity<CardSpriteCache>,
    view: EntityId,
    window: &mut Window,
    cx: &mut App,
) {
    image_cache.update_for_draw(cx, |cache, _| cache.begin_frame());
    sprite_cache.update_for_draw(cx, |cache, _| cache.begin_frame());
    let image_cache = image_cache.clone();
    let sprite_cache = sprite_cache.clone();
    window.on_next_frame(move |window, cx| {
        let images =
            image_cache.update_for_draw(cx, |cache, cx| cache.finish_frame(Some(window), cx));
        let sprites =
            sprite_cache.update_for_draw(cx, |cache, cx| cache.finish_frame(Some(window), cx));
        if images || sprites {
            cx.notify(view);
        }
    });
}

enum Blurred {
    /// Evicting the base image cancels the pending blur.
    Pending {
        _task: Task<()>,
    },
    Ready(Arc<RenderImage>),
}

pub(super) struct DecodedImageCache {
    entries: HashMap<DecodeKey, CacheEntry>,
    /// Blurred previews share the lifetime of their base decode.
    blurred: HashMap<DecodeKey, Blurred>,
    budget: Budget,
    next_load_serial: u64,
    first_paint_bytes_this_frame: usize,
    /// Temporarily lift the upload limit when restoring a hidden window.
    restoring: bool,
    awaited_decode_this_frame: bool,
    weak_self: WeakEntity<Self>,
}

impl Weighted for DecodedImageCache {
    type Key = DecodeKey;

    fn budget(&self) -> &Budget {
        &self.budget
    }

    fn begin_frame(&mut self) {
        self.budget.begin_frame();
        self.first_paint_bytes_this_frame = 0;
        self.restoring &= self.awaited_decode_this_frame;
        self.awaited_decode_this_frame = false;
    }

    fn accesses(&self) -> impl ExactSizeIterator<Item = (&DecodeKey, Access)> {
        self.entries
            .iter()
            .map(|(key, entry)| (key, entry.last_used))
    }

    fn release(&mut self, key: &DecodeKey, mut window: Option<&mut Window>, cx: &mut App) -> bool {
        if let Some(Blurred::Ready(blurred)) = self.blurred.remove(key) {
            self.budget.remove_bytes(decoded_image_bytes(&blurred));
            cx.drop_image(blurred, window.as_deref_mut());
        }
        let Some(entry) = self.entries.remove(key) else {
            return false;
        };
        self.budget.remove_bytes(entry.decoded_bytes);
        let Some(Ok(image)) = entry.image else {
            return false;
        };
        cx.drop_image(image, window);
        // Redrawing for an unpainted prefetch would start another prefetch cycle.
        !entry.unpainted
    }
}

impl DecodedImageCache {
    pub fn new(byte_budget: usize, cx: &mut Context<Self>) -> Self {
        cx.on_release(|cache, cx| {
            cache.release_all(None, cx);
        })
        .detach();

        Self {
            entries: HashMap::new(),
            blurred: HashMap::new(),
            budget: Budget::new(byte_budget, DECODED_IMAGE_CACHE_MAX_ITEMS),
            next_load_serial: 0,
            first_paint_bytes_this_frame: 0,
            restoring: false,
            awaited_decode_this_frame: false,
            weak_self: cx.weak_entity(),
        }
    }

    /// Lift the upload limit until a frame no longer waits for decodes.
    pub fn begin_restore(&mut self) {
        self.restoring = true;
        // Preserve restore mode across the first `begin_frame`.
        self.awaited_decode_this_frame = true;
    }

    pub fn load(
        &mut self,
        resource: &Resource,
        max_dimension: u32,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<DecodeResult> {
        self.load_key(
            DecodeKey {
                resource: resource.clone(),
                max_dimension: Some(max_dimension),
            },
            true,
            window,
            cx,
        )
    }

    /// Returns true for empty paths, failed decodes and images already handed to a paint.
    pub fn is_decoded(&self, resource: &Resource, max_dimension: u32) -> bool {
        if matches!(resource, Resource::Path(path) if path.as_os_str().is_empty()) {
            return true;
        }
        self.entries
            .get(&DecodeKey {
                resource: resource.clone(),
                max_dimension: Some(max_dimension),
            })
            .is_some_and(|entry| entry.image.is_some() && !entry.unpainted)
    }

    pub fn ready(
        &mut self,
        resource: &Resource,
        max_dimension: u32,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<DecodeResult> {
        self.load_key(
            DecodeKey {
                resource: resource.clone(),
                max_dimension: Some(max_dimension),
            },
            false,
            window,
            cx,
        )
    }

    /// Prefetch a lightbox neighbor without protecting it from eviction or requesting a redraw.
    pub fn prefetch(&mut self, resource: &Resource, window: &mut Window, cx: &mut App) {
        let key = DecodeKey {
            resource: resource.clone(),
            max_dimension: Some(DECODED_LONG_EDGE_CAP),
        };
        if self.entries.contains_key(&key) {
            return;
        }
        self.start_load(key, None, window, cx);
    }

    pub fn load_full(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<DecodeResult> {
        self.load_key(
            DecodeKey {
                resource: resource.clone(),
                max_dimension: None,
            },
            true,
            window,
            cx,
        )
    }

    fn load_key(
        &mut self,
        key: DecodeKey,
        start_missing: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<DecodeResult> {
        if matches!(&key.resource, Resource::Path(path) if path.as_os_str().is_empty()) {
            return None;
        }
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_used = Access::Paint(self.budget.tick());
            let Some(result) = &entry.image else {
                let target = window.current_view();
                if !entry.notify_targets.contains(&target) {
                    entry.notify_targets.push(target);
                }
                self.awaited_decode_this_frame = true;
                return None;
            };
            if entry.unpainted {
                // Always admit the first upload, even if it exceeds the budget.
                if !self.restoring
                    && self.first_paint_bytes_this_frame > 0
                    && self.first_paint_bytes_this_frame + entry.decoded_bytes
                        > FIRST_PAINT_BYTES_PER_FRAME
                {
                    window.request_animation_frame();
                    return None;
                }
                self.first_paint_bytes_this_frame += entry.decoded_bytes;
                entry.unpainted = false;
            }
            return Some(result.clone());
        }

        if start_missing {
            self.awaited_decode_this_frame = true;
            self.start_load(key, Some(window.current_view()), window, cx);
        }
        None
    }

    fn start_load(
        &mut self,
        key: DecodeKey,
        target: Option<EntityId>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let load = load_capped(key.clone(), cx);
        let load = cx.background_executor().spawn(load);
        let last_used = if target.is_some() {
            Access::Paint(self.budget.tick())
        } else {
            Access::Prefetch(self.budget.tick())
        };
        self.next_load_serial = self.next_load_serial.wrapping_add(1);
        let load_serial = self.next_load_serial;
        self.entries.insert(
            key.clone(),
            CacheEntry {
                image: None,
                decoded_bytes: 0,
                last_used,
                load_serial,
                notify_targets: target.into_iter().collect(),
                unpainted: false,
                _load: None,
            },
        );

        let cache = self.weak_self.clone();
        let completed_key = key.clone();
        let task = window.spawn(cx, async move |cx| {
            let result = load.await;
            let _ = cx.update(|_, app| {
                let Ok(Some(targets)) = cache.update(app, |cache, _| {
                    cache.complete_load(&completed_key, load_serial, result)
                }) else {
                    return;
                };
                for target in targets {
                    app.notify(target);
                }
            });
        });
        if let Some(entry) = self.entries.get_mut(&key)
            && entry.load_serial == load_serial
        {
            entry._load = Some(task);
        }
    }

    /// Account for decodes that finish after the image has scrolled out of view.
    fn complete_load(
        &mut self,
        key: &DecodeKey,
        load_serial: u64,
        result: DecodeResult,
    ) -> Option<Vec<EntityId>> {
        let entry = self.entries.get_mut(key)?;
        if entry.load_serial != load_serial || entry.image.is_some() {
            return None;
        }
        let decoded_bytes = result
            .as_ref()
            .ok()
            .map(|image| decoded_image_bytes(image))
            .unwrap_or(0);
        entry.image = Some(result);
        entry.decoded_bytes = decoded_bytes;
        entry.unpainted = decoded_bytes > 0;
        let targets = std::mem::take(&mut entry.notify_targets);
        self.budget.add_bytes(decoded_bytes);
        Some(targets)
    }

    pub fn load_blurred(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Arc<RenderImage>> {
        let base = self
            .load(resource, THUMBNAIL_DECODE_CAP, window, cx)?
            .ok()?;
        let key = DecodeKey {
            resource: resource.clone(),
            max_dimension: Some(THUMBNAIL_DECODE_CAP),
        };
        match self.blurred.get(&key) {
            Some(Blurred::Ready(blurred)) => return Some(blurred.clone()),
            Some(Blurred::Pending { .. }) => return None,
            None => {}
        }

        let view = window.current_view();
        let cache = self.weak_self.clone();
        let pending = key.clone();
        let task = window.spawn(cx, async move |cx| {
            let blurred = cx
                .background_executor()
                .spawn(async move { blur_render_image(&base) })
                .await;
            let _ = cx.update(|_, app| {
                let ready = cache.update(app, |cache, _| {
                    // The base may have been evicted during the blur.
                    let Some(blurred) = blurred.filter(|_| cache.entries.contains_key(&pending))
                    else {
                        cache.blurred.remove(&pending);
                        return false;
                    };
                    let blurred = Arc::new(blurred);
                    cache.budget.add_bytes(decoded_image_bytes(&blurred));
                    cache.blurred.insert(pending, Blurred::Ready(blurred));
                    true
                });
                if ready.unwrap_or(false) {
                    app.notify(view);
                }
            });
        });
        self.blurred.insert(key, Blurred::Pending { _task: task });
        None
    }

    /// Atlas textures stay allocated until their last tile is released.
    pub fn clear(&mut self, window: &mut Window, cx: &mut App) -> bool {
        self.release_all(Some(window), cx)
    }

    fn release_all(&mut self, mut window: Option<&mut Window>, cx: &mut App) -> bool {
        let entries = std::mem::take(&mut self.entries);
        let blurred = std::mem::take(&mut self.blurred);
        let released = !entries.is_empty() || !blurred.is_empty();
        self.budget.decoded_bytes = 0;
        for (_, blurred) in blurred {
            if let Blurred::Ready(image) = blurred {
                cx.drop_image(image, window.as_deref_mut());
            }
        }
        for (_, entry) in entries {
            if let Some(Ok(image)) = entry.image {
                cx.drop_image(image, window.as_deref_mut());
            }
        }
        released
    }
}

/// Blur a sprite-sized copy in linear light with premultiplied alpha.
fn blur_render_image(image: &RenderImage) -> Option<RenderImage> {
    const MAX_BLUR_DIMENSION: u32 = 320;
    const BLUR_SIGMA_AT_320_PX: f32 = 14.0;

    let size = image.size(0);
    let (width, height) = (size.width.0 as u32, size.height.0 as u32);
    if width == 0 || height == 0 {
        return None;
    }
    let pixels = image.as_bytes(0)?;
    if width
        .checked_mul(height)?
        .checked_mul(4)
        .is_none_or(|expected| expected as usize != pixels.len())
    {
        return None;
    }
    // Cap fallback images before allocating four floats per pixel.
    let scaled = if width.max(height) > MAX_BLUR_DIMENSION {
        let source = image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(width, height, pixels)?;
        let scale = MAX_BLUR_DIMENSION as f32 / width.max(height) as f32;
        Some(image::imageops::resize(
            &source,
            ((width as f32 * scale).round() as u32).max(1),
            ((height as f32 * scale).round() as u32).max(1),
            image::imageops::FilterType::Triangle,
        ))
    } else {
        None
    };
    let (work_width, work_height, pixels) = if let Some(scaled) = &scaled {
        (scaled.width(), scaled.height(), scaled.as_raw().as_slice())
    } else {
        (width, height, pixels)
    };
    // Premultiplication keeps hidden colors from bleeding into the blurred edge.
    let buffer = image::Rgba32FImage::from_fn(work_width, work_height, |x, y| {
        let index = (y as usize * work_width as usize + x as usize) * 4;
        let alpha = pixels[index + 3] as f32 / 255.0;
        image::Rgba([
            srgb_to_linear(pixels[index]) * alpha,
            srgb_to_linear(pixels[index + 1]) * alpha,
            srgb_to_linear(pixels[index + 2]) * alpha,
            alpha,
        ])
    });
    let sigma = (work_width.max(work_height) as f32 * BLUR_SIGMA_AT_320_PX / 320.0).max(0.8);
    let blurred = image::imageops::blur(&buffer, sigma);
    let output = image::RgbaImage::from_fn(work_width, work_height, |x, y| {
        let pixel = blurred.get_pixel(x, y).0;
        let alpha = pixel[3].clamp(0.0, 1.0);
        let inverse_alpha = if alpha > f32::EPSILON {
            alpha.recip()
        } else {
            0.0
        };
        image::Rgba([
            linear_to_srgb(pixel[0] * inverse_alpha),
            linear_to_srgb(pixel[1] * inverse_alpha),
            linear_to_srgb(pixel[2] * inverse_alpha),
            (alpha * 255.0).round() as u8,
        ])
    });
    Some(RenderImage::new(vec![image::Frame::new(output)]))
}

fn srgb_to_linear(channel: u8) -> f32 {
    let channel = channel as f32 / 255.0;
    if channel <= 0.04045 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(channel: f32) -> u8 {
    let channel = channel.clamp(0.0, 1.0);
    let encoded = if channel <= 0.003_130_8 {
        channel * 12.92
    } else {
        1.055 * channel.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round() as u8
}

/// Gallery, board switcher and lightbox placeholders share the canvas thumbnail tier.
impl ImageCache for DecodedImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<DecodeResult> {
        DecodedImageCache::load(self, resource, THUMBNAIL_DECODE_CAP, window, cx)
    }
}

struct SpriteEntry {
    source: Arc<Image>,
    rendered: Option<Arc<RenderImage>>,
    decoded_bytes: usize,
    last_used: Access,
}

/// In-memory SVG sprites share decoded images by GPUI's content-derived ID.
pub(super) struct CardSpriteCache {
    entries: HashMap<u64, SpriteEntry>,
    budget: Budget,
}

impl Weighted for CardSpriteCache {
    type Key = u64;

    fn budget(&self) -> &Budget {
        &self.budget
    }

    fn begin_frame(&mut self) {
        self.budget.begin_frame();
    }

    fn accesses(&self) -> impl ExactSizeIterator<Item = (&u64, Access)> {
        self.entries
            .iter()
            .map(|(key, entry)| (key, entry.last_used))
    }

    fn release(&mut self, image_id: &u64, window: Option<&mut Window>, cx: &mut App) -> bool {
        let Some(entry) = self.entries.remove(image_id) else {
            return false;
        };
        self.budget.remove_bytes(entry.decoded_bytes);
        entry.source.remove_asset(cx);
        let Some(rendered) = entry.rendered else {
            return false;
        };
        cx.drop_image(rendered, window);
        true
    }
}

impl CardSpriteCache {
    pub fn new(byte_budget: usize, cx: &mut Context<Self>) -> Self {
        cx.on_release(|cache, cx| {
            cache.release_all(None, cx);
        })
        .detach();

        Self {
            entries: HashMap::new(),
            budget: Budget::new(byte_budget, CARD_SPRITE_CACHE_MAX_ITEMS),
        }
    }

    pub fn load(
        &mut self,
        source: Arc<Image>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Arc<RenderImage>> {
        let last_used = Access::Paint(self.budget.tick());
        let entry = self
            .entries
            .entry(source.id())
            .or_insert_with(|| SpriteEntry {
                source: source.clone(),
                rendered: None,
                decoded_bytes: 0,
                last_used,
            });
        entry.last_used = last_used;
        if let Some(rendered) = &entry.rendered {
            return Some(rendered.clone());
        }

        let rendered = source.use_render_image(window, cx)?;
        entry.decoded_bytes = decoded_image_bytes(&rendered);
        entry.rendered = Some(rendered.clone());
        self.budget.add_bytes(entry.decoded_bytes);
        Some(rendered)
    }

    pub fn ready(&mut self, source: &Image) -> Option<Arc<RenderImage>> {
        let image_id = source.id();
        let entry = self.entries.get_mut(&image_id)?;
        entry.last_used = Access::Paint(self.budget.tick());
        entry.rendered.clone()
    }

    pub fn clear(&mut self, window: &mut Window, cx: &mut App) -> bool {
        self.release_all(Some(window), cx)
    }

    fn release_all(&mut self, mut window: Option<&mut Window>, cx: &mut App) -> bool {
        let entries = std::mem::take(&mut self.entries);
        let released = !entries.is_empty();
        self.budget.decoded_bytes = 0;
        for (_, entry) in entries {
            entry.source.remove_asset(cx);
            if let Some(rendered) = entry.rendered {
                cx.drop_image(rendered, window.as_deref_mut());
            }
        }
        released
    }
}

fn decoded_image_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .filter_map(|frame_index| image.as_bytes(frame_index))
        .map(<[u8]>::len)
        .fold(0, usize::saturating_add)
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use super::prefers_direct_imageio;
    use super::{
        Access, Budget, DecodeKey, Weighted, blur_render_image, decoded_image_bytes,
        downscale_to_fit, load_capped,
    };
    use gpui::{App, RenderImage, Resource, TestAppContext, Window};
    use std::collections::HashMap;
    use std::sync::Arc;

    #[gpui::test]
    fn file_loader_preserves_capped_decodes_and_read_errors(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("image.png");
        image::RgbaImage::from_pixel(24, 12, image::Rgba([255, 0, 0, 255]))
            .save(&path)
            .expect("write png");
        let image = cx.update(|cx| {
            smol::block_on(load_capped(
                DecodeKey {
                    resource: Resource::Path(path.clone().into()),
                    max_dimension: Some(16),
                },
                cx,
            ))
            .expect("decode png on blocking pool")
        });
        assert_eq!(
            image.size(0),
            gpui::size(gpui::DevicePixels(16), gpui::DevicePixels(8))
        );
        assert_eq!(
            &image.as_bytes(0).expect("decoded pixels")[..4],
            &[0, 0, 255, 255]
        );

        let missing = cx.update(|cx| {
            smol::block_on(load_capped(
                DecodeKey {
                    resource: Resource::Path(directory.path().join("missing.png").into()),
                    max_dimension: None,
                },
                cx,
            ))
        });
        assert!(missing.is_err());
    }

    struct MockCache {
        entries: HashMap<u32, (usize, Access)>,
        budget: Budget,
        released: Vec<u32>,
    }

    impl MockCache {
        fn record_use(&mut self, key: u32) {
            self.entries.get_mut(&key).unwrap().1 = Access::Paint(self.budget.tick());
        }

        fn insert(&mut self, key: u32, bytes: usize) {
            let last_used = Access::Prefetch(self.budget.tick());
            self.entries.insert(key, (bytes, last_used));
            self.budget.add_bytes(bytes);
        }
    }

    impl Weighted for MockCache {
        type Key = u32;

        fn budget(&self) -> &Budget {
            &self.budget
        }

        fn begin_frame(&mut self) {
            self.budget.begin_frame();
        }

        fn accesses(&self) -> impl ExactSizeIterator<Item = (&u32, Access)> {
            self.entries.iter().map(|(key, entry)| (key, entry.1))
        }

        fn release(&mut self, key: &u32, _: Option<&mut Window>, _: &mut App) -> bool {
            let (bytes, _) = self.entries.remove(key).expect("released key exists");
            self.budget.remove_bytes(bytes);
            self.released.push(*key);
            true
        }
    }

    #[gpui::test]
    fn finishing_a_frame_evicts_only_what_it_did_not_paint_oldest_first(cx: &mut TestAppContext) {
        let mut cache = MockCache {
            entries: HashMap::new(),
            budget: Budget::new(100, usize::MAX),
            released: Vec::new(),
        };
        for key in 1..=4 {
            cache.insert(key, 40);
        }

        cache.begin_frame();
        cache.record_use(4);
        cache.record_use(3);
        assert!(cx.update(|cx| cache.finish_frame(None, cx)));
        assert_eq!(cache.released, [1, 2]);
        assert_eq!(cache.budget.decoded_bytes, 80);

        // Entries below the budget survive even when skipped.
        cache.begin_frame();
        cache.record_use(3);
        assert!(!cx.update(|cx| cache.finish_frame(None, cx)));
        assert_eq!(cache.entries.len(), 2);

        // Visible entries can exceed the budget.
        cache.insert(5, 40);
        cache.begin_frame();
        for key in [3, 4, 5] {
            cache.record_use(key);
        }
        assert!(!cx.update(|cx| cache.finish_frame(None, cx)));
        assert_eq!(cache.entries.len(), 3);
    }

    #[gpui::test]
    fn only_paint_protects_a_prefetch_and_only_for_one_frame(cx: &mut TestAppContext) {
        let mut cache = MockCache {
            entries: HashMap::new(),
            budget: Budget::new(usize::MAX, 1),
            released: Vec::new(),
        };
        cache.begin_frame();
        cache.insert(1, 10);
        cache.record_use(1);
        cache.record_use(1);
        cache.insert(2, 10);
        assert!(cx.update(|cx| cache.finish_frame(None, cx)));
        assert_eq!(cache.released, [2], "a newer prefetch is still evictable");

        cache.begin_frame();
        cache.insert(3, 10);
        cache.record_use(3);
        assert!(cx.update(|cx| cache.finish_frame(None, cx)));
        assert_eq!(
            cache.released,
            [2, 1],
            "the previous paint is no longer protected"
        );
    }

    #[test]
    fn oversized_decodes_shrink_to_the_cap_and_small_ones_pass_through() {
        let large = Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(4000, 1000),
        )]));
        let capped = downscale_to_fit(large, 2048);
        let size = capped.size(0);
        assert_eq!((size.width.0, size.height.0), (2048, 512));

        let small = Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(720, 480),
        )]));
        let untouched = downscale_to_fit(small.clone(), 2048);
        assert_eq!(untouched.id, small.id);

        let delay = image::Delay::from_numer_denom_ms(80, 1);
        let frame = image::Frame::from_parts(image::RgbaImage::new(4000, 1000), 0, 0, delay);
        let animated = Arc::new(RenderImage::new(vec![frame.clone(), frame]));
        let capped = downscale_to_fit(animated.clone(), 2048);
        assert_ne!(capped.id, animated.id);
        assert_eq!(capped.frame_count(), 2);
        assert_eq!(
            (capped.size(1).width.0, capped.size(1).height.0),
            (2048, 512)
        );
        assert_eq!(capped.delay(1).numer_denom_ms(), delay.numer_denom_ms());
    }

    #[test]
    fn decoded_size_includes_every_animation_frame() {
        let frame = image::Frame::new(image::RgbaImage::new(12, 7));
        let image = RenderImage::new(vec![frame.clone(), frame]);

        assert_eq!(decoded_image_bytes(&image), 12 * 7 * 4 * 2);
    }

    #[test]
    fn gaussian_blur_preserves_dimensions_and_ignores_color_under_transparency() {
        let mut pixels = image::RgbaImage::new(48, 24);
        for (x, _, pixel) in pixels.enumerate_pixels_mut() {
            *pixel = if x < 24 {
                image::Rgba([180, 180, 180, 255])
            } else {
                // Hidden red in BGRA order must not tint the blurred edge.
                image::Rgba([0, 0, 255, 0])
            };
        }
        let source = RenderImage::new(vec![image::Frame::new(pixels)]);
        let blurred = blur_render_image(&source).expect("blurred stand-in");

        let size = blurred.size(0);
        assert_eq!((size.width.0, size.height.0), (48, 24));
        for pixel in blurred.as_bytes(0).expect("frame").as_chunks::<4>().0 {
            if pixel[3] > 8 {
                assert!((pixel[0] as i16 - pixel[1] as i16).abs() <= 1);
                assert!((pixel[1] as i16 - pixel[2] as i16).abs() <= 1);
            }
        }
    }

    #[test]
    fn gaussian_blur_bounds_oversized_fallback_inputs_before_convolution() {
        let source = RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(1280, 640))]);
        let blurred = blur_render_image(&source).expect("blurred stand-in");

        assert_eq!(
            (blurred.size(0).width.0, blurred.size(0).height.0),
            (320, 160)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn imageio_downsample_threshold_excludes_small_and_animated_sources() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let oversized = directory.path().join("oversized.png");
        image::RgbaImage::new(5000, 10)
            .save(&oversized)
            .expect("oversized png");
        let near_cap = directory.path().join("near-cap.png");
        image::RgbaImage::new(4000, 10)
            .save(&near_cap)
            .expect("near-cap png");

        assert!(prefers_direct_imageio(&oversized, Some(2048)));
        assert!(!prefers_direct_imageio(&near_cap, Some(2048)));
        assert!(!prefers_direct_imageio(
            &directory.path().join("animated.gif"),
            Some(2048)
        ));
        assert!(!prefers_direct_imageio(
            &directory.path().join("vector.svg"),
            Some(2048)
        ));
        assert!(prefers_direct_imageio(
            &directory.path().join("photo.heic"),
            None
        ));
    }
}
