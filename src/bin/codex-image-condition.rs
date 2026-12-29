//! Windows shells can wait for this console executable and capture its output.

use anyhow::bail;

fn main() -> anyhow::Result<()> {
    if !codex_image::generation::run_condition_image_cli(std::env::args_os().skip(1))? {
        bail!("usage: codex-image-condition --condition-image <source> <output>");
    }
    Ok(())
}
