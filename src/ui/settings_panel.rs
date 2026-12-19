//! Generation settings and on-demand cleanup of unused board images.

use super::app::{AppView, Overlay};
use super::dialog::{
    ButtonKind, button, field, footer, header, hint, panel, present, scrim, segment, segmented,
    title,
};
use super::icons::{Icon, icon};
use super::theme;
use super::tooltip::tip;
use crate::generation::CodexModel;
use crate::settings::{MAX_LINEAGE_REFS, SettingsData};
use crate::storage::UnusedImages;
use gpui::{
    AnyElement, Context, Div, Focusable, PromptLevel, Role, SharedString, Stateful, Window, div,
    prelude::*, px,
};
use std::sync::Arc;

const LABEL_WIDTH: f32 = 132.;
const MODEL_ROW_HEIGHT: f32 = 30.;

pub(super) enum StorageStatus {
    Idle,
    Scanning { _task: gpui::Task<()> },
    Ready(Arc<UnusedImages>),
    Moving,
    Moved(u64),
    Failed(String),
}

fn storage_size(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GiB", bytes as f64 / (1 << 30) as f64)
    } else if bytes >= 1 << 20 {
        format!("{:.1} MiB", bytes as f64 / (1 << 20) as f64)
    } else {
        format!("{} KiB", bytes.div_ceil(1024))
    }
}

/// One setting: its name on the left, explained by a tooltip, and its control.
fn row(label: &'static str, explanation: &'static str, control: impl IntoElement) -> Div {
    div()
        .flex()
        .items_start()
        .gap_4()
        .child(
            div()
                .id(label)
                .w(px(LABEL_WIDTH))
                .h(px(32.))
                .flex()
                .flex_none()
                .items_center()
                .text_sm()
                .text_color(theme::dim())
                .tooltip(tip(explanation))
                .child(label),
        )
        .child(div().flex_1().min_w_0().flex().child(control))
}

/// A line of the model list: a check mark on the chosen one, the name, and
/// whatever Codex says about it.
fn model_row(
    id: impl Into<SharedString>,
    name: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    active: bool,
) -> Stateful<Div> {
    let name = name.into();
    div()
        .id(id.into())
        .role(Role::Button)
        .aria_label(name.clone())
        .h(px(MODEL_ROW_HEIGHT))
        .px_2()
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .rounded_md()
        .cursor_pointer()
        .when(active, |row| row.bg(theme::hover()))
        .hover(|style| style.bg(theme::hover()))
        .child(icon(Icon::Check, 14.).text_color(if active {
            theme::accent()
        } else {
            gpui::transparent_black()
        }))
        .child(
            div()
                .flex_none()
                .text_sm()
                .text_color(if active { theme::ink() } else { theme::dim() })
                .child(name),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(theme::faint())
                .child(detail.into()),
        )
}

