//! Nearest 8-bit rounding can undo a fractional correction on one pixel phase
//! and exaggerate it on another. Balance only systematic rounding errors,
//! keeping the 16-bit phase means intact and never adding random noise.

use super::Rgba16Image;

const SIDE: usize = 4;
const STEP: usize = 257; // One 8-bit level in a 16-bit PNG.
const HALF: usize = STEP / 2;
const MAX_SHIFT: usize = STEP / 4;
const TOLERANCE: i64 = 10; // About 0.04 of an 8-bit level.

fn phase(x: u32, y: u32) -> usize {
    y as usize % SIDE * SIDE + x as usize % SIDE
}

/// Signed distance to the nearest 8-bit level, indexed from -128 to +128.
fn bin(value: u16) -> usize {
    (usize::from(value) + HALF) % STEP
}

pub(super) fn balance(image: &mut Rgba16Image) {
    let mut histograms = vec![[[0_u32; STEP]; 3]; SIDE * SIDE];
    for (x, y, pixel) in image.enumerate_pixels() {
        for (c, bins) in histograms[phase(x, y)].iter_mut().enumerate() {
            bins[bin(pixel[c])] += 1;
        }
    }

    let pixels = f64::from(image.width()) * f64::from(image.height());
    let mut offsets = vec![[[0_i16; STEP]; 3]; SIDE * SIDE];
    let mut power = 0.0;
    for c in 0..3 {
        let errors = histograms.iter().map(|h| {
            h[c].iter()
                .enumerate()
                .map(|(i, &n)| (i as i64 - HALF as i64) * i64::from(n))
                .sum::<i64>()
        });
        // A common rounding offset across all phases cannot produce a grid.
        let mean = errors.clone().sum::<i64>() as f64 / pixels;
        for ((h, lut), error) in histograms.iter().zip(&mut offsets).zip(errors) {
            let count = h[c].iter().copied().map(i64::from).sum::<i64>();
            let bias = error - (mean * count as f64).round() as i64;
            power += (bias as f64).powi(2) / count as f64;
            lut[c] = adjustments(&h[c], bias, count);
        }
    }
    // Keep ordinary rounding when its repeating component is already weak.
    if power < 3.0 * pixels * (2 * TOLERANCE).pow(2) as f64 {
        return;
    }
    for (x, y, pixel) in image.enumerate_pixels_mut() {
        for (c, lut) in offsets[phase(x, y)].iter().enumerate() {
            pixel[c] = pixel[c].saturating_add_signed(lut[bin(pixel[c])]);
        }
    }
}

fn adjustments(bins: &[u32; STEP], bias: i64, count: i64) -> [i16; STEP] {
    let mut shifts = [0; STEP];
    let mut budget = (bias.abs() - TOLERANCE * count) / STEP as i64;
    if budget <= 0 {
        return shifts;
    }

    // Move the closest samples just across the midpoint. Keep ties together
    // so equal colors stay equal within a phase, even on a flat background.
    let sign = bias.signum();
    let index = |distance: usize| (HALF as i64 + sign * distance as i64) as usize;
    let mut cutoff = HALF + 1;
    let mut moved = 0;
    for distance in (HALF + 1 - MAX_SHIFT..=HALF).rev() {
        let i = index(distance);
        let n = i64::from(bins[i]);
        // Stop when moving the entire bin would miss the target by more
        // than leaving it on its original side.
        if n > 2 * budget {
            break;
        }
        let step = (HALF + 1 - distance) as i64;
        shifts[i] = (sign * step) as i16;
        budget -= n;
        moved += step * n;
        cutoff = distance;
    }

    // Return the same total shift to the other samples without crossing
    // another midpoint. Exact 8-bit values (including alpha edges) stay put.
    let room = |d: usize| d.min(MAX_SHIFT) as i64;
    let available = (1..cutoff)
        .map(|d| room(d) * i64::from(bins[index(d)]))
        .sum::<i64>();
    if moved == 0 || available < moved {
        return [0; STEP];
    }
    for d in 1..cutoff {
        let shift = (room(d) * moved + available / 2) / available;
        shifts[index(d)] = (-sign * shift) as i16;
    }
    shifts
}
