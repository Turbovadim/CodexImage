//! Removes repeating pixel artifacts from generated images. Codex keeps the
//! originals; the app uses corrected copies for display and edits when enabled.

mod rounding;

use anyhow::{Context, Result, bail};
use image::{ColorType, DynamicImage, ImageBuffer, ImageFormat, Rgba, RgbaImage};
use std::borrow::Cow;
use std::env;
use std::f64::consts::{PI, TAU};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

const STRENGTH_ENV: &str = "CODEXIMAGE_REINGEST_CONDITIONING";
const MIN_SIGNAL_RMS: f64 = 0.12;
const MAX_SIGNAL_RMS: f64 = 2.0;
/// Independent tile groups must agree to distinguish a pattern from random detail.
const MIN_PATTERN_CORRELATION: f64 = 0.5;
const REGIONS_PER_AXIS: usize = 8;
/// Fraction of regional power that must survive averaging. A line crossing
/// one row of eight equal regions carries at most 1/8 into the average.
const MIN_COHERENCE: f64 = 1.0 / 3.0;
// Local peaks can exceed the image-wide RMS by several times.
const MAX_PHASE_CORRECTION: f64 = 8.0;
/// The dominant period is 2 pixels. Weaker components repeat every 4 or 8 pixels.
const PERIOD: usize = 8;
/// Tile edge length in pixels.
const TILE: usize = 16;
const MAX_GAIN: f64 = 3.0;
/// Reject strong edges that could be mistaken for a repeating pattern.
const MAX_RESIDUAL: f64 = 32.0;

type PhasePattern = [[[f64; 3]; PERIOD]; PERIOD];
type PhaseCounts = [[u32; PERIOD]; PERIOD];
type Rgba16Image = ImageBuffer<Rgba<u16>, Vec<u16>>;

pub(crate) fn enabled() -> bool {
    conditioning_strength(env::var(STRENGTH_ENV).ok().as_deref()) > 0.0
}

/// Write corrected 16-bit PNGs to `directory` and return their paths.
/// Keep original paths for clean, unsupported, or unreadable inputs.
pub fn prepare_source_images(sources: &[PathBuf], directory: &Path) -> Vec<PathBuf> {
    let strength = conditioning_strength(env::var(STRENGTH_ENV).ok().as_deref());
    if strength == 0.0 || sources.is_empty() || fs::create_dir_all(directory).is_err() {
        return sources.to_vec();
    }

    sources
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let destination = directory.join(format!("source-{}.png", index + 1));
            match condition_source(source, &destination, strength) {
                Ok(true) => destination,
                Ok(false) | Err(_) => source.clone(),
            }
        })
        .collect()
}

fn conditioning_strength(value: Option<&str>) -> f64 {
    match value.map(str::trim) {
        Some("") | None => 1.0,
        Some(value) if matches!(value.to_ascii_lowercase().as_str(), "off" | "false") => 0.0,
        Some(value) => value
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .map_or(1.0, |value| value.clamp(0.0, 1.0)),
    }
}

fn condition_source(source: &Path, destination: &Path, strength: f64) -> Result<bool> {
    // Skip 16-bit conditioned images without decoding them.
    if strength == 0.0 || !is_eight_bit(source) {
        return Ok(false);
    }
    let decoded = decode_source(source)?;
    let Some(conditioned) = conditioned_image(&decoded, strength) else {
        return Ok(false);
    };
    save_png(&conditioned, destination)?;
    Ok(true)
}

/// Return true only when the detector triggers and a conditioned PNG is written.
pub(crate) fn condition_generated_image(source: &Path, destination: &Path) -> Result<bool> {
    condition_source(
        source,
        destination,
        conditioning_strength(env::var(STRENGTH_ENV).ok().as_deref()),
    )
}

/// Write a PNG for reuse within the same run, converting clean sources losslessly.
pub fn condition_image_for_reingestion(source: &Path, destination: &Path) -> Result<bool> {
    let decoded = decode_source(source)?;
    let strength = conditioning_strength(env::var(STRENGTH_ENV).ok().as_deref());
    let conditioned = conditioned_image(&decoded, strength);
    let applied = conditioned.is_some();
    save_png(conditioned.as_ref().unwrap_or(&decoded), destination)?;
    Ok(applied)
}

/// Handle `--condition-image <source> <destination>` in either binary.
/// Return `false` for unrelated invocations.
pub fn run_condition_image_cli(mut arguments: impl Iterator<Item = OsString>) -> Result<bool> {
    if arguments.next().as_deref() != Some(OsStr::new("--condition-image")) {
        return Ok(false);
    }
    let source = PathBuf::from(arguments.next().context("missing source image path")?);
    let destination = PathBuf::from(arguments.next().context("missing output image path")?);
    if arguments.next().is_some() {
        bail!("--condition-image accepts exactly a source and output path");
    }
    let applied = condition_image_for_reingestion(&source, &destination)?;
    println!("{}", if applied { "conditioned" } else { "unchanged" });
    Ok(true)
}

