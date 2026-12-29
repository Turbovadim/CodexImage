use super::app::{AppView, Overlay};
use super::icons::{Icon, icon};
use super::input::{EditKind, TextInputEvent};
use super::keymap::{
    AddAttachment, FocusPrompt, Generate, OpenBoards, ToggleGallery, platform_shortcut,
};
use super::theme;
use super::tooltip::{tip, tip_with_shortcut};
use crate::APP_NAME;
use crate::model::NewNodesRequest;
use anyhow::{Context as _, Result};
use gpui::{
    AnyElement, App, Context, Div, ExternalPaths, Focusable, FontWeight, Image, ImageFormat,
    ObjectFit, PathPromptOptions, Role, SharedString, Stateful, StyledImage, Window, div, img,
    prelude::*, px,
};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

pub(super) const ASPECTS: &[&str] = &["auto", "1:1", "16:9", "9:16", "4:3", "3:4"];

/// Only attach click handlers to enabled chips.
pub(super) fn chip(
    id: &'static str,
    glyph: Icon,
    label: impl Into<SharedString>,
    enabled: bool,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .group(id)
        .role(Role::Button)
        .aria_label(label.clone())
        .h(px(30.))
        .px(px(10.))
        .flex()
        .flex_none()
        .items_center()
        .gap(px(6.))
        .rounded_lg()
        .border_1()
        .border_color(theme::line().opacity(0.8))
        .bg(theme::hover().opacity(0.6))
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::dim())
        .child(
            icon(glyph, 14.)
                .text_color(theme::faint())
                .when(enabled, |glyph| {
                    glyph.group_hover(id, |style| style.text_color(theme::accent()))
                }),
        )
        .child(label)
        .when(enabled, |chip| {
            chip.cursor_pointer().hover(|style| {
                style
                    .bg(theme::hover())
                    .border_color(theme::faint().opacity(0.8))
                    .text_color(theme::ink())
            })
        })
        .when(!enabled, |chip| chip.opacity(0.5).cursor_default())
}

const SAMPLES: &[(&str, Icon, &str, &str)] = &[
    (
        "sample-0",
        Icon::Pencil,
        "Paint a winter cabin",
        "Paint a snowy pine forest at dusk in watercolor, with warm light spilling from a cabin window.",
    ),
    (
        "sample-1",
        Icon::Boards,
        "Illustrate a studio",
        "Draw an isometric miniature artist’s studio with pastel walls, a skylight and a desk covered in sketches.",
    ),
    (
        "sample-2",
        Icon::Sparkles,
        "Design a logo",
        "Design a two-color logo for Ember Coffee. Combine a coffee bean and a flame in a single simple mark.",
    ),
    (
        "sample-3",
        Icon::Gallery,
        "Stage a product photo",
        "Photograph an amber perfume bottle on black marble, lit by a narrow beam of afternoon sun.",
    ),
];

fn shortcut_hint(key: &'static str, action: &'static str) -> Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .text_xs()
        .text_color(theme::dim())
        .child(
            div()
                .rounded_md()
                .bg(theme::hover())
                .px_1()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::ink())
                .child(key),
        )
        .child(action)
}

/// A failed paste removes all temporary files from that batch.
fn save_pending_clipboard_images(
    directory: PathBuf,
    images: Arc<[Image]>,
    save_count: usize,
) -> Result<Vec<PathBuf>> {
    fs::create_dir_all(&directory).context("creating the pending attachment directory")?;
    let mut paths = Vec::with_capacity(save_count);
    for image in images.iter().take(save_count) {
        let extension = match image.format {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpg",
            ImageFormat::Webp => "webp",
            ImageFormat::Gif => "gif",
            ImageFormat::Svg => "svg",
            ImageFormat::Bmp => "bmp",
            ImageFormat::Tiff => "tiff",
            ImageFormat::Ico => "ico",
            ImageFormat::Pnm => "pnm",
        };
        let path = directory.join(format!("clipboard-{}.{}", Uuid::new_v4(), extension));
        if let Err(error) = fs::write(&path, &image.bytes) {
            let _ = fs::remove_file(&path);
            for saved in paths {
                let _ = fs::remove_file(saved);
            }
            return Err(error).context("saving a pasted image");
        }
        paths.push(path);
    }
    Ok(paths)
}

