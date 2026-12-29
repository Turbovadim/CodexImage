//! Shared sRGB palette for GPUI painting and SVG sprites.

use gpui::{Hsla, rgb};

pub const BACKGROUND: u32 = 0x000000;
pub const RAISED: u32 = 0x101116;
pub const HOVER: u32 = 0x1a1c23;
pub const LINE: u32 = 0x262a35;
pub const INK: u32 = 0xe8eaf0;
pub const DIM: u32 = 0x8b90a0;
pub const FAINT: u32 = 0x5a5f6e;
pub const ACCENT: u32 = 0x7c8cff;
pub const ACCENT_STRONG: u32 = 0x5666f7;
pub const DANGER: u32 = 0xff6b6b;

/// Use the same face at every zoom level. resvg renders the macOS system font as blank glyphs.
#[cfg(target_os = "macos")]
pub const CARD_FONT_FAMILY: &str = "Helvetica Neue";
#[cfg(target_os = "macos")]
pub const CARD_FONT_SVG_FAMILIES: &str = "'Helvetica Neue', sans-serif";
#[cfg(not(target_os = "macos"))]
pub const CARD_FONT_FAMILY: &str = ".SystemUIFont";
#[cfg(not(target_os = "macos"))]
pub const CARD_FONT_SVG_FAMILIES: &str = "'Segoe UI', system-ui, sans-serif";

/// Font metrics in em units for aligning SVG baselines with GPUI text.
#[cfg(target_os = "macos")]
pub const CARD_FONT_ASCENT: f32 = 0.952;
#[cfg(target_os = "macos")]
pub const CARD_FONT_DESCENT: f32 = 0.213;
#[cfg(not(target_os = "macos"))]
pub const CARD_FONT_ASCENT: f32 = 1.079;
#[cfg(not(target_os = "macos"))]
pub const CARD_FONT_DESCENT: f32 = 0.251;

pub fn background() -> Hsla {
    rgb(BACKGROUND).into()
}
pub fn raised() -> Hsla {
    rgb(RAISED).into()
}
pub fn hover() -> Hsla {
    rgb(HOVER).into()
}
pub fn line() -> Hsla {
    rgb(LINE).into()
}
pub fn ink() -> Hsla {
    rgb(INK).into()
}
pub fn dim() -> Hsla {
    rgb(DIM).into()
}
pub fn faint() -> Hsla {
    rgb(FAINT).into()
}
pub fn accent() -> Hsla {
    rgb(ACCENT).into()
}
pub fn accent_strong() -> Hsla {
    rgb(ACCENT_STRONG).into()
}
pub fn danger() -> Hsla {
    rgb(DANGER).into()
}