/// Treat unreadable headers as 8-bit so the decoder reports the underlying error.
fn is_eight_bit(source: &Path) -> bool {
    use image::ImageDecoder;
    image::ImageReader::open(source)
        .ok()
        .and_then(|reader| reader.with_guessed_format().ok())
        .and_then(|reader| reader.into_decoder().ok())
        .is_none_or(|decoder| is_eight_bit_color(decoder.color_type()))
}

fn is_eight_bit_color(color: ColorType) -> bool {
    matches!(
        color,
        ColorType::L8 | ColorType::La8 | ColorType::Rgb8 | ColorType::Rgba8
    )
}

fn decode_source(source: &Path) -> Result<DynamicImage> {
    image::ImageReader::open(source)
        .with_context(|| format!("failed to open reingestion source {}", source.display()))?
        .with_guessed_format()?
        .decode()
        .with_context(|| format!("failed to decode reingestion source {}", source.display()))
}

fn conditioned_image(decoded: &DynamicImage, strength: f64) -> Option<DynamicImage> {
    if strength == 0.0 || !is_eight_bit_color(decoded.color()) {
        return None;
    }

    // Borrow RGBA8 pixels to avoid copying clean images.
    let image = match decoded {
        DynamicImage::ImageRgba8(image) => Cow::Borrowed(image),
        _ => Cow::Owned(decoded.to_rgba8()),
    };
    let artifact = detect_phase_artifact(&image)?;
    Some(DynamicImage::ImageRgba16(subtract_phase_artifact(
        &image, &artifact, strength,
    )))
}

fn save_png(image: &DynamicImage, destination: &Path) -> Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    image
        .save_with_format(destination, ImageFormat::Png)
        .with_context(|| {
            format!(
                "failed to write conditioned reingestion source {}",
                destination.display()
            )
        })
}

/// Local strength varies with detail. A uniform correction would introduce
/// an inverse pattern in flat areas.
struct PhaseArtifact {
    pattern: PatternParts,
    gains: GainField,
}

#[derive(Default)]
struct PatternParts {
    detail: PatternBand,
    /// The four-pixel component can vary independently of local detail.
    period_four: PatternBand,
}

#[derive(Default)]
struct PatternBand {
    /// High-pass response used to measure local strength.
    measured: PhasePattern,
    /// Pixel correction after undoing the high-pass attenuation.
    scaled: PhasePattern,
}

impl PatternParts {
    /// Separate frequency bands and compensate for attenuation by the 3x3 high-pass filter.
    fn split(fold: &PhasePattern, regions: &[PhasePattern]) -> Self {
        let mut parts = Self::default();
        let circle: [_; PERIOD] =
            std::array::from_fn(|i| (TAU * i as f64 / PERIOD as f64).sin_cos());
        let cells = || (0..PERIOD).flat_map(|y| (0..PERIOD).map(move |x| (x, y)));
        let scale = 1.0 / (PERIOD * PERIOD) as f64;
        for frequency in cells().skip(1) {
            let wave_at = |x, y| circle[(frequency.0 * x + frequency.1 * y) % PERIOD];
            let project = |pattern: &PhasePattern| {
                let (mut real, mut imaginary) = ([0.0; 3], [0.0; 3]);
                for (x, y) in cells() {
                    let (sin, cos) = wave_at(x, y);
                    for (channel, value) in pattern[y][x].iter().enumerate() {
                        real[channel] += value * cos;
                        imaginary[channel] -= value * sin;
                    }
                }
                (real, imaginary)
            };
            // Check each frequency and color separately before undoing the
            // blur. At an eight-pixel period that can amplify noise by 6.8x.
            let (mut real, mut imaginary) = project(fold);
            let mut power = [0.0; 3];
            for (re, im) in regions.iter().map(project) {
                for c in 0..3 {
                    power[c] += re[c] * re[c] + im[c] * im[c];
                }
            }
            for c in 0..3 {
                let signal = real[c] * real[c] + imaginary[c] * imaginary[c];
                if signal <= MIN_COHERENCE * power[c] / regions.len() as f64 {
                    real[c] = 0.0;
                    imaginary[c] = 0.0;
                }
            }
            let blurred = |index: usize| (PI * index as f64 / PERIOD as f64).cos().powi(2);
            let passed = 1.0 - blurred(frequency.0) * blurred(frequency.1);
            let repeats_every = |period: usize| {
                frequency.0 % (PERIOD / period) == 0 && frequency.1 % (PERIOD / period) == 0
            };
            let band = if repeats_every(4) && !repeats_every(2) {
                &mut parts.period_four
            } else {
                &mut parts.detail
            };
            for (x, y) in cells() {
                let (sin, cos) = wave_at(x, y);
                for channel in 0..3 {
                    let wave = (real[channel] * cos - imaginary[channel] * sin) * scale;
                    band.measured[y][x][channel] += wave;
                    band.scaled[y][x][channel] += wave / passed;
                }
            }
        }
        parts
    }
}

