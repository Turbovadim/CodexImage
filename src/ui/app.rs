use super::board_images::BoardImages;
use super::canvas_view::{CameraGlide, CanvasScene, DragState, MinimapScene};
use super::card::{CanvasNode, PROMPT_WRAP_COLUMNS, card_height, output_layout, wrap_prompt};
use super::composer::ComposerTarget;
use super::image_cache::{
    CARD_SPRITE_CACHE_BUDGET, CardSpriteCache, DECODED_IMAGE_CACHE_BUDGET, DecodedImageCache,
    bracket_frame,
};
use super::input::TextInput;
use super::keymap::{Escape, Generate, Quit, bind_keys, configure_menus};
use super::lightbox::Lightbox;
use super::overlays::{BoardRow, GalleryRow, Toast};
use super::settings_panel::StorageStatus;
use super::theme;
use crate::APP_NAME;
use crate::generation::{CodexModel, GenerationEngine};
use crate::model::{Board, BoardNode, ChatMessage};
use crate::storage::RepositoryEvent;
use anyhow::{Context as _, Result};
use gpui::{
    App, AppContext, Bounds, Context, Entity, ExternalPaths, FocusHandle, Focusable, ListAlignment,
    ListState, MouseButton, Render, Role, SharedString, Subscription, Task, TitlebarOptions,
    Window, WindowBounds, WindowOptions, WindowVisibility, div, point, prelude::*, px, size,
};
use gpui_platform::application;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const HIDDEN_RELEASE_DELAY: Duration = Duration::from_secs(5);

pub(super) enum Overlay {
    None,
    Boards,
    Gallery,
    Lightbox(Lightbox),
    EditNode(NodeEdit),
    RenameBoard(String),
    NodeText(String),
    Chat(String),
    Settings,
    QuitConfirm,
}

pub(super) struct NodeEdit {
    pub(super) node_id: String,
    pub(super) kept: Vec<String>,
    pub(super) added: Vec<PathBuf>,
}

fn sync_list(list: &ListState, count: usize) {
    if list.item_count() == count {
        list.remeasure();
    } else {
        list.reset(count);
    }
}

fn board_snapshots_equal(left: Option<&Arc<Board>>, right: Option<&Arc<Board>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => Arc::ptr_eq(left, right),
        (None, None) => true,
        _ => false,
    }
}

pub(super) struct AppView {
    pub(super) engine: GenerationEngine,
    pub(super) board: Option<Arc<Board>>,
    pub(super) prompt: Entity<TextInput>,
    pub(super) modal_input: Entity<TextInput>,
    pub(super) search_input: Entity<TextInput>,
    pub(super) chat_input: Entity<TextInput>,
    pub(super) focus: FocusHandle,
    pub(super) lightbox_focus: FocusHandle,
    pub(super) overlay: Overlay,
    /// The first target is the parent. Additional targets supply images to combine.
    pub(super) targets: Vec<ComposerTarget>,
    pub(super) attachments: Vec<PathBuf>,
    pub(super) pending_attachment_writes: usize,
    pub(super) submission_pending: bool,
    pub(super) aspect_index: usize,
    pub(super) count: usize,
    pub(super) activity: HashMap<String, String>,
    pub(super) hovered_node: Option<String>,
    pub(super) toolbar_appeared_at: Option<std::time::Instant>,
    pub(super) toolbar_exit: Option<(String, std::time::Instant)>,
    pub(super) boards_was_open: bool,
    pub(super) boards_closed_at: Option<std::time::Instant>,
    pub(super) hovered_toolbar_button: Option<usize>,
    pub(super) expanded_prompts: HashSet<String>,
    pub(super) armed_board_delete: Option<String>,
    pub(super) toast: Option<Toast>,
    pub(super) toast_serial: u64,
    pub(super) toast_task: Option<Task<()>>,
    pub(super) canvas_scene: Arc<CanvasScene>,
    pub(super) canvas_nodes: Arc<Vec<Arc<CanvasNode>>>,
    pub(super) minimap_scene: Option<MinimapScene>,
    /// Keep the previous rows visible while the switcher refreshes.
    pub(super) board_rows: Arc<Vec<BoardRow>>,
    board_rows_task: Option<Task<()>>,
    pub(super) gallery_rows: Arc<Vec<GalleryRow>>,
    pub(super) chat_rows: Arc<Vec<ChatMessage>>,
    pub(super) show_chat_history: bool,
    pub(super) chat_focus: FocusHandle,
    pub(super) chat_selection: Option<super::chat::Selection>,
    pub(super) codex_models: Arc<Vec<CodexModel>>,
    pub(super) codex_models_task: Option<Task<()>>,
    pub(super) storage: StorageStatus,
    pub(super) image_cache: Entity<DecodedImageCache>,
    pub(super) sprite_cache: Entity<CardSpriteCache>,
    pub(super) gallery_list_state: ListState,
    pub(super) chat_list_state: ListState,
    pub(super) images: BoardImages,
    pub(super) camera_x: f32,
    pub(super) camera_y: f32,
    pub(super) zoom: f32,
    pub(super) camera_glide: Option<CameraGlide>,
    pub(super) zoom_settled: bool,
    pub(super) zoom_settle_task: Option<Task<()>>,
    pub(super) running_tick_task: Option<Task<()>>,
    hidden_release_task: Option<Task<()>>,
    repository_task: Option<Task<()>>,
    idle_sleep_guard: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    pub(super) drag: Option<DragState>,
}