pub(super) fn attachment_thumb(
    id: String,
    path: impl Into<gpui::ImageSource>,
    removable: bool,
    on_remove: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    // Flex sizing keeps non-square images inside the square thumbnail.
    div()
        .relative()
        .flex()
        .child(
            img(path)
                .size(px(42.))
                .object_fit(ObjectFit::Cover)
                .rounded_md(),
        )
        .child(
            div()
                .id(SharedString::from(id))
                .role(Role::Button)
                .aria_label("Remove attachment")
                .absolute()
                .top(px(-5.))
                .right(px(-5.))
                .size(px(16.))
                .rounded_full()
                .border_1()
                .border_color(theme::line())
                .bg(theme::background())
                .flex()
                .items_center()
                .justify_center()
                .tooltip(tip("Remove attachment"))
                .child(icon(Icon::X, 9.).text_color(if removable {
                    theme::dim()
                } else {
                    theme::faint()
                }))
                .when(removable, |remove| {
                    remove
                        .cursor_pointer()
                        .hover(|style| style.border_color(theme::danger()))
                        .on_click(on_remove)
                }),
        )
        .into_any_element()
}

#[derive(Clone, Eq, PartialEq)]
pub(super) struct ComposerTarget {
    pub(super) node_id: String,
    pub(super) prompt: String,
    pub(super) source_image: Option<String>,
}

pub(super) fn bar_button(
    id: &'static str,
    glyph: Icon,
    label: Option<&'static str>,
    tooltip: &'static str,
    shortcut: Option<&'static str>,
    listener: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .group(id)
        .role(Role::Button)
        .aria_label(label.unwrap_or(tooltip))
        .h(px(34.))
        .when(label.is_some(), |button| button.px(px(12.)))
        .when(label.is_none(), |button| button.w(px(34.)))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(px(7.))
        .rounded_lg()
        .text_sm()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::dim())
        .cursor_pointer()
        .hover(|style| style.bg(theme::hover()).text_color(theme::ink()))
        .active(|style| style.bg(theme::line()))
        .tooltip(tip_with_shortcut(tooltip, shortcut))
        .child(
            icon(glyph, 16.)
                .text_color(theme::dim())
                .group_hover(id, |style| style.text_color(theme::accent())),
        )
        .when_some(label, |button, label| button.child(label))
        .on_click(listener)
        .into_any_element()
}

pub(super) fn bar_divider() -> AnyElement {
    div()
        .w(px(1.))
        .h(px(20.))
        .mx(px(4.))
        .bg(theme::line())
        .into_any_element()
}

impl AppView {
    /// Occluding elements need their own drop handler because they block the canvas hitbox.
    pub(super) fn accept_attachment_drops<E: InteractiveElement>(
        &self,
        target: E,
        cx: &mut Context<Self>,
    ) -> E {
        target
            .can_drop(|value, _, _| value.downcast_ref::<ExternalPaths>().is_some())
            .drag_over::<ExternalPaths>(|style, _, _, _| style.border_color(theme::accent()))
            .on_drop(cx.listener(|this, dropped: &ExternalPaths, _, cx| {
                this.queue_attachments(dropped.paths().to_vec(), cx);
                cx.notify();
            }))
    }