/// A multiplier for each frequency band per `TILE`, bilinearly interpolated
/// between tile centers. Detail comes first, then the four-pixel component.
struct GainField {
    columns: usize,
    rows: usize,
    gains: Vec<[f64; 2]>,
}

impl GainField {
    fn estimate(tiles: &[PhaseSums], columns: usize, rows: usize, pattern: &PatternParts) -> Self {
        let bands = [&pattern.detail.measured, &pattern.period_four.measured];
        let energies = bands.map(|band| dot(band, band));
        let estimate = |local: PhasePattern| {
            [0, 1].map(|band| {
                if energies[band] > f64::EPSILON {
                    (dot(&local, bands[band]) / energies[band]).clamp(0.0, MAX_GAIN)
                } else {
                    0.0
                }
            })
        };
        let estimates: Vec<_> = tiles
            .iter()
            .map(|tile| tile.pattern().map(estimate))
            .collect();
        let gains = (0..columns * rows)
            .map(|index| {
                let (row, column) = (index / columns, index % columns);
                // A single high-contrast line can dominate an average across
                // the neighborhood. Use the median of the usable tile fits.
                let mut samples = [[0.0; 5 * 5]; 2];
                let mut count = 0;
                // Only immediate neighbors may fill in a missing estimate.
                let radius = if estimates[index].is_some() { 2 } else { 1 };
                let xs = column.saturating_sub(radius)..(column + radius + 1).min(columns);
                for y in row.saturating_sub(radius)..(row + radius + 1).min(rows) {
                    let line = &estimates[y * columns..][xs.clone()];
                    for gain in line.iter().flatten() {
                        samples[0][count] = gain[0];
                        samples[1][count] = gain[1];
                        count += 1;
                    }
                }
                if count == 0 {
                    return [0.0; 2];
                }
                samples.map(|mut band| {
                    band[..count].sort_unstable_by(f64::total_cmp);
                    band[(count - 1) / 2]
                })
            })
            .collect();
        Self {
            columns,
            rows,
            gains,
        }
    }

    fn at(&self, x: u32, y: u32) -> [f64; 2] {
        let (column, column_weight) = tile_position(x, self.columns);
        let (row, row_weight) = tile_position(y, self.rows);
        let next_column = (column + 1).min(self.columns - 1);
        let next_row = (row + 1).min(self.rows - 1);
        [0, 1].map(|band| {
            let along_row = |row: usize| {
                let gains = &self.gains[row * self.columns..];
                gains[column][band]
                    + (gains[next_column][band] - gains[column][band]) * column_weight
            };
            let top = along_row(row);
            top + (along_row(next_row) - top) * row_weight
        })
    }
}

fn tile_position(pixel: u32, tiles: usize) -> (usize, f64) {
    let position = ((f64::from(pixel) + 0.5) / TILE as f64 - 0.5).clamp(0.0, (tiles - 1) as f64);
    (position as usize, position.fract())
}

#[derive(Clone, Default)]
struct PhaseSums {
    sums: PhasePattern,
    counts: PhaseCounts,
}

impl PhaseSums {
    fn add(&mut self, other: &Self) {
        for (sum, other_sum) in self
            .sums
            .iter_mut()
            .flatten()
            .flatten()
            .zip(other.sums.iter().flatten().flatten())
        {
            *sum += other_sum;
        }
        for (count, other_count) in self
            .counts
            .iter_mut()
            .flatten()
            .zip(other.counts.iter().flatten())
        {
            *count += other_count;
        }
    }

    /// Per-phase means with each channel's average removed, or `None` when a
    /// phase has no samples.
    fn pattern(&self) -> Option<PhasePattern> {
        if self.counts.iter().flatten().any(|count| *count == 0) {
            return None;
        }
        let mut pattern = self.sums;
        for (phase, count) in pattern
            .iter_mut()
            .flatten()
            .zip(self.counts.iter().flatten())
        {
            *phase = phase.map(|sum| sum / f64::from(*count));
        }
        for channel in 0..3 {
            let mean = pattern
                .iter()
                .flatten()
                .map(|phase| phase[channel])
                .sum::<f64>()
                / (PERIOD * PERIOD) as f64;
            for phase in pattern.iter_mut().flatten() {
                phase[channel] -= mean;
            }
        }
        Some(pattern)
    }
}