impl Drop for AppView {
    fn drop(&mut self) {
        let pending = self.pending_attachments_dir();
        // A detached cleanup task could be cancelled during shutdown.
        for path in self.attachments.drain(..) {
            if path.starts_with(&pending) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn save_window_state(window: &Window, path: &std::path::Path) {
    if let Some(state) = window.native_window_state()
        && let Err(error) = crate::storage::atomic_write(path, &state)
    {
        eprintln!("Could not save the window state: {error:#}");
    }
}

pub fn run() -> Result<()> {
    let (sender, receiver) = async_channel::bounded(1_024);
    let repository = crate::storage::Repository::open(sender)?;
    crate::disk_cache::init(repository.paths().root.join("decoded-cache"));
    let sweeper = repository.clone();
    std::thread::spawn(move || {
        sweeper.condition_existing_generated_images();
        sweeper.refresh_stale_thumbnails();
    });
    let window_state_path = repository.paths().root.join("window-state.bin");
    let engine = GenerationEngine::new(repository);
    let resolver = engine.clone();
    std::thread::spawn(move || resolver.resolve_codex());
    application()
        .with_assets(super::icons::Assets)
        .run(move |cx: &mut App| {
            bind_keys(cx);
            configure_menus(cx);
            let quit_engine = engine.clone();
            cx.on_app_quit(move |_| {
                // Flush synchronously before GPUI starts its quit timeout.
                quit_engine.stop_all_for_quit();
                async {}
            })
            .detach();
            #[cfg(not(target_os = "macos"))]
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            let bounds = Bounds::centered(None, size(px(1500.), px(950.)), cx);
            let opening = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(900.), px(600.))),
                    titlebar: Some(TitlebarOptions {
                        title: Some(APP_NAME.into()),
                        appears_transparent: cfg!(target_os = "macos"),
                        traffic_light_position: cfg!(target_os = "macos")
                            .then(|| point(px(14.), px(14.))),
                    }),
                    ..Default::default()
                },
                {
                    let window_state_path = window_state_path.clone();
                    move |window, cx| {
                        if let Ok(state) = std::fs::read(&window_state_path) {
                            window.restore_native_window_state(&state);
                        }
                        let view = cx.new(|cx| AppView::new(engine, receiver, window, cx));
                        window.on_window_should_close(cx, {
                            let weak = view.downgrade();
                            let window_state_path = window_state_path.clone();
                            move |window, cx| {
                                let close = weak
                                    .update(cx, |view, cx| {
                                        if view.engine.active_count() > 0 {
                                            view.overlay = Overlay::QuitConfirm;
                                            cx.notify();
                                            false
                                        } else {
                                            true
                                        }
                                    })
                                    .unwrap_or(true);
                                if close {
                                    save_window_state(window, &window_state_path);
                                }
                                close
                            }
                        });
                        view
                    }
                },
            );
            cx.spawn(async move |cx| {
                let window = opening.await.expect("failed to open CodexImage window");
                cx.update(move |cx| {
                    cx.on_app_quit(move |cx| {
                        // The window may have saved its state on close.
                        let _ = window.update(cx, |_, window, _| {
                            save_window_state(window, &window_state_path);
                        });
                        async {}
                    })
                    .detach();
                    cx.activate(true);
                });
            })
            .detach();
        });
    Ok(())
}