    pub(super) fn handle_input_event(&mut self, event: &TextInputEvent, cx: &mut Context<Self>) {
        match event {
            TextInputEvent::PastedImages(images) => {
                let available = crate::model::MAX_ATTACHMENTS
                    .saturating_sub(self.attachment_count() + self.pending_attachment_writes);
                let save_count = available.min(images.len());
                if save_count == 0 {
                    self.show_toast(
                        format!(
                            "Attachment limit reached ({})",
                            crate::model::MAX_ATTACHMENTS
                        ),
                        false,
                        None,
                        cx,
                    );
                    return;
                }
                if save_count < images.len() {
                    self.show_toast(
                        format!(
                            "Saving {save_count} images; attachment limit is {}",
                            crate::model::MAX_ATTACHMENTS
                        ),
                        false,
                        None,
                        cx,
                    );
                }
                self.pending_attachment_writes += save_count;
                let directory = self.pending_attachments_dir();
                let images = Arc::clone(images);
                cx.spawn(async move |weak, cx| {
                    let result = smol::unblock(move || {
                        save_pending_clipboard_images(directory, images, save_count)
                    })
                    .await;
                    let Some(view) = weak.upgrade() else {
                        // The view closed before it could take ownership of these files.
                        if let Ok(paths) = result {
                            smol::unblock(move || {
                                for path in paths {
                                    let _ = fs::remove_file(path);
                                }
                            })
                            .await;
                        }
                        return;
                    };
                    view.update(cx, |view, cx| {
                        view.pending_attachment_writes =
                            view.pending_attachment_writes.saturating_sub(save_count);
                        match result {
                            Ok(paths) => view.attachment_sink().extend(paths),
                            Err(error) => view.show_error(error, cx),
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            TextInputEvent::PastedPaths(paths) => self.queue_attachments(paths.clone(), cx),
        }
        cx.notify();
    }

    pub(super) fn queue_attachments(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let slots = crate::model::MAX_ATTACHMENTS
            .saturating_sub(self.attachment_count() + self.pending_attachment_writes)
            .min(paths.len());
        if slots == 0 {
            return;
        }
        // Reserve slots before validation so concurrent drops respect the attachment limit.
        self.pending_attachment_writes += slots;
        let existing = self.attachment_sink().clone();
        cx.spawn(async move |weak, cx| {
            let valid = smol::unblock(move || {
                let mut valid = Vec::new();
                for path in paths {
                    if image::ImageFormat::from_path(&path).is_ok()
                        && !existing.contains(&path)
                        && !valid.contains(&path)
                        && path.is_file()
                    {
                        valid.push(path);
                        if valid.len() == slots {
                            break;
                        }
                    }
                }
                valid
            })
            .await;
            let _ = weak.update(cx, |view, cx| {
                view.pending_attachment_writes =
                    view.pending_attachment_writes.saturating_sub(slots);
                let sink = view.attachment_sink();
                for path in valid {
                    if !sink.contains(&path) {
                        sink.push(path);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn add_attachment(
        &mut self,
        _: &AddAttachment,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.attachment_count() + self.pending_attachment_writes >= crate::model::MAX_ATTACHMENTS
        {
            self.show_toast(
                format!(
                    "Attachment limit reached ({})",
                    crate::model::MAX_ATTACHMENTS
                ),
                false,
                None,
                cx,
            );
            return;
        }
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach images".into()),
        });
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let _ = weak.update(cx, |view, cx| {
                view.queue_attachments(paths, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn attachment_sink(&mut self) -> &mut Vec<PathBuf> {
        match &mut self.overlay {
            Overlay::EditNode(edit) => &mut edit.added,
            _ => &mut self.attachments,
        }
    }

    pub(super) fn attachment_count(&self) -> usize {
        match &self.overlay {
            Overlay::EditNode(edit) => edit.kept.len() + edit.added.len(),
            _ => self.attachments.len(),
        }
    }

    pub(super) fn pending_attachments_dir(&self) -> PathBuf {
        self.engine
            .repository()
            .paths()
            .root
            .join("pending-attachments")
    }

    /// Only delete temporary clipboard copies. Preserve user-selected files.
    pub(super) fn discard_pending_files(&self, paths: Vec<PathBuf>) {
        let pending = self.pending_attachments_dir();
        let paths: Vec<_> = paths
            .into_iter()
            .filter(|path| path.starts_with(&pending))
            .collect();
        if !paths.is_empty() {
            smol::unblock(move || {
                for path in paths {
                    let _ = fs::remove_file(path);
                }
            })
            .detach();
        }
    }

    fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.attachments.len() {
            return;
        }
        let path = self.attachments.remove(index);
        self.discard_pending_files(vec![path]);
        cx.notify();
    }

    /// Preserve references added while the submission was in flight.
    fn discard_submitted_attachments(&mut self, submitted: &[PathBuf]) {
        self.attachments.retain(|path| !submitted.contains(path));
        self.discard_pending_files(submitted.to_vec());
    }

    pub(super) fn generate_from_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.submission_pending {
            self.show_toast("A generation is already starting".into(), false, None, cx);
            return;
        }
        if self.pending_attachment_writes > 0 {
            self.show_toast(
                "Wait for attachments to finish processing".into(),
                false,
                None,
                cx,
            );
            return;
        }
        let prompt = self.prompt.read(cx).content().trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        let board_id = match self.ensure_board() {
            Ok(id) => id,
            Err(error) => {
                self.show_error(error, cx);
                return;
            }
        };
        let targets = self.targets.clone();
        let submitted_prompt = prompt.clone();
        let submitted_attachments = self.attachments.clone();
        // Storage selects the parent's images for a single unspecified target.
        let source_images = match targets.as_slice() {
            [] => None,
            [target] => target.source_image.clone().map(|image| vec![image]),
            _ => Some(
                targets
                    .iter()
                    .filter_map(|target| target.source_image.clone())
                    .collect(),
            ),
        };
        let parent_id = targets.first().map(|target| target.node_id.clone());
        let anchor = self.new_cards_anchor(parent_id.as_deref(), self.count, window);
        let request = NewNodesRequest {
            prompt,
            parent_id,
            merged_from: targets
                .iter()
                .skip(1)
                .map(|target| target.node_id.clone())
                .collect(),
            source_images,
            aspect: ASPECTS[self.aspect_index].to_owned(),
            count: self.count,
            attachment_paths: submitted_attachments.clone(),
            attachment_urls: Vec::new(),
            position: Some(self.free_position(
                anchor,
                self.count,
                crate::layout::ESTIMATED_CARD_HEIGHT,
            )),
        };
        self.submission_pending = true;
        cx.notify();
        let engine = self.engine.clone();
        let submission =
            smol::unblock(move || engine.add_and_start(&board_id, request).map(|_| ()));
        cx.spawn_in(window, async move |weak, cx| {
            let result = submission.await;
            let _ = weak.update_in(cx, |view, window, cx| {
                view.submission_pending = false;
                match result {
                    Ok(()) => {
                        view.discard_submitted_attachments(&submitted_attachments);
                        if view.prompt.read(cx).content().trim() == submitted_prompt {
                            view.prompt.update(cx, |input, cx| input.clear(cx));
                        }
                        if view.targets == targets {
                            view.targets.clear();
                        }
                        window.focus(&view.prompt.focus_handle(cx), cx);
                    }
                    Err(error) => view.show_error(error, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn focus_prompt(
        &mut self,
        _: &FocusPrompt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.overlay, Overlay::None) {
            window.focus(&self.prompt.focus_handle(cx), cx);
        }
    }

    pub(super) fn render_composer(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let submission_pending = self.submission_pending;
        let width = 760_f32.min(f32::from(window.viewport_size().width) - 40.);
        let left = (f32::from(window.viewport_size().width) - width) / 2.;
        let mut composer = div()
            .absolute()
            .left(px(left))
            .bottom(px(24.))
            .w(px(width))
            .rounded(px(16.))
            .border_1()
            .border_color(theme::line())
            .bg(theme::raised().opacity(0.97))
            .p_3()
            .occlude();
        composer = self.accept_attachment_drops(composer, cx);
        for (index, target) in self.targets.iter().enumerate() {
            let cancel_id = target.node_id.clone();
            composer = composer.child(
                div()
                    .mb_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(theme::dim())
                    .child(div().text_color(theme::accent()).child(if index == 0 {
                        "Branching from"
                    } else {
                        "Combined with"
                    }))
                    .child(target.prompt.chars().take(70).collect::<String>())
                    .child(div().flex_1())
                    .child(
                        div()
                            .id(SharedString::from(format!("cancel-target-{cancel_id}")))
                            .role(Role::Button)
                            .aria_label("Remove branching target")
                            .cursor_pointer()
                            .p_1()
                            .rounded_md()
                            .text_color(theme::faint())
                            .hover(|style| style.bg(theme::hover()))
                            .child(icon(Icon::X, 12.).text_color(theme::faint()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.targets.remove(index);
                                cx.notify();
                            })),
                    ),
            );
        }
        if !self.attachments.is_empty() {
            let mut strip = div().mb_2().flex().gap_2();
            for (index, path) in self.attachments.iter().enumerate() {
                strip = strip.child(attachment_thumb(
                    format!("remove-attachment-{index}"),
                    path.clone(),
                    !submission_pending,
                    cx.listener(move |this, _, _, cx| this.remove_attachment(index, cx)),
                ));
            }
            composer = composer.child(strip);
        }
        let ready = !submission_pending
            && self.pending_attachment_writes == 0
            && !self.prompt.read(cx).content().trim().is_empty();
        let attachments_full = self.attachments.len() + self.pending_attachment_writes
            >= crate::model::MAX_ATTACHMENTS;
        let attach_label = match (self.pending_attachment_writes, self.attachments.len()) {
            (0, 0) => "Attach".to_owned(),
            (0, attached) => format!("Attach · {attached}"),
            (pending, _) => format!("Attaching {pending}…"),
        };
        let count_label = if self.count == 1 {
            "1 image".to_owned()
        } else {
            format!("{} images", self.count)
        };
        composer = composer.child(div().px_1().pb_2().child(self.prompt.clone()));
        composer = composer.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .pt_2()
                .border_t_1()
                .border_color(theme::line().opacity(0.6))
                .child(
                    chip(
                        "aspect",
                        Icon::AspectRatio,
                        ASPECTS[self.aspect_index],
                        true,
                    )
                    .tooltip(tip("Aspect ratio — click to cycle"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.aspect_index = (this.aspect_index + 1) % ASPECTS.len();
                        cx.notify();
                    })),
                )
                .child(
                    chip("count", Icon::Copies, count_label, true)
                        .tooltip(tip("Images per run — click to cycle 1–4"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.count = this.count % 4 + 1;
                            cx.notify();
                        })),
                )
                .child(
                    chip("attach", Icon::Paperclip, attach_label, !attachments_full)
                        .tooltip(tip_with_shortcut(
                            if attachments_full {
                                "Attachment limit reached"
                            } else {
                                "Attach reference images"
                            },
                            Some(platform_shortcut("⌘O", "Ctrl+O")),
                        ))
                        .when(!attachments_full, |chip| {
                            chip.on_click(cx.listener(|this, _, window, cx| {
                                this.add_attachment(&AddAttachment, window, cx)
                            }))
                        }),
                )
                .child(div().flex_1())
                .when(ready && width >= 620., |row| {
                    row.child(shortcut_hint(platform_shortcut("↩", "Enter"), "Generate"))
                        .child(shortcut_hint(
                            platform_shortcut("⇧↩", "Shift+Enter"),
                            "New line",
                        ))
                })
                .child(
                    div()
                        .id("send")
                        .role(Role::Button)
                        .aria_label(if submission_pending {
                            "Starting generation"
                        } else {
                            "Generate"
                        })
                        .size(px(32.))
                        .flex_none()
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(ready, |send| {
                            send.bg(theme::accent_strong())
                                .cursor_pointer()
                                .hover(|style| style.bg(theme::accent()))
                        })
                        .when(!ready, |send| {
                            send.bg(theme::hover())
                                .border_1()
                                .border_color(theme::line())
                        })
                        .tooltip(tip_with_shortcut(
                            if ready {
                                platform_shortcut(
                                    "Generate · ⇧↩ for a new line",
                                    "Generate · Shift+Enter for a new line",
                                )
                            } else if submission_pending {
                                "Starting generation"
                            } else {
                                "Describe an image first"
                            },
                            Some(platform_shortcut("↩", "Enter")),
                        ))
                        .child(icon(Icon::ArrowUp, 16.).text_color(if ready {
                            gpui::white()
                        } else {
                            theme::faint()
                        }))
                        .when(ready, |send| {
                            send.on_click(cx.listener(|this, _, window, cx| {
                                this.generate(&Generate, window, cx)
                            }))
                        }),
                ),
        );
        composer.into_any_element()
    }

    fn use_sample(&self, prompt: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.prompt.update(cx, |input, cx| {
            input.replace(0..input.content().len(), prompt, EditKind::Replace, cx);
        });
        window.focus(&self.prompt.focus_handle(cx), cx);
    }

    pub(super) fn render_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let samples = div()
            .mt_5()
            .flex()
            .flex_wrap()
            .justify_center()
            .gap_2()
            .w_full()
            .children(SAMPLES.iter().map(|&(id, glyph, label, prompt)| {
                chip(id, glyph, label, true)
                    .aria_label(format!("Use sample prompt: {prompt}"))
                    .focusable()
                    .tab_stop(true)
                    .focus_visible(|style| style.border_color(theme::accent()))
                    .active(|style| style.bg(theme::line()))
                    .tooltip(tip(prompt))
                    // Enter must select the focused sample without submitting the draft.
                    .on_action(cx.listener(move |this, _: &Generate, window, cx| {
                        this.use_sample(prompt, window, cx);
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.use_sample(prompt, window, cx);
                    }))
            }));
        div()
            .absolute()
            .inset_0()
            .px_5()
            .pt(px(52.))
            .pb(px(170.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .text_center()
            .child(icon(Icon::Gallery, 34.).text_color(theme::accent()))
            .child(
                div()
                    .mt_2()
                    .text_size(px(24.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink())
                    .child("Create your first image"),
            )
            .child(
                div()
                    .mt_1()
                    .text_sm()
                    .text_color(theme::dim())
                    .child("Describe an image, drop in a reference, or try a sample prompt."),
            )
            .child(samples)
            .child(
                div()
                    .mt_5()
                    .flex()
                    .flex_wrap()
                    .justify_center()
                    .gap_4()
                    .child(shortcut_hint("/", "Focus prompt"))
                    .child(shortcut_hint(
                        platform_shortcut("⌘O", "Ctrl+O"),
                        "Attach image",
                    ))
                    .child(shortcut_hint(
                        platform_shortcut("⌘K", "Ctrl+K"),
                        "Switch board",
                    )),
            )
            .into_any_element()
    }

    pub(super) fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let title = self
            .board
            .as_ref()
            .map(|board| board.title.as_str())
            .unwrap_or(APP_NAME);
        let generating = self.engine.active_count() > 0;
        let model_summary = self.model_summary();
        let mut switcher = div()
            .id("board-switcher")
            .accessibility_id("codex-image.board-switcher")
            .role(Role::Button)
            .aria_label(format!("Switch board. Current board: {title}"))
            .aria_keyshortcuts(platform_shortcut("Meta+K", "Control+K"))
            .group("board-switcher")
            .h(px(36.))
            .pl(px(10.))
            .pr(px(8.))
            .flex()
            .items_center()
            .gap(px(8.))
            .rounded_xl()
            .border_1()
            .border_color(theme::line())
            .bg(theme::raised().opacity(0.96))
            .cursor_pointer()
            .hover(|style| style.border_color(theme::faint()).bg(theme::hover()))
            .tooltip(tip_with_shortcut(
                "Switch board",
                Some(platform_shortcut("⌘K", "Ctrl+K")),
            ))
            .on_click(cx.listener(|this, _, window, cx| this.open_boards(&OpenBoards, window, cx)))
            .child(
                div()
                    .size(px(22.))
                    .flex_none()
                    .rounded_md()
                    .bg(theme::accent_strong().opacity(0.18))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(Icon::Boards, 13.).text_color(theme::accent())),
            )
            .child(
                div()
                    .max_w(px(260.))
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::ink())
                    .truncate()
                    .child(title.to_owned()),
            );
        if generating {
            switcher = switcher.child(div().size(px(8.)).rounded_full().bg(theme::accent()));
        }
        switcher = switcher.child(
            icon(Icon::ChevronDown, 14.)
                .text_color(theme::faint())
                .group_hover("board-switcher", |style| style.text_color(theme::ink())),
        );
        div()
            .absolute()
            .top(px(14.))
            .left(px(if cfg!(target_os = "macos") { 78. } else { 18. }))
            .flex()
            .items_center()
            .gap_2()
            .occlude()
            .child(switcher)
            .child(
                chip("model-switch", Icon::Settings, model_summary.clone(), true)
                    .aria_label(format!("Codex settings. Model: {model_summary}"))
                    .aria_keyshortcuts(platform_shortcut("Meta+Comma", "Control+Comma"))
                    .h(px(36.))
                    .px(px(12.))
                    .rounded_xl()
                    .bg(theme::raised().opacity(0.96))
                    .tooltip(tip_with_shortcut(
                        "Model this app asks Codex for",
                        Some(platform_shortcut("⌘,", "Ctrl+,")),
                    ))
                    .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
            )
            .into_any_element()
    }

    pub(super) fn render_gallery_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        (self.canvas_scene.image_count > 0).then(|| {
            chip("gallery-button", Icon::Gallery, "Gallery", true)
                .accessibility_id("codex-image.gallery.open")
                .aria_label("Open image gallery")
                .aria_keyshortcuts("G")
                .absolute()
                .top(px(14.))
                .right(px(18.))
                .h(px(36.))
                .px(px(12.))
                .rounded_xl()
                .bg(theme::raised().opacity(0.96))
                .occlude()
                .tooltip(tip_with_shortcut(
                    "Browse every image on this board",
                    Some("G"),
                ))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_gallery(&ToggleGallery, window, cx)
                }))
                .into_any_element()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn a_sample_prompt_is_undoable(cx: &mut gpui::TestAppContext) {
        let (_directory, handle) = crate::ui::test_support::test_window(cx);
        handle
            .update(cx, |view, window, cx| {
                view.prompt
                    .update(cx, |input, cx| input.set_content("My draft", cx));
                view.use_sample(SAMPLES[0].3, window, cx);
                assert_eq!(view.prompt.read(cx).content(), SAMPLES[0].3);
                view.prompt.update(cx, |input, cx| {
                    input.undo(&crate::ui::input::Undo, window, cx)
                });
                assert_eq!(view.prompt.read(cx).content(), "My draft");
            })
            .unwrap();
    }

    #[test]
    fn clipboard_save_honors_reserved_attachment_slots() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let images: Arc<[Image]> = vec![
            Image {
                format: ImageFormat::Png,
                bytes: vec![1, 2, 3],
                id: 1,
            },
            Image {
                format: ImageFormat::Jpeg,
                bytes: vec![4, 5, 6],
                id: 2,
            },
        ]
        .into();

        let paths =
            save_pending_clipboard_images(directory.path().to_owned(), Arc::clone(&images), 1)
                .expect("save clipboard image");

        assert_eq!(paths.len(), 1);
        assert_eq!(
            paths[0].extension().and_then(|value| value.to_str()),
            Some("png")
        );
        assert_eq!(fs::read(&paths[0]).expect("saved bytes"), images[0].bytes);
    }
}