impl AppView {
    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.engine.settings().get().model;
        self.modal_input.update(cx, |input, cx| {
            input.set_mode(super::input::TextInputMode::SingleLine, cx);
            input.set_placeholder("Model id, blank for the CLI default…", cx);
            input.set_content(model, cx);
            input.select_content(cx);
        });
        self.overlay = Overlay::Settings;
        // The id field only shows while Codex has not listed any models.
        if self.codex_models.is_empty() {
            window.focus(&self.modal_input.focus_handle(cx), cx);
        }
        self.refresh_codex_models(cx);
        self.scan_storage(cx);
        cx.notify();
    }

    fn scan_storage(&mut self, cx: &mut Context<Self>) {
        if matches!(self.storage, StorageStatus::Moving) {
            return;
        }
        let repository = self.engine.repository();
        // A selected branch input can outlive a retry of the parent card.
        let drafts: Vec<_> = self
            .targets
            .iter()
            .filter_map(|target| target.source_image.clone())
            .chain(self.attachments.iter().filter_map(|path| {
                let relative = path.strip_prefix(&repository.paths().images).ok()?;
                Some(format!("/images/{}", relative.to_str()?.replace('\\', "/")))
            }))
            .collect();
        let task = cx.spawn(async move |weak, cx| {
            let result = cx
                .background_spawn(async move { repository.unused_images(&drafts) })
                .await;
            let _ = weak.update(cx, |view, cx| {
                view.storage = match result {
                    _ if !matches!(view.overlay, Overlay::Settings) => StorageStatus::Idle,
                    Ok(images) => StorageStatus::Ready(Arc::new(images)),
                    Err(error) => StorageStatus::Failed(error.to_string()),
                };
                cx.notify();
            });
        });
        self.storage = StorageStatus::Scanning { _task: task };
    }

    fn confirm_cleanup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A running job can still be reading an older snapshot of the board.
        if self.submission_pending || self.engine.is_busy() {
            self.show_toast(
                "Wait for generations and chats to finish before cleanup.".into(),
                false,
                None,
                cx,
            );
            return;
        }
        let StorageStatus::Ready(images) = &self.storage else {
            return;
        };
        let preview = Arc::clone(images);
        let repository = self.engine.repository();
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Move {} of unused images to Trash?", storage_size(preview.bytes)),
            Some("This includes discarded generations, attachments and thumbnails across all boards. Review the folder in Trash before deleting it to free space."),
            &["Cancel", "Move to Trash"],
            cx,
        );
        cx.spawn(async move |weak, cx| {
            if answer.await != Ok(1) {
                return;
            }
            let confirmed = weak.update(cx, |view, cx| {
                let StorageStatus::Ready(current) = &view.storage else {
                    return false;
                };
                if !matches!(view.overlay, Overlay::Settings) || !Arc::ptr_eq(current, &preview) {
                    return false;
                }
                view.storage = StorageStatus::Moving;
                cx.notify();
                true
            });
            if !matches!(confirmed, Ok(true)) {
                return;
            }
            let result = cx
                .background_spawn(async move { repository.trash_unused_images(&preview) })
                .await;
            let _ = weak.update(cx, |view, cx| {
                view.storage = match result {
                    Ok(bytes) => StorageStatus::Moved(bytes),
                    Err(error) => {
                        view.show_error(&error, cx);
                        StorageStatus::Failed(error.to_string())
                    }
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn storage_control(&self, cx: &mut Context<Self>) -> Div {
        let control = div()
            .h(px(32.))
            .flex()
            .items_center()
            .gap_3()
            .text_sm()
            .text_color(theme::dim());
        let text = match &self.storage {
            StorageStatus::Idle | StorageStatus::Scanning { .. } => "Checking…".to_owned(),
            StorageStatus::Ready(images) if images.bytes > 0 => {
                let size = storage_size(images.bytes);
                return control.child(size.clone()).child(
                    button("trash-images", "Move to Trash…", ButtonKind::Secondary)
                        .aria_label(format!("Move {size} of unused images to Trash"))
                        .focusable()
                        .tab_stop(true)
                        .focus_visible(|style| style.border_color(theme::accent()))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.confirm_cleanup(window, cx)),
                        ),
                );
            }
            StorageStatus::Ready(_) | StorageStatus::Moved(0) => "None found".to_owned(),
            StorageStatus::Moving => "Moving to Trash…".to_owned(),
            StorageStatus::Moved(bytes) => format!("Moved {} to Trash", storage_size(*bytes)),
            StorageStatus::Failed(error) => {
                return control.text_color(theme::danger()).child(
                    div()
                        .id("storage-error")
                        .tooltip(tip(error.clone()))
                        .child("Cleanup unavailable"),
                );
            }
        };
        control.child(text)
    }

    /// Asks Codex for its models in the background. A refresh already in
    /// flight is reused, and a failed one keeps the last list.
    pub(super) fn refresh_codex_models(&mut self, cx: &mut Context<Self>) {
        if self.codex_models_task.is_some() {
            return;
        }
        let engine = self.engine.clone();
        self.codex_models_task = Some(cx.spawn(async move |weak, cx| {
            let models = cx
                .background_spawn(async move { engine.list_models() })
                .await;
            let _ = weak.update(cx, |view, cx| {
                view.codex_models_task = None;
                if let Ok(models) = models
                    && !models.is_empty()
                {
                    view.codex_models = Arc::new(models);
                }
                cx.notify();
            });
        }));
    }

    /// The listed model a generation would use: the chosen one, or the CLI's
    /// default when none is chosen.
    fn listed_model(&self, model: &str) -> Option<&CodexModel> {
        self.codex_models.iter().find(|listed| {
            if model.is_empty() {
                listed.is_default
            } else {
                listed.model == model
            }
        })
    }

    /// The header label: the model's display name plus any effort override.
    pub(super) fn model_summary(&self) -> String {
        let settings = self.engine.settings().get();
        let name = self
            .listed_model(&settings.model)
            .filter(|_| !settings.model.is_empty())
            .map_or(settings.model_label(), CodexModel::label);
        if settings.reasoning_effort.is_empty() {
            name.to_owned()
        } else {
            format!("{name} · {}", settings.reasoning_effort)
        }
    }

    /// Selects `model` (empty for the CLI default) and drops an effort override
    /// the new model does not offer.
    fn pick_model(&mut self, model: String, cx: &mut Context<Self>) {
        let effort = self.engine.settings().get().reasoning_effort;
        let keep_effort = effort.is_empty()
            || self
                .listed_model(&model)
                .is_none_or(|listed| listed.supports_effort(&effort));
        self.modal_input
            .update(cx, |input, cx| input.set_content(model.clone(), cx));
        self.change_settings(
            |settings| {
                settings.model = model;
                if !keep_effort {
                    settings.reasoning_effort.clear();
                }
            },
            cx,
        );
    }

    /// Writes one settings change and reports a failed save instead of letting
    /// the UI drift away from what the next generation would actually use.
    pub(super) fn change_settings(
        &mut self,
        change: impl FnOnce(&mut SettingsData),
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self.engine.settings().update(change) {
            self.show_error(error, cx);
        }
        cx.notify();
    }

    pub(super) fn save_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.modal_input.read(cx).content().trim().to_owned();
        self.change_settings(|settings| settings.model = model, cx);
        self.close_overlay(window, cx);
    }

    pub(super) fn render_settings(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let settings = self.engine.settings().get();
        let active = self.listed_model(&settings.model);
        let mut efforts = segmented().child(
            segment(
                "effort-default",
                match active.and_then(|model| model.default_reasoning_effort.as_deref()) {
                    Some(effort) => format!("Default · {effort}"),
                    None => "Default".to_owned(),
                },
                settings.reasoning_effort.is_empty(),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.change_settings(|settings| settings.reasoning_effort.clear(), cx)
            })),
        );
        let listed_efforts = active.map_or(&[][..], |model| &model.supported_reasoning_efforts);
        for option in listed_efforts {
            let effort = option.reasoning_effort.clone();
            efforts = efforts.child(
                segment(
                    format!("effort-{effort}"),
                    effort.clone(),
                    settings.reasoning_effort == effort,
                )
                .when(!option.description.is_empty(), |segment| {
                    segment.tooltip(tip(option.description.clone()))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let effort = effort.clone();
                    this.change_settings(|settings| settings.reasoning_effort = effort, cx)
                })),
            );
        }
        if !settings.reasoning_effort.is_empty()
            && listed_efforts
                .iter()
                .all(|option| option.reasoning_effort != settings.reasoning_effort)
        {
            efforts = efforts.child(segment(
                "effort-custom",
                settings.reasoning_effort.clone(),
                true,
            ));
        }
        let lineage = settings.lineage_refs;
        let references = segmented().children((0..=MAX_LINEAGE_REFS).map(|count| {
            segment(
                format!("lineage-{count}"),
                if count == 0 {
                    "Off".to_owned()
                } else {
                    count.to_string()
                },
                lineage == count,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.change_settings(|settings| settings.lineage_refs = count, cx)
            }))
        }));
        let panel = panel("settings-panel", "Codex settings", 620.)
            .child(header(title("Codex settings"), None, cx))
            .child(
                div()
                    .min_h_0()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(row(
                        "Model",
                        "Passed as codex exec -m",
                        self.render_model_choices(&settings, window, cx),
                    ))
                    .child(row(
                        "Reasoning effort",
                        "Passed as model_reasoning_effort",
                        efforts,
                    ))
                    .child(row(
                        "Chain references",
                        "Earlier images from a card's own chain, sent along as identity reference",
                        references,
                    ))
                    .child(row(
                        "Unused images",
                        "Discarded images and thumbnails across all boards. Images available to undo are kept.",
                        self.storage_control(cx),
                    )),
            )
            .child(
                footer().child(hint("Applies to this app only")).child(
                    button("settings-save", "Done", ButtonKind::Primary)
                        .on_click(cx.listener(|this, _, window, cx| this.save_model(window, cx))),
                ),
            );
        present(
            scrim("settings-overlay")
                .on_click(cx.listener(|this, _, window, cx| this.close_overlay(window, cx))),
            panel,
        )
    }

    /// One row per model Codex lists. Until it lists any, a free-text id
    /// field stands in so a missing or signed-out CLI never blocks the choice.
    fn render_model_choices(
        &self,
        settings: &SettingsData,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.codex_models.is_empty() {
            let status = if self.codex_models_task.is_some() {
                "Loading models from Codex…"
            } else {
                "Codex did not list any models. Type an id instead."
            };
            return div()
                .w_full()
                .child(field(&self.modal_input, window, cx))
                .child(
                    div()
                        .mt_2()
                        .text_xs()
                        .text_color(theme::faint())
                        .child(status),
                )
                .into_any_element();
        }
        // The list scrolls rather than pushing the dialog past a short window.
        let max_height =
            (f32::from(window.viewport_size().height) - 374.).max(4. * MODEL_ROW_HEIGHT);
        let default_model = self
            .codex_models
            .iter()
            .find(|model| model.is_default)
            .map(|model| model.label().to_owned())
            .unwrap_or_default();
        let mut choices = div()
            .id("model-list")
            .w_full()
            .max_h(px(max_height))
            .overflow_y_scroll()
            .px_1()
            .py(px(2.))
            .flex()
            .flex_col()
            .rounded_lg()
            .border_1()
            .border_color(theme::line())
            .bg(theme::background())
            .child(
                model_row(
                    "model-default",
                    "CLI default",
                    default_model,
                    settings.model.is_empty(),
                )
                .on_click(cx.listener(|this, _, _, cx| this.pick_model(String::new(), cx))),
            );
        for model in self.codex_models.iter() {
            let id = model.model.clone();
            choices = choices.child(
                model_row(
                    format!("model-{id}"),
                    model.label().to_owned(),
                    model.description.clone(),
                    settings.model == id,
                )
                .tooltip(tip(if model.description.is_empty() {
                    id.clone()
                } else {
                    format!("{id}: {}", model.description)
                }))
                .on_click(cx.listener(move |this, _, _, cx| this.pick_model(id.clone(), cx))),
            );
        }
        if !settings.model.is_empty() && self.listed_model(&settings.model).is_none() {
            choices = choices.child(model_row(
                "model-custom",
                settings.model.clone(),
                "Not listed by Codex",
                true,
            ));
        }
        choices.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::GenerationEngine;
    use crate::storage::{DataPaths, Repository};
    use gpui::TestAppContext;
    use std::fs;

    #[gpui::test]
    async fn cleanup_preview_excludes_the_draft_and_waits_for_confirmation(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let paths = DataPaths::at(
            directory.path().join("data"),
            directory.path().join("generated"),
        );
        let (events, receiver) = async_channel::unbounded();
        let repository = Repository::open_at(paths, events).unwrap();
        let board = repository.create_board().unwrap();
        repository.flush();
        let images = repository.paths().images.join(board.id);
        fs::create_dir(&images).unwrap();
        let draft = images.join("1700000000000-01234567-draft.png");
        let unused = images.join("1700000000000-01234567-unused.png");
        fs::write(&draft, [0; 2048]).unwrap();
        fs::write(&unused, [0; 1024]).unwrap();
        let handle = cx.add_window(move |window, cx| {
            AppView::new(GenerationEngine::new(repository), receiver, window, cx)
        });
        handle
            .update(cx, |view, window, cx| {
                view.attachments.push(draft);
                view.open_settings(window, cx);
            })
            .unwrap();
        cx.condition(&handle.entity(cx).unwrap(), |view, _| {
            matches!(view.storage, StorageStatus::Ready(_))
        })
        .await;
        handle
            .update(cx, |view, window, cx| view.confirm_cleanup(window, cx))
            .unwrap();
        assert!(cx.pending_prompt().unwrap().0.contains("1 KiB"));
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert!(unused.exists());
        handle
            .update(cx, |view, _, _| {
                assert!(matches!(view.storage, StorageStatus::Ready(_)))
            })
            .unwrap();
    }
}