impl AppView {
    pub(super) fn new(
        engine: GenerationEngine,
        receiver: async_channel::Receiver<RepositoryEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let prompt = cx.new(|cx| TextInput::auto_growing("Describe the image you want…", 12, cx));
        let modal_input = cx.new(|cx| TextInput::single_line("Type here…", cx));
        let search_input = cx.new(|cx| TextInput::single_line("Search boards…", cx));
        let chat_input = cx.new(|cx| TextInput::auto_growing("Ask about this card…", 6, cx));
        let image_cache = cx.new(|cx| DecodedImageCache::new(DECODED_IMAGE_CACHE_BUDGET, cx));
        let sprite_cache = cx.new(|cx| CardSpriteCache::new(CARD_SPRITE_CACHE_BUDGET, cx));
        // Focus controls timers. Visibility controls cache release.
        let activation_subscription = cx.observe_window_activation(window, |view, window, cx| {
            if window.is_window_active() {
                cx.notify();
            } else {
                view.running_tick_task.take();
            }
        });
        let visibility_subscription = cx
            .observe_window_visibility(window, |view, visibility, window, cx| {
                view.handle_window_visibility(visibility, window, cx)
            });
        let prompt_subscription = cx.subscribe(&prompt, |this, _, event, cx| {
            this.handle_input_event(event, cx)
        });
        let modal_subscription = cx.subscribe(&modal_input, |this, _, event, cx| {
            if matches!(this.overlay, Overlay::EditNode(_)) {
                this.handle_input_event(event, cx)
            }
        });
        let search_subscription = cx.observe(&search_input, |_, _, cx| cx.notify());
        let board = engine.repository().most_recent_board();
        let gallery_list_state = ListState::new(
            board.as_ref().map_or(0, |board| board.nodes.len()),
            ListAlignment::Top,
            px(600.),
        );
        let chat_list_state = ListState::new(0, ListAlignment::Bottom, px(400.));
        let mut view = Self {
            engine,
            board,
            prompt,
            modal_input,
            search_input,
            chat_input,
            focus: cx.focus_handle(),
            lightbox_focus: cx.focus_handle(),
            overlay: Overlay::None,
            targets: Vec::new(),
            attachments: Vec::new(),
            pending_attachment_writes: 0,
            submission_pending: false,
            aspect_index: 0,
            count: 1,
            activity: HashMap::new(),
            hovered_node: None,
            toolbar_appeared_at: None,
            toolbar_exit: None,
            boards_was_open: false,
            boards_closed_at: None,
            hovered_toolbar_button: None,
            expanded_prompts: HashSet::new(),
            armed_board_delete: None,
            toast: None,
            toast_serial: 0,
            toast_task: None,
            canvas_scene: Arc::default(),
            canvas_nodes: Arc::new(Vec::new()),
            minimap_scene: None,
            board_rows: Arc::new(Vec::new()),
            board_rows_task: None,
            gallery_rows: Arc::new(Vec::new()),
            chat_rows: Arc::new(Vec::new()),
            show_chat_history: false,
            chat_focus: cx.focus_handle(),
            chat_selection: None,
            codex_models: Arc::new(Vec::new()),
            codex_models_task: None,
            storage: StorageStatus::Idle,
            image_cache,
            sprite_cache,
            gallery_list_state,
            chat_list_state,
            images: BoardImages::default(),
            camera_x: 80.,
            camera_y: 90.,
            zoom: 1.,
            camera_glide: None,
            zoom_settled: true,
            zoom_settle_task: None,
            running_tick_task: None,
            hidden_release_task: None,
            repository_task: None,
            idle_sleep_guard: None,
            _subscriptions: vec![
                activation_subscription,
                visibility_subscription,
                prompt_subscription,
                modal_subscription,
                search_subscription,
            ],
            drag: None,
        };
        view.refresh_image_metadata(cx);
        view.refresh_layout(cx);
        view.refresh_codex_models(cx);
        let window_handle = window.window_handle();
        view.repository_task = Some(cx.spawn(async move |weak, cx| {
            while let Ok(event) = receiver.recv().await {
                let mut events = Vec::with_capacity(receiver.len().saturating_add(1).min(256));
                events.push(event);
                while let Ok(event) = receiver.try_recv() {
                    events.push(event);
                }
                if window_handle
                    .update(cx, |_, window, cx| {
                        weak.update(cx, |view, cx| {
                            view.handle_repository_events(events, window, cx)
                        })
                    })
                    .and_then(|result| result)
                    .is_err()
                {
                    break;
                }
            }
        }));
        window.focus(&view.focus, cx);
        view
    }