fn dot(left: &PhasePattern, right: &PhasePattern) -> f64 {
    left.iter()
        .flatten()
        .flatten()
        .zip(right.iter().flatten().flatten())
        .map(|(left, right)| left * right)
        .sum()
}

fn patterns_agree(first: &PhasePattern, second: &PhasePattern) -> bool {
    let energy = dot(first, first) * dot(second, second);
    energy > f64::EPSILON && dot(first, second) / energy.sqrt() >= MIN_PATTERN_CORRELATION
}

/// The high-pass pattern must agree across independent tile groups
/// and fall within the expected range of amplitudes.
fn detect_phase_artifact(image: &RgbaImage) -> Option<PhaseArtifact> {
    let initial = estimate_phase_artifact(image, None)?;
    // The pattern pushes some real edges across the rejection threshold on
    // one pixel phase more than another, biasing the first estimate. Refit
    // from the original pixels with an edge mask that accounts for it.
    estimate_phase_artifact(image, Some(&initial))
}

fn estimate_phase_artifact(
    image: &RgbaImage,
    edge_reference: Option<&PhaseArtifact>,
) -> Option<PhaseArtifact> {
    let (width, height) = (image.width() as usize, image.height() as usize);
    if width < 8 || height < 8 {
        return None;
    }

    let columns = width.div_ceil(TILE);
    let rows = height.div_ceil(TILE);
    let mut tiles = vec![PhaseSums::default(); columns * rows];
    let stride = width * 4;
    let raw = image.as_raw();
    for y in 1..height - 1 {
        let [above, row, below] = [y - 1, y, y + 1].map(|y| &raw[y * stride..][..stride]);
        let tile_row = &mut tiles[y / TILE * columns..][..columns];
        for x in 1..width - 1 {
            // Hidden RGB and alpha edges are not evidence of a visible pattern.
            if [above, row, below]
                .iter()
                .any(|row| (x - 1..=x + 1).any(|x| row[x * 4 + 3] != 255))
            {
                continue;
            }
            let tile = &mut tile_row[x / TILE];
            let (phase_y, phase_x) = (y % PERIOD, x % PERIOD);
            let residual = [0, 1, 2].map(|channel| {
                let at = |row: &[u8], x: usize| u32::from(row[x * 4 + channel]);
                let blurred = at(above, x - 1)
                    + 2 * at(above, x)
                    + at(above, x + 1)
                    + 2 * at(row, x - 1)
                    + 4 * at(row, x)
                    + 2 * at(row, x + 1)
                    + at(below, x - 1)
                    + 2 * at(below, x)
                    + at(below, x + 1);
                f64::from(at(row, x)) - f64::from(blurred) / 16.0
            });
            let fitted = edge_reference.map_or([0.0; 3], |artifact| {
                let [detail_gain, four_gain] = artifact.gains.at(x as u32, y as u32);
                [0, 1, 2].map(|channel| {
                    artifact.pattern.detail.measured[phase_y][phase_x][channel] * detail_gain
                        + artifact.pattern.period_four.measured[phase_y][phase_x][channel]
                            * four_gain
                })
            });
            if residual
                .iter()
                .zip(fitted)
                .any(|(value, fitted)| (value - fitted).abs() > MAX_RESIDUAL)
            {
                continue;
            }
            for (sum, value) in tile.sums[phase_y][phase_x].iter_mut().zip(residual) {
                *sum += value;
            }
            tile.counts[phase_y][phase_x] += 1;
        }
    }

    let pattern = estimate_pattern(&tiles, columns, rows)?;
    let gains = GainField::estimate(&tiles, columns, rows, &pattern);
    Some(PhaseArtifact { pattern, gains })
}

fn estimate_pattern(tiles: &[PhaseSums], columns: usize, rows: usize) -> Option<PatternParts> {
    let mut groups = [PhaseSums::default(), PhaseSums::default()];
    for (index, tile) in tiles.iter().enumerate() {
        groups[(index / columns + index % columns) % 2].add(tile);
    }
    let (first, second) = (groups[0].pattern()?, groups[1].pattern()?);
    if !patterns_agree(&first, &second) {
        return None;
    }
    let [mut total, other] = groups;
    total.add(&other);
    let fold = total.pattern()?;
    let rms = |energy: f64| (energy / (PERIOD * PERIOD * 3) as f64).sqrt();
    if !(MIN_SIGNAL_RMS..=MAX_SIGNAL_RMS).contains(&rms(dot(&fold, &fold))) {
        return None;
    }

    // Both alternating tile groups can see the same long edge. Contiguous
    // regions give an independent check on how widely each wave repeats.
    let mut regions = vec![PhaseSums::default(); REGIONS_PER_AXIS * REGIONS_PER_AXIS];
    for (index, tile) in tiles.iter().enumerate() {
        let x = index % columns * REGIONS_PER_AXIS / columns;
        let y = index / columns * REGIONS_PER_AXIS / rows;
        regions[y * REGIONS_PER_AXIS + x].add(tile);
    }
    let regions: Vec<_> = regions.iter().filter_map(PhaseSums::pattern).collect();
    if regions.len() < 2 {
        return None;
    }
    let pattern = PatternParts::split(&fold, &regions);
    let detail = &pattern.detail.measured;
    let four = &pattern.period_four.measured;
    let retained = rms(dot(detail, detail) + dot(four, four));
    (retained >= MIN_SIGNAL_RMS).then_some(pattern)
}

