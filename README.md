# CodexImage

CodexImage is an infinite canvas for image generation. Each prompt sits in a
card. Branching a result adds a child card, so the parent prompt and every edit
stay visible.

It is a native macOS, Windows, and Linux app built with
[GPUI Bisquit](https://github.com/Bisquit-Host/gpui-bisquit). It calls the Codex CLI
through your logged-in ChatGPT account. You do not need a separate API key.

## Install on macOS

You need an Apple Silicon Mac running macOS 13 or newer. Install the Codex CLI
and run `codex login` before opening CodexImage.

[Download the latest DMG](https://github.com/Turbovadim/CodexImage/releases/latest),
open it, then drag CodexImage into Applications.

The current test build is ad hoc signed and not yet notarized. On first launch,
right-click CodexImage and choose Open. If macOS still blocks it, open System
Settings > Privacy & Security and choose Open Anyway.

## Install on Windows

You need 64-bit Windows 10 or Windows 11. Install the Codex CLI, sign in, and
confirm that `codex` works in PowerShell before opening CodexImage:

```powershell
npm install -g @openai/codex
codex login
```

Download the latest `windows-x86_64.zip`, extract it to a permanent directory,
and run `CodexImage.exe`. Keep `codex-image-condition.exe` beside it; the app
uses it to prepare a generated image before feeding it back into a later
generation in the same run. Release builds are currently unsigned, so Microsoft
Defender SmartScreen may require **More info > Run anyway** on first launch.

## Install on Linux

You need a 64-bit x86 Linux desktop running Wayland or X11, with Vulkan
drivers. Install the Codex CLI and run `codex login` first.

Download the latest `linux-x86_64.tar.gz`, extract it, and run `codex-image`.

## What it does

- Generates parallel takes from one prompt.
- Keeps branches visible as a graph instead of flattening them into chat history.
- Lets you branch, regenerate, edit, duplicate, or delete any result.
- Combines images from different branches into one generation, with every
  branch's prompt history passed along.
- Sends earlier images from a card's own chain along as reference, so a branch
  taken from a close-up still knows what the full shot looked like.
- Opens a conversation about any card, with that card's chain, images, summary,
  and failure already in the prompt.
- Opens images in a lightbox and collects completed work in a gallery.
- Saves boards locally and marks interrupted jobs after a restart instead of
  leaving them stuck as running.

Large boards only decode visible cards. CodexImage uses thumbnails while zoomed
out and moves file writes, image decoding, and Codex sessions off the render
thread. Each generation runs in its own process group, so stopping a job closes
its full process tree.

## Run from source

Clone the repository, log in to the Codex CLI, then run the desktop app:

```bash
cargo run --locked --release --bin codex-image
```

Build the app bundle with:

```bash
./scripts/package-macos.sh
open "dist/CodexImage.app"
```

Use `--install` to copy the app into Applications and `--open` to launch it:

```bash
./scripts/package-macos.sh --install --open
```

Create a versioned Apple Silicon DMG and checksum with:

```bash
./scripts/package-macos.sh --dmg
```

On Linux, install the build dependencies (`./scripts/linux-deps.sh` covers
Debian and Ubuntu), then create a tarball and checksum:

```bash
./scripts/package-linux.sh --archive
```

On Windows, install the Rust MSVC toolchain and Visual Studio 2022 Build Tools
with **Desktop development with C++**, then create a portable ZIP and checksum:

```powershell
.\scripts\package-windows.ps1 -Archive
```

Use `-Install` for a per-user install with a Start menu shortcut, and `-Open`
to launch the packaged application:

```powershell
.\scripts\package-windows.ps1 -Install -Open
```

## Model and reasoning effort

`⌘,` / `Ctrl+,` opens settings, also reachable from the model pill next to the
board name. Models and the reasoning efforts each one supports are read from
the installed CLI (`codex app-server`'s `model/list`), so the list follows your
account without typing ids. The model and reasoning effort chosen there are
passed to each `codex exec` run, so they never change what your Codex CLI does
elsewhere.
The same panel sets how many earlier images from a card's chain travel with a
generation as reference; three by default, `Off` to send only the image being
edited. Settings live in `settings.json` beside the boards.

## Data and generated images

CodexImage keeps boards under
`~/Library/Application Support/CodexImage/data` on macOS,
`%LOCALAPPDATA%\CodexImage\data` on Windows, and
`~/.local/share/codeximage` on Linux. If it finds data from the old
Electron app in the platform's roaming application-data directory, it opens
that instead. Set `CODEXIMAGE_DATA` to choose another data directory or
`CODEX_BIN` to use a specific Codex executable. Windows discovery includes the
standard npm, pnpm, Bun, Volta, Cargo, and WinGet locations.

When the app detects a repeating pixel pattern across separate parts of a
generation, it stores a corrected 16-bit PNG for the canvas, exports, and later
image edits. Each color channel is checked separately so a line or texture
in one part of the picture is less likely to trigger correction elsewhere.
The adjustment follows local contrast and preserves clipped highlights and
shadows. At full strength, it also reduces the chance of a grid returning
when another tool rounds the image to 8 bits per channel.
Images without a detected pattern, already-corrected images, and
transparent or translucent pixels are left unchanged. Existing board images
are checked once in the background.
Codex keeps raw files in its generated-images directory.

Choose **Settings → Image conditioner → Off** to skip correction for edit inputs,
new generations, and the startup scan. Images saved while off stay unchanged
when you turn it back on. Turning it off leaves past corrections in place.
The environment variable `CODEXIMAGE_REINGEST_CONDITIONING=0` overrides the
setting. Use a value between `0` and `1` to reduce its strength.

### Reclaim disk space

Open Settings with `⌘,` or `Ctrl+,` to see how much space unused images take
across all boards. Once generations and chats finish, choose **Move to Trash**
to review the estimate and confirm. CodexImage groups discarded outputs,
attachments and thumbnails in one dated folder. Delete that folder from Trash
after review to reclaim the space.

Cleanup skips images still used by a card or draft, earlier takes, recent
imports and cards you can still undo. It leaves Codex's raw files alone.
Temporary copies prepared for a generation are removed when that run ends.

## Keyboard shortcuts

| Key | Action |
| --- | --- |
| `/` | Focus the prompt |
| `Enter` | Generate |
| `Shift+Enter` | Insert a newline |
| `⌘K` / `Ctrl+K` | Open the board switcher |
| `F` | Fit the canvas |
| `⌘=` / `Ctrl+=` | Zoom in |
| `⌘-` / `Ctrl+-` | Zoom out |
| `⌘0` / `Ctrl+0` | Reset zoom |
| `G` | Open the gallery |
| `Esc` | Close or cancel |
| `B` | Branch from the hovered node |
| `C` | Combine the hovered node's image with the branching target |
| `R` | Regenerate the hovered node |
| `E` | Edit the hovered node |
| `D` | Duplicate the hovered node |
| `T` | Chat about the hovered node |
| `⌘,` / `Ctrl+,` | Open settings |
| `Delete` | Delete the hovered node |