    fn handle_window_visibility(
        &mut self,
        visibility: WindowVisibility,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match visibility {
            WindowVisibility::Hidden => {
                self.running_tick_task.take();
                // Avoid flushing caches during brief app or Space switches.
                self.hidden_release_task = Some(cx.spawn_in(window, async move |weak, cx| {
                    cx.background_executor().timer(HIDDEN_RELEASE_DELAY).await;
                    let _ = weak.update_in(cx, |view, window, cx| {
                        if view.clear_render_caches(window, cx) {
                            // The retained scene can still reference evicted atlas entries.
                            window.refresh();
                        }
                    });
                }));
            }
            WindowVisibility::Visible => {
                self.hidden_release_task.take();
                self.image_cache
                    .update(cx, |cache, _| cache.begin_restore());
                cx.notify();
                window.refresh();
            }
        }
    }

    fn sync_idle_sleep(&mut self, cx: &mut Context<Self>) {
        let busy = self.engine.is_busy();
        if busy == self.idle_sleep_guard.is_some() {
            return;
        }
        self.idle_sleep_guard = busy.then(|| {
            let guard = cx.prevent_idle_sleep("Generating images with Codex");
            cx.spawn(async move |_, _| match guard.await {
                Ok(_guard) => std::future::pending::<()>().await,
                Err(error) => eprintln!("Could not prevent idle sleep: {error:#}"),
            })
        });
    }

    fn handle_repository_events(
        &mut self,
        events: Vec<RepositoryEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        let mut images_rewritten = false;
        let mut visual_change = false;
        for event in events {
            match event {
                RepositoryEvent::Changed => changed = true,
                RepositoryEvent::ImagesRewritten => images_rewritten = true,
                RepositoryEvent::Activity { node_id, text } => {
                    if self.activity.get(&node_id) != Some(&text) {
                        self.activity.insert(node_id, text);
                        visual_change = true;
                    }
                }
                RepositoryEvent::PersistFailed(message) => self.show_toast(
                    format!("Could not save this board: {message}"),
                    true,
                    None,
                    cx,
                ),
                RepositoryEvent::WorkChanged => self.sync_idle_sleep(cx),
            }
        }

        if images_rewritten {
            self.clear_render_caches(window, cx);
            self.images = BoardImages::default();
            changed = true;
        }
        if changed {
            let next_board = self
                .board
                .as_ref()
                .and_then(|board| self.engine.repository().board_snapshot(&board.id));
            let board_changed = !board_snapshots_equal(self.board.as_ref(), next_board.as_ref());
            if board_changed || images_rewritten {
                self.board = next_board;
                self.refresh_image_metadata(cx);
                self.refresh_layout(cx);
                visual_change = true;
            } else if matches!(self.overlay, Overlay::Boards) {
                self.refresh_overlay_data(cx);
                visual_change = true;
            }
        }
        if visual_change
            && (changed || !matches!(self.overlay, Overlay::Gallery | Overlay::Lightbox(_)))
        {
            cx.notify();
        }
    }