/// Interpolation can carry a neighbor's correction into flat color or a
/// smooth ramp. Check the second differences at half-periods of the waves
/// we remove, stopping as soon as the local contrast supports the change.
fn limit_correction(image: &RgbaImage, x: u32, y: u32, channel: usize, correction: f64) -> f64 {
    let value = f64::from(image.get_pixel(x, y)[channel]);
    // Keep clipped highlights and shadows intact in each channel.
    let limit = MAX_PHASE_CORRECTION.min(value).min(255.0 - value);
    let correction = correction.clamp(-limit, limit);
    let sample = |x, y| {
        let pixel = image.get_pixel(x, y);
        if pixel[3] == 255 {
            f64::from(pixel[channel])
        } else {
            value
        }
    };
    let mut contrast = 0.0_f64;
    for d in [1, 2, 4] {
        let horizontal = sample(x.saturating_sub(d), y) + sample((x + d).min(image.width() - 1), y);
        let vertical = sample(x, y.saturating_sub(d)) + sample(x, (y + d).min(image.height() - 1));
        contrast = contrast
            .max((2.0 * value - horizontal).abs())
            .max((2.0 * value - vertical).abs());
        if contrast >= correction.abs() {
            return correction;
        }
    }
    correction.clamp(-contrast, contrast)
}