    pub(super) fn refresh_layout(&mut self, cx: &mut Context<Self>) {
        let nodes = self
            .board
            .as_ref()
            .map_or(&[][..], |board| board.nodes.as_slice());
        let cards: Vec<_> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                let previous = self
                    .canvas_nodes
                    .get(index)
                    .filter(|card| card.node.id == node.id)
                    .or_else(|| {
                        self.canvas_scene
                            .by_id
                            .get(&node.id)
                            .map(|&i| &self.canvas_nodes[i])
                    });
                let expanded = self.expanded_prompts.contains(&node.id);
                let output_layout = output_layout(node, &self.images.ratios);
                if let Some(card) = previous
                    && card.expanded == expanded
                    && card.output_layout == output_layout
                    && card.node == *node
                    && self.canvas_node_assets_are_current(card)
                {
                    return Arc::clone(card);
                }
                let prompt_lines = match previous {
                    Some(card) if card.node.prompt == node.prompt => card.prompt_lines.clone(),
                    _ => wrap_prompt(&node.prompt, PROMPT_WRAP_COLUMNS)
                        .into_iter()
                        .map(SharedString::from)
                        .collect(),
                };
                Arc::new(CanvasNode::build(
                    node,
                    prompt_lines,
                    output_layout,
                    expanded,
                    |url| self.image_asset(url),
                ))
            })
            .collect();
        // A metadata-only update can reuse the geometry and minimap.
        if cards.len() == self.canvas_nodes.len()
            && cards
                .iter()
                .zip(self.canvas_nodes.iter())
                .all(|(new, old)| Arc::ptr_eq(new, old))
        {
            self.refresh_overlay_data(cx);
            return;
        }
        self.canvas_scene = Arc::new(CanvasScene::new(nodes, &cards));
        self.canvas_nodes = Arc::new(cards);
        self.minimap_scene = MinimapScene::new(&self.canvas_scene);
        if let Overlay::Lightbox(lightbox) = &mut self.overlay {
            lightbox.neighbors.take();
        }
        self.refresh_overlay_data(cx);
    }

    pub(super) fn refresh_overlay_data(&mut self, cx: &mut Context<Self>) {
        self.board_rows_task.take();
        if let Overlay::Chat(node_id) = &self.overlay {
            let messages = self
                .node(node_id)
                .map(|node| node.chat.clone())
                .unwrap_or_default();
            if !messages.starts_with(&self.chat_rows) {
                self.chat_selection = None;
            }
            self.chat_rows = Arc::new(messages);
            sync_list(&self.chat_list_state, self.chat_rows.len());
            return;
        }
        match self.overlay {
            Overlay::Boards => {
                let repository = self.engine.repository();
                self.board_rows_task = Some(cx.spawn(async move |weak, cx| {
                    let rows = smol::unblock(move || {
                        repository
                            .summaries()
                            .into_iter()
                            .map(|summary| BoardRow::new(summary, &repository))
                            .collect()
                    })
                    .await;
                    let _ = weak.update(cx, |view, cx| {
                        if matches!(view.overlay, Overlay::Boards) {
                            view.board_rows = Arc::new(rows);
                            cx.notify();
                        }
                    });
                }));
            }
            Overlay::Gallery => {
                self.gallery_rows = Arc::new(GalleryRow::rows_for(self));
                sync_list(&self.gallery_list_state, self.gallery_rows.len());
            }
            _ => {}
        }
    }

    pub(super) fn card_height(&self, node: &BoardNode) -> f32 {
        self.canvas_scene
            .by_id
            .get(&node.id)
            .map(|&i| self.canvas_nodes[i].scene.height)
            .unwrap_or_else(|| {
                card_height(
                    node,
                    self.expanded_prompts.contains(&node.id),
                    &self.images.ratios,
                )
            })
    }

    pub(super) fn board_id(&self) -> Result<&str> {
        self.board
            .as_ref()
            .map(|board| board.id.as_str())
            .context("No board is open")
    }

    pub(super) fn ensure_board(&mut self) -> Result<String> {
        if let Some(board) = &self.board {
            return Ok(board.id.clone());
        }
        let repository = self.engine.repository();
        let board = repository.create_board()?;
        self.board = repository.board_snapshot(&board.id);
        Ok(board.id)
    }

    pub(super) fn open_board(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(board) = self.engine.repository().board_snapshot(&id) else {
            self.refresh_overlay_data(cx);
            return;
        };
        self.close_overlay(window, cx);
        if self.board_id().ok() != Some(id.as_str()) {
            self.switch_board(Some(board), window, cx);
        }
    }

    /// The caller controls whether the board switcher stays open.
    pub(super) fn switch_board(
        &mut self,
        board: Option<Arc<Board>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_render_caches(window, cx);
        self.images = BoardImages::default();
        self.board = board;
        self.hovered_node = None;
        self.hovered_toolbar_button = None;
        self.toolbar_appeared_at = None;
        self.toolbar_exit = None;
        self.armed_board_delete = None;
        self.targets.clear();
        self.expanded_prompts.clear();
        self.drag = None;
        self.camera_x = 80.;
        self.camera_y = 90.;
        self.zoom = 1.;
        self.camera_glide = None;
        self.zoom_settled = true;
        self.zoom_settle_task.take();
        self.refresh_image_metadata(cx);
        self.refresh_layout(cx);
        cx.notify();
    }

    pub(super) fn clear_render_caches(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let images_released = self
            .image_cache
            .update(cx, |cache, cx| cache.clear(window, cx));
        let sprites_released = self
            .sprite_cache
            .update(cx, |cache, cx| cache.clear(window, cx));
        images_released || sprites_released
    }

    pub(super) fn generate(&mut self, _: &Generate, window: &mut Window, cx: &mut Context<Self>) {
        match &self.overlay {
            Overlay::EditNode(_) => self.save_edited_prompt(window, cx),
            Overlay::RenameBoard(_) => self.rename_open_board(window, cx),
            Overlay::Chat(_) => self.send_chat_message(cx),
            Overlay::Settings => self.save_model(window, cx),
            Overlay::Boards
            | Overlay::Gallery
            | Overlay::Lightbox(_)
            | Overlay::NodeText(_)
            | Overlay::QuitConfirm => {}
            Overlay::None => self.generate_from_composer(window, cx),
        }
    }

    fn escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.overlay, Overlay::None) {
            self.close_overlay(window, cx);
        } else if !self.targets.is_empty() {
            self.targets.clear();
        } else if self.prompt.focus_handle(cx).is_focused(window) {
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    fn quit(&mut self, _: &Quit, _: &mut Window, cx: &mut Context<Self>) {
        if self.engine.active_count() > 0 {
            self.overlay = Overlay::QuitConfirm;
            cx.notify();
        } else {
            cx.quit();
        }
    }

    pub(super) fn node(&self, id: &str) -> Option<&BoardNode> {
        self.board
            .as_ref()?
            .nodes
            .get(*self.canvas_scene.by_id.get(id)?)
    }
}

impl Focusable for AppView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        bracket_frame(
            &self.image_cache,
            &self.sprite_cache,
            cx.entity_id(),
            window,
            cx,
        );
        self.prepare_lightbox_assets(window, cx);
        let empty = self
            .board
            .as_ref()
            .is_none_or(|board| board.nodes.is_empty());
        let overlay_covers_canvas = matches!(self.overlay, Overlay::Gallery | Overlay::Lightbox(_));
        if empty || overlay_covers_canvas {
            self.sync_running_tick(false, cx);
        }
        let mut root = div()
            .image_cache(self.image_cache.clone())
            .id("codex-image-app")
            .accessibility_id("codex-image.application")
            .key_context("CodexImage")
            .role(Role::Application)
            .aria_label(APP_NAME)
            .track_focus(&self.focus)
            .size_full()
            .overflow_hidden()
            .bg(theme::background())
            .on_action(cx.listener(Self::generate))
            .on_action(cx.listener(Self::focus_prompt))
            .on_action(cx.listener(Self::open_boards))
            .on_action(cx.listener(Self::toggle_gallery))
            .on_action(cx.listener(Self::fit_action))
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::reset_zoom))
            .on_action(cx.listener(Self::escape))
            .on_action(cx.listener(Self::branch_hovered))
            .on_action(cx.listener(Self::combine_hovered))
            .on_action(cx.listener(Self::regenerate_hovered))
            .on_action(cx.listener(Self::edit_hovered))
            .on_action(cx.listener(Self::duplicate_hovered))
            .on_action(cx.listener(Self::delete_hovered))
            .on_action(cx.listener(Self::navigate_left))
            .on_action(cx.listener(Self::navigate_right))
            .on_action(cx.listener(Self::navigate_up))
            .on_action(cx.listener(Self::navigate_down))
            .on_action(cx.listener(Self::toggle_compare))
            .on_action(cx.listener(Self::add_attachment))
            .on_action(cx.listener(Self::chat_hovered))
            .on_action(cx.listener(Self::open_settings_action))
            .on_action(cx.listener(Self::quit))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
            .drag_over::<ExternalPaths>(|style, _, _, _| style.border_2());
        root = self.accept_attachment_drops(root, cx);

        if !overlay_covers_canvas {
            if !empty {
                root = root.child(self.render_canvas(window, cx));
            } else {
                root = root.child(self.render_empty(cx));
            }
            root = root.child(self.render_header(cx));
            if let Some(button) = self.render_gallery_button(cx) {
                root = root.child(button);
            }
            root = root.child(self.render_composer(window, cx));
        }
        let boards_open = matches!(self.overlay, Overlay::Boards);
        if self.boards_was_open && !boards_open {
            self.boards_closed_at = Some(std::time::Instant::now());
        }
        self.boards_was_open = boards_open;
        if boards_open {
            self.boards_closed_at = None;
        }
        if let Some(closed_at) = self.boards_closed_at {
            if closed_at.elapsed() < super::overlays::BOARDS_EXIT && !overlay_covers_canvas {
                root = root.child(self.render_boards(window, true, cx));
                window.request_animation_frame();
            } else {
                self.boards_closed_at = None;
            }
        }
        root = match &self.overlay {
            Overlay::None => root,
            Overlay::Boards => root.child(self.render_boards(window, false, cx)),
            Overlay::Gallery => root.child(self.render_gallery(cx)),
            Overlay::Lightbox(lightbox) => root.child(self.render_lightbox(lightbox, window, cx)),
            Overlay::EditNode(edit) => root.child(self.render_edit_prompt(edit, window, cx)),
            Overlay::RenameBoard(_) => root.child(self.render_rename_board(window, cx)),
            Overlay::NodeText(node_id) => root.child(self.render_node_text(node_id, cx)),
            Overlay::Chat(node_id) => root.child(self.render_chat(node_id, window, cx)),
            Overlay::Settings => root.child(self.render_settings(window, cx)),
            Overlay::QuitConfirm => root.child(self.render_quit_confirm(cx)),
        };
        if let Some(toast) = &self.toast {
            root = root.child(self.render_toast(toast, window, cx));
        }
        root
    }
}