fn subtract_phase_artifact(
    image: &RgbaImage,
    artifact: &PhaseArtifact,
    strength: f64,
) -> Rgba16Image {
    let mut output = Rgba16Image::from_fn(image.width(), image.height(), |x, y| {
        let source = image.get_pixel(x, y).0;
        if source[3] != 255 {
            return Rgba(source.map(|value| u16::from(value) * 257));
        }
        let (phase_y, phase_x) = (y as usize % PERIOD, x as usize % PERIOD);
        let scaled = artifact.pattern.detail.scaled[phase_y][phase_x];
        let period_four = artifact.pattern.period_four.scaled[phase_y][phase_x];
        let [gain, period_four_gain] = artifact.gains.at(x, y);
        let correct = |channel: usize| {
            let value = f64::from(source[channel]);
            let change = scaled[channel] * gain + period_four[channel] * period_four_gain;
            let correction = limit_correction(image, x, y, channel, change);
            ((value - correction * strength) * 257.0).round() as u16
        };
        Rgba([
            correct(0),
            correct(1),
            correct(2),
            u16::from(source[3]) * 257,
        ])
    });
    if strength == 1.0 {
        rounding::balance(&mut output);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::{
        condition_image_for_reingestion, condition_source, conditioning_strength,
        detect_phase_artifact, subtract_phase_artifact,
    };
    use image::{DynamicImage, Rgba, RgbaImage};
    use tempfile::TempDir;

    #[test]
    fn strength_defaults_to_on_and_can_be_disabled_or_reduced() {
        assert_eq!(conditioning_strength(None), 1.0);
        assert_eq!(conditioning_strength(Some("off")), 0.0);
        assert_eq!(conditioning_strength(Some("false")), 0.0);
        assert_eq!(conditioning_strength(Some("0")), 0.0);
        assert_eq!(conditioning_strength(Some("0.35")), 0.35);
        assert_eq!(conditioning_strength(Some("2")), 1.0);
        assert_eq!(conditioning_strength(Some("invalid")), 1.0);
        for value in ["NaN", "inf", "-inf"] {
            assert_eq!(conditioning_strength(Some(value)), 1.0);
        }
    }

    #[test]
    fn phase_estimator_ignores_a_uniform_image() {
        let image = RgbaImage::from_pixel(32, 32, Rgba([80, 120, 160, 255]));
        assert!(detect_phase_artifact(&image).is_none());
    }

    #[test]
    fn hard_edges_are_not_mistaken_for_the_pattern() {
        let image = RgbaImage::from_fn(256, 256, |x, _| {
            let value = if (x / 37) % 2 == 0 { 30 } else { 220 };
            Rgba([value, value, value, 255])
        });
        assert!(detect_phase_artifact(&image).is_none());
    }

    #[test]
    fn a_single_line_is_not_a_repeating_grid() {
        // A thin line below the edge cutoff crosses both alternating tile groups.
        let image = RgbaImage::from_fn(256, 256, |_, y| {
            let value = if y == 85 { 168 } else { 120 };
            Rgba([value, value, value, 255])
        });
        assert!(detect_phase_artifact(&image).is_none());
    }

    #[test]
    fn a_real_grid_in_one_channel_does_not_authorize_removing_a_line_in_another() {
        let image = RgbaImage::from_fn(256, 256, |_, y| {
            let red = if y % 2 == 0 { 127 } else { 129 };
            let green = if y == 85 { 168 } else { 120 };
            Rgba([red, green, 96, 255])
        });
        let artifact = detect_phase_artifact(&image).unwrap();
        let output = subtract_phase_artifact(&image, &artifact, 1.0);
        for (x, y, pixel) in output.enumerate_pixels() {
            assert_eq!(pixel[0], 128 * 257);
            assert_eq!(pixel[1], u16::from(image.get_pixel(x, y)[1]) * 257);
        }
    }

    #[test]
    fn neighboring_texture_does_not_print_a_grid_on_flat_colors_or_ramps() {
        let image = RgbaImage::from_fn(256, 128, |x, y| {
            if (112..144).contains(&x) {
                Rgba([0, 255, y as u8 + 50, 255])
            } else {
                let value = if y % 2 == 0 { 126 } else { 130 };
                Rgba([value, value, value, 255])
            }
        });
        let artifact = detect_phase_artifact(&image).unwrap();
        let output = subtract_phase_artifact(&image, &artifact, 1.0);
        for y in 4..124 {
            for x in 116..140 {
                let original = image.get_pixel(x, y).0.map(|v| u16::from(v) * 257);
                assert_eq!(output.get_pixel(x, y).0, original);
            }
        }
    }

    fn noise_image(size: u32) -> RgbaImage {
        let mut state = 1337_u32;
        RgbaImage::from_fn(size, size, |_, _| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let value = (112 + state % 33) as u8;
            Rgba([value, value, value, 255])
        })
    }

    #[test]
    fn nonrepeating_detail_is_not_mistaken_for_a_pattern() {
        for size in [32, 64, 128, 256] {
            assert!(
                detect_phase_artifact(&noise_image(size)).is_none(),
                "random detail at {size}x{size}"
            );
        }
    }

    #[test]
    fn conditioning_removes_two_four_and_eight_pixel_patterns() {
        for (period, (dx, dy)) in [2, 4, 8]
            .into_iter()
            .flat_map(|period| [(1, 0), (0, 1), (1, 1)].map(|direction| (period, direction)))
        {
            let image = RgbaImage::from_fn(97, 83, |x, y| {
                let offset = if ((dx * x + dy * y + 3) % period) < period / 2 {
                    1
                } else {
                    -1
                };
                Rgba([
                    (64 + x as i16 + offset) as u8,
                    (80 + y as i16 - offset) as u8,
                    128,
                    255,
                ])
            });
            let artifact = detect_phase_artifact(&image).expect("repeating pattern");
            for strength in [0.5, 1.0] {
                let conditioned = subtract_phase_artifact(&image, &artifact, strength);
                for (x, y, pixel) in conditioned.enumerate_pixels() {
                    let clean = [64.0 + f64::from(x), 80.0 + f64::from(y), 128.0];
                    for channel in 0..3 {
                        let source = f64::from(image.get_pixel(x, y)[channel]);
                        let expected = source + (clean[channel] - source) * strength;
                        let error = (f64::from(pixel[channel]) / 257.0 - expected).abs();
                        assert!(
                            error < 0.02,
                            "period={period} direction={dx},{dy} x={x} y={y} error={error}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn four_pixel_strength_is_measured_independently() {
        let image = RgbaImage::from_fn(512, 64, |x, _| {
            let detail = if x < 128 { 2 } else { 1 } * if x % 2 == 0 { 1 } else { -1 };
            let four = if x < 256 {
                [1, 0, -1, 0][x as usize % 4]
            } else {
                0
            };
            let value = (128_i16 + detail + four) as u8;
            Rgba([value, value, value, 255])
        });
        let artifact = detect_phase_artifact(&image).expect("repeating pattern");
        let conditioned = subtract_phase_artifact(&image, &artifact, 1.0);
        for (x, _, pixel) in conditioned.enumerate_pixels() {
            if !(104..152).contains(&x) && !(232..280).contains(&x) {
                let error = (f64::from(pixel[0]) / 257.0 - 128.0).abs();
                assert!(error < 0.05, "x={x} error={error}");
            }
        }
    }

    #[test]
    fn local_pattern_peaks_are_not_clipped_to_the_old_correction_limit() {
        let image = RgbaImage::from_fn(512, 128, |x, y| {
            let amplitude = if x < 128 { 4 } else { 1 };
            let offset = if (x + y) % 2 == 0 {
                amplitude
            } else {
                -amplitude
            };
            let value = (128_i16 + offset) as u8;
            Rgba([value, value, value, 255])
        });
        let artifact = detect_phase_artifact(&image).expect("repeating pattern");
        let conditioned = subtract_phase_artifact(&image, &artifact, 1.0);
        for (x, _, pixel) in conditioned.enumerate_pixels() {
            if !(104..152).contains(&x) {
                let error = (f64::from(pixel[0]) / 257.0 - 128.0).abs();
                assert!(error < 0.1, "x={x} error={error}");
            }
        }
    }

    #[test]
    fn hidden_rgb_cannot_trigger_conditioning() {
        let image = RgbaImage::from_fn(128, 128, |x, _| {
            if x < 64 {
                let value = 128 + (x % 2) as u8;
                Rgba([value, value, value, 0])
            } else {
                Rgba([128, 128, 128, 255])
            }
        });
        assert!(detect_phase_artifact(&image).is_none());
    }

    #[test]
    fn correction_preserves_transparent_and_translucent_pixels() {
        let image = RgbaImage::from_fn(128, 128, |x, _| {
            let value = if x % 2 == 0 { 129 } else { 127 };
            let alpha = if x < 32 {
                0
            } else if x < 64 {
                128
            } else {
                255
            };
            Rgba([value, value, value, alpha])
        });
        let artifact = detect_phase_artifact(&image).expect("opaque part carries the pattern");
        let conditioned = subtract_phase_artifact(&image, &artifact, 1.0);
        for (x, y, pixel) in conditioned.enumerate_pixels() {
            let source = image.get_pixel(x, y);
            assert_eq!(pixel[3], u16::from(source[3]) * 257);
            if source[3] < 255 {
                assert_eq!(pixel.0, source.0.map(|value| u16::from(value) * 257));
            } else if x >= 80 {
                assert!((f64::from(pixel[0]) / 257.0 - 128.0).abs() < 0.02);
            }
        }
    }

    #[test]
    fn regions_without_usable_samples_are_not_corrected() {
        let image = RgbaImage::from_fn(256, 128, |x, y| {
            let amplitude = if x < 128 { 1 } else { 80 };
            let offset = if (x + y) % 2 == 0 {
                amplitude
            } else {
                -amplitude
            };
            let value = (128_i16 + offset) as u8;
            Rgba([value, value, value, 255])
        });
        let artifact = detect_phase_artifact(&image).expect("subtle pattern in the left half");
        let conditioned = subtract_phase_artifact(&image, &artifact, 1.0);
        for y in 0..image.height() {
            for x in 160..image.width() {
                assert_eq!(
                    conditioned.get_pixel(x, y).0,
                    image.get_pixel(x, y).0.map(|value| u16::from(value) * 257)
                );
            }
        }
    }

    #[test]
    fn weak_grid_stays_removed_after_rounding_to_eight_bits() {
        // A grid averaging one third of an 8-bit level. Simply rounding each
        // correction to the nearest integer loses most of the correction.
        let mut state = 17_u32;
        let image = RgbaImage::from_fn(256, 256, |x, _| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let offset = if !state.is_multiple_of(3) {
                0
            } else if x % 2 == 0 {
                1
            } else {
                -1
            };
            let value = (120 + (state % 9) as i32 / 3 + offset) as u8;
            Rgba([value, value, value, 255])
        });
        let artifact = detect_phase_artifact(&image).unwrap();
        let output = subtract_phase_artifact(&image, &artifact, 1.0);
        let mut precise = 0_i64;
        let mut rounded = 0_i64;
        for (x, _, pixel) in output.enumerate_pixels() {
            let sign = if x % 2 == 0 { 1 } else { -1 };
            precise += sign * i64::from(pixel[0]);
            rounded += sign * ((i64::from(pixel[0]) + 128) / 257);
        }
        let count = f64::from(image.width() * image.height());
        assert!(precise.abs() as f64 / 257.0 / count < 0.03);
        let amplitude = rounded.abs() as f64 / count;
        assert!(amplitude < 0.08, "8-bit lattice amplitude {amplitude}");
    }

    #[test]
    fn conditioning_removes_a_pattern_from_nonrepeating_detail() {
        let clean = noise_image(256);
        let image = RgbaImage::from_fn(256, 256, |x, y| {
            let offset = if x % 2 == 0 { 1 } else { -1 };
            let value = (i16::from(clean.get_pixel(x, y)[0]) + offset) as u8;
            Rgba([value, value, value, 255])
        });
        let artifact = detect_phase_artifact(&image).expect("pattern remains detectable in noise");
        let conditioned = subtract_phase_artifact(&image, &artifact, 1.0);
        let error = conditioned
            .pixels()
            .zip(clean.pixels())
            .map(|(output, clean)| (f64::from(output[0]) / 257.0 - f64::from(clean[0])).powi(2))
            .sum::<f64>();
        let rms = (error / f64::from(image.width() * image.height())).sqrt();
        assert!(rms < 0.4, "remaining error RMS: {rms}");
    }

    #[test]
    fn edge_rejection_does_not_hide_the_injected_lattice() {
        // Nonrepeating detail straddles the edge threshold. Adding the lattice
        // must not selectively reject samples on its positive or negative phase.
        let mut state = 1337_u32;
        let clean = RgbaImage::from_fn(1024, 512, |_, _| {
            let mut value = 66;
            for _ in 0..4 {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                value += state % 32;
            }
            Rgba([value as u8, value as u8, value as u8, 255])
        });
        assert!(detect_phase_artifact(&clean).is_none());
        let image = RgbaImage::from_fn(clean.width(), clean.height(), |x, y| {
            let offset = if x % 2 == 0 { 2 } else { -2 };
            let value = (i16::from(clean.get_pixel(x, y)[0]) + offset) as u8;
            Rgba([value, value, value, 255])
        });
        let artifact = detect_phase_artifact(&image).expect("injected two-pixel lattice");
        let conditioned = subtract_phase_artifact(&image, &artifact, 1.0);
        let mut squared_error = 0.0;
        let mut remaining_lattice = 0.0;
        for (x, y, pixel) in conditioned.enumerate_pixels() {
            let error = f64::from(pixel[0]) / 257.0 - f64::from(clean.get_pixel(x, y)[0]);
            squared_error += error * error;
            remaining_lattice += error * if x % 2 == 0 { 1.0 } else { -1.0 };
        }
        let count = f64::from(clean.width()) * f64::from(clean.height());
        let rms = (squared_error / count).sqrt();
        let amplitude = (remaining_lattice / count).abs();
        assert!(rms < 0.5, "remaining error RMS: {rms}");
        assert!(amplitude < 0.1, "remaining lattice amplitude: {amplitude}");
    }

    #[test]
    fn synchronous_helper_always_writes_a_valid_png() {
        let directory = TempDir::new().unwrap();
        let source = directory.path().join("clean.jpg");
        let destination = directory.path().join("nested/conditioned.png");
        let image = RgbaImage::from_pixel(32, 32, Rgba([80, 120, 160, 255]));
        DynamicImage::ImageRgba8(image)
            .save_with_format(&source, image::ImageFormat::Jpeg)
            .unwrap();

        assert!(!condition_image_for_reingestion(&source, &destination).unwrap());
        assert_eq!(
            image::ImageFormat::from_path(&destination).unwrap(),
            image::ImageFormat::Png
        );
        assert_eq!(image::image_dimensions(destination).unwrap(), (32, 32));
    }

    #[test]
    fn conditioning_removes_a_repeating_phase_pattern_without_touching_the_original() {
        let directory = TempDir::new().unwrap();
        let source = directory.path().join("source.png");
        let destination = directory.path().join("conditioned.png");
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
        DynamicImage::ImageRgba8(image.clone())
            .save(&source)
            .unwrap();

        assert!(condition_source(&source, &destination, 1.0).unwrap());
        assert_eq!(image::open(&source).unwrap().to_rgba8(), image);

        let conditioned = image::open(&destination).unwrap().to_rgba16();
        let second_pass = directory.path().join("conditioned-again.png");
        assert!(!condition_source(&destination, &second_pass, 1.0).unwrap());
        assert!(!second_pass.exists());
        for pixel in conditioned.pixels() {
            assert!((pixel.0[0] as i32 - 128 * 257).abs() <= 1);
            assert!((pixel.0[1] as i32 - 96 * 257).abs() <= 1);
            assert!((pixel.0[2] as i32 - 64 * 257).abs() <= 1);
            assert_eq!(pixel.0[3], u16::MAX);
        }
    }

    #[test]
    fn conditioning_follows_the_local_pattern_strength() {
        let image = RgbaImage::from_fn(512, 64, |x, y| {
            let offset = match (x < 384, y % 2, x % 2) {
                (true, 0, 0) => 1,
                (true, 1, 1) => -1,
                _ => 0,
            };
            let value = (128_i16 + offset) as u8;
            Rgba([value, value, value, 255])
        });

        let artifact = detect_phase_artifact(&image).expect("pattern is strong enough");
        let conditioned = subtract_phase_artifact(&image, &artifact, 1.0);

        // Strength is blended across the tiles next to the boundary.
        for (x, _, pixel) in conditioned.enumerate_pixels() {
            if !(360..408).contains(&x) {
                let error = (f64::from(pixel.0[0]) / 257.0 - 128.0).abs();
                assert!(error < 0.05, "x={x} error={error}");
            }
        }
    }
}
