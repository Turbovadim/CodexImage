mod codex;
pub(crate) mod conditioner;
mod models;
mod prompt;

pub use conditioner::run_condition_image_cli;
pub use models::CodexModel;

use crate::manifest::{OutputManifest, absolute_file_path, is_canonical_path_inside};
use crate::model::{
    AttachmentEdit, Board, BoardNode, ChatRole, MAX_ACTIVE_PER_BOARD, NewNodesRequest, NodeStatus,
    StopReason,
};
use crate::settings::Settings;
use crate::storage::{Repository, now_ms};
use anyhow::{Context, Result, bail};
use codex::{CodexInvocation, configure_process_group, kill_process_group, read_tail};
use parking_lot::Mutex;
use prompt::{
    RunOptions, build_chat_prompt, build_node_prompt, selection_recovery_prompt, tail_chars,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(1_200);
/// A new file is imported once two looks this far apart see the same size.
const STABILITY_RECHECK: Duration = Duration::from_millis(300);
const IDLE_TIMEOUT: Duration = Duration::from_secs(20 * 60);
#[cfg(unix)]
const FORCE_KILL_SIGNAL: i32 = libc::SIGKILL;
#[cfg(not(unix))]
const FORCE_KILL_SIGNAL: i32 = 0;
#[cfg(unix)]
const GRACEFUL_TERMINATION_SIGNAL: i32 = libc::SIGTERM;
#[cfg(not(unix))]
const GRACEFUL_TERMINATION_SIGNAL: i32 = 0;

#[derive(Clone)]
pub struct GenerationEngine {
    inner: Arc<EngineInner>,
}

struct EngineInner {
    repository: Repository,
    settings: Settings,
    jobs: Mutex<HashMap<String, Arc<JobControl>>>,
    /// Card conversations, keyed by node id like `jobs`, but separate so a
    /// chat never counts against the board's generation limit or gets stopped
    /// along with the generation it is about.
    chats: Mutex<HashMap<String, Arc<JobControl>>>,
    submission_lock: Mutex<()>,
    codex: OnceLock<CodexInvocation>,
}

struct JobControl {
    board_id: String,
    node_id: String,
    pid: AtomicU32,
    termination: Mutex<Option<Termination>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Termination {
    User,
    AppQuit,
    Deleted,
    Timeout,
    Replaced,
}

impl Termination {
    /// The reason recorded on the node, or `None` when the termination is not
    /// user-visible as a stop (a timeout becomes an error, a replaced job is
    /// finalized by the run that replaced it).
    fn stop_reason(self) -> Option<StopReason> {
        match self {
            Self::User => Some(StopReason::User),
            Self::AppQuit => Some(StopReason::AppQuit),
            Self::Deleted => Some(StopReason::Deleted),
            Self::Timeout | Self::Replaced => None,
        }
    }
}

/// Whether a run must answer with the output manifest. Card conversations
/// answer in prose, so forcing the schema on them would be nonsense.
#[derive(Clone, Copy)]
enum Manifest {
    Required,
    Free,
}

#[derive(Clone, Copy)]
enum Sandbox {
    WorkspaceWrite,
    ReadOnly,
}

impl Sandbox {
    fn as_arg(self) -> &'static str {
        match self {
            Self::WorkspaceWrite => "workspace-write",
            Self::ReadOnly => "read-only",
        }
    }
}

struct Runtime {
    watchers: HashSet<String>,
    sizes: HashMap<PathBuf, u64>,
    seen: HashSet<PathBuf>,
    artifacts: HashMap<PathBuf, String>,
    last_agent_message: Option<String>,
    turn_completed: bool,
    failures: Vec<String>,
    last_activity: Instant,
}

impl Runtime {
    fn new() -> Self {
        Self {
            watchers: HashSet::new(),
            sizes: HashMap::new(),
            seen: HashSet::new(),
            artifacts: HashMap::new(),
            last_agent_message: None,
            turn_completed: false,
            failures: Vec::new(),
            last_activity: Instant::now(),
        }
    }
}

impl GenerationEngine {
    pub fn new(repository: Repository) -> Self {
        let settings = Settings::load(repository.paths().root.join("settings.json"));
        Self {
            inner: Arc::new(EngineInner {
                repository,
                settings,
                jobs: Mutex::new(HashMap::new()),
                chats: Mutex::new(HashMap::new()),
                submission_lock: Mutex::new(()),
                codex: OnceLock::new(),
            }),
        }
    }

    pub fn settings(&self) -> Settings {
        self.inner.settings.clone()
    }

    /// Resolving Codex runs a login shell, which would otherwise delay the
    /// first generation. Call from a background thread at startup.
    pub fn resolve_codex(&self) {
        self.codex_invocation();
    }

    /// The models the installed Codex CLI offers this account. Blocks on a
    /// short-lived `codex app-server`, so call it from a background thread.
    pub fn list_models(&self) -> Result<Vec<CodexModel>> {
        models::list_models(self.codex_invocation())
    }

    fn codex_invocation(&self) -> &CodexInvocation {
        self.inner.codex.get_or_init(CodexInvocation::resolve)
    }

    pub fn repository(&self) -> Repository {
        self.inner.repository.clone()
    }

    pub fn active_count(&self) -> usize {
        self.inner.jobs.lock().len()
    }

    /// Whether any generation or chat is running a Codex process.
    pub fn is_busy(&self) -> bool {
        !self.inner.jobs.lock().is_empty() || !self.inner.chats.lock().is_empty()
    }

    pub fn add_and_start(
        &self,
        board_id: &str,
        request: NewNodesRequest,
    ) -> Result<Vec<BoardNode>> {
        let _submission = self.inner.submission_lock.lock();
        let active_on_board = self
            .inner
            .jobs
            .lock()
            .values()
            .filter(|job| job.board_id == board_id)
            .count();
        let count = request.count.clamp(1, 4);
        if active_on_board + count > MAX_ACTIVE_PER_BOARD {
            bail!("Too many generations running on this board (max {MAX_ACTIVE_PER_BOARD})");
        }
        let nodes = self.inner.repository.add_nodes(board_id, request)?;
        let board = self
            .inner
            .repository
            .board_snapshot(board_id)
            .context("Board not found")?;
        let total = nodes.len();
        for (index, node) in nodes.iter().enumerate() {
            self.start_job(Arc::clone(&board), node.clone(), index, total)?;
        }
        Ok(nodes)
    }

    pub fn regenerate(
        &self,
        board_id: &str,
        node_id: &str,
        prompt: Option<String>,
        aspect: Option<String>,
        attachments: Option<AttachmentEdit>,
    ) -> Result<()> {
        let _submission = self.inner.submission_lock.lock();
        self.stop(node_id, Termination::Replaced, FORCE_KILL_SIGNAL);
        let node = self.inner.repository.regenerate_node(
            board_id,
            node_id,
            prompt,
            aspect,
            attachments,
        )?;
        let board = self
            .inner
            .repository
            .board_snapshot(board_id)
            .context("Board not found")?;
        self.start_job(board, node, 0, 1)
    }

    pub fn stop_node(&self, node_id: &str) {
        self.stop(node_id, Termination::User, GRACEFUL_TERMINATION_SIGNAL);
    }

    pub fn is_chatting(&self, node_id: &str) -> bool {
        self.inner.chats.lock().contains_key(node_id)
    }

    /// Sends one message in a card's conversation. The user's line is stored
    /// before the worker starts, so the transcript shows it immediately and
    /// survives a crash; Codex's reply lands on the node when the turn ends.
    pub fn send_chat(&self, board_id: &str, node_id: &str, message: String) -> Result<()> {
        let message = message.trim().to_owned();
        if message.is_empty() {
            bail!("Empty message");
        }
        if self.inner.chats.lock().contains_key(node_id) {
            bail!("This card is still answering");
        }
        self.inner
            .repository
            .append_chat(board_id, node_id, ChatRole::User, message)?;
        let control = Arc::new(JobControl {
            board_id: board_id.to_owned(),
            node_id: node_id.to_owned(),
            pid: AtomicU32::new(0),
            termination: Mutex::new(None),
        });
        self.inner
            .chats
            .lock()
            .insert(node_id.to_owned(), Arc::clone(&control));
        self.inner.repository.emit_work_changed();
        let engine = self.clone();
        let worker_control = Arc::clone(&control);
        if let Err(error) = thread::Builder::new()
            .name(format!("codex-chat-{}", &node_id[..node_id.len().min(8)]))
            .spawn(move || engine.run_chat(worker_control))
        {
            self.inner.chats.lock().remove(node_id);
            return Err(error).context("failed to start the chat worker");
        }
        Ok(())
    }

    pub fn stop_chat(&self, node_id: &str) {
        let control = self.inner.chats.lock().get(node_id).cloned();
        let Some(control) = control else { return };
        *control.termination.lock() = Some(Termination::User);
        kill_process_group(control.pid.load(Ordering::Acquire), FORCE_KILL_SIGNAL);
    }

    fn run_chat(&self, control: Arc<JobControl>) {
        let outcome = self.run_chat_turn(&control);
        let stopped = control.termination.lock().is_some();
        let reply = match outcome {
            Ok(Some(reply)) => Some((ChatRole::Agent, reply)),
            Ok(None) if stopped => None,
            Ok(None) => Some((
                ChatRole::Error,
                "Codex ended the turn without answering.".to_owned(),
            )),
            Err(error) => Some((ChatRole::Error, format!("{error:#}"))),
        };
        if let Some((role, text)) = reply {
            let _ =
                self.inner
                    .repository
                    .append_chat(&control.board_id, &control.node_id, role, text);
        }
        self.inner
            .repository
            .emit_activity(chat_activity_key(&control.node_id), String::new());
        let mut chats = self.inner.chats.lock();
        if chats
            .get(&control.node_id)
            .is_some_and(|current| Arc::ptr_eq(current, &control))
        {
            chats.remove(&control.node_id);
            drop(chats);
            self.inner.repository.emit_work_changed();
        }
    }

    /// Runs one read-only Codex turn over the card's context and transcript,
    /// returning the agent's prose answer.
    fn run_chat_turn(&self, control: &Arc<JobControl>) -> Result<Option<String>> {
        let board = self
            .inner
            .repository
            .board_snapshot(&control.board_id)
            .context("Board not found")?;
        let node = board
            .nodes
            .iter()
            .find(|node| node.id == control.node_id)
            .context("Card not found")?;
        let workspace = self.inner.repository.paths().workspaces.join(&board.id);
        fs::create_dir_all(&workspace)?;
        let prompt = build_chat_prompt(&self.inner.repository, &board, node);
        let mut child = self
            .codex_exec(Sandbox::ReadOnly, &workspace, prompt, Manifest::Free)
            .spawn()
            .with_context(|| {
                format!(
                    "Failed to launch {}",
                    self.codex_invocation().executable.display()
                )
            })?;
        control.pid.store(child.id(), Ordering::Release);
        if control.termination.lock().is_some() {
            kill_process_group(child.id(), FORCE_KILL_SIGNAL);
        }
        let stdout = child
            .stdout
            .take()
            .context("Codex stdout was unavailable")?;
        let stderr = child
            .stderr
            .take()
            .context("Codex stderr was unavailable")?;
        let stderr_thread = thread::spawn(move || read_tail(stderr, 4 * 1024));
        let mut reply = None;
        let mut failure = None;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match event.get("type").and_then(Value::as_str) {
                Some("item.completed") => match event.pointer("/item/type").and_then(Value::as_str)
                {
                    Some("agent_message") => {
                        reply = event
                            .pointer("/item/text")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                    }
                    Some("reasoning") => {
                        if let Some(text) = event.pointer("/item/text").and_then(Value::as_str) {
                            self.inner.repository.emit_activity(
                                chat_activity_key(&control.node_id),
                                tail_chars(text.lines().next().unwrap_or_default(), 140),
                            );
                        }
                    }
                    _ => {}
                },
                Some("turn.failed") | Some("error") => {
                    failure = event
                        .pointer("/error/message")
                        .or_else(|| event.get("message"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                _ => {}
            }
        }
        let status = child.wait()?;
        let stderr_tail = stderr_thread.join().unwrap_or_default();
        if control.termination.lock().is_some() {
            return Ok(None);
        }
        if let Some(reply) = reply.filter(|reply| !reply.trim().is_empty()) {
            return Ok(Some(reply.trim().to_owned()));
        }
        if let Some(failure) = failure {
            bail!(failure);
        }
        if !status.success() {
            bail!(if stderr_tail.trim().is_empty() {
                format!("codex exited with {status}")
            } else {
                tail_chars(stderr_tail.trim(), 1_000)
            });
        }
        Ok(None)
    }

    pub fn delete_subtree(&self, board_id: &str, node_id: &str) -> Result<(Vec<String>, String)> {
        let (ids, undo_id) = self.inner.repository.delete_subtree(board_id, node_id)?;
        for id in &ids {
            self.stop(id, Termination::Deleted, FORCE_KILL_SIGNAL);
            self.stop_chat(id);
        }
        Ok((ids, undo_id))
    }

    pub fn delete_board(&self, board_id: &str) -> Result<()> {
        let ids: Vec<_> = self
            .inner
            .jobs
            .lock()
            .values()
            .chain(self.inner.chats.lock().values())
            .filter(|job| job.board_id == board_id)
            .map(|job| job.node_id.clone())
            .collect();
        for id in ids {
            self.stop(&id, Termination::Deleted, FORCE_KILL_SIGNAL);
            self.stop_chat(&id);
        }
        self.inner.repository.delete_board(board_id)
    }

    pub fn stop_all_for_quit(&self) {
        let ids: Vec<_> = self.inner.jobs.lock().keys().cloned().collect();
        for id in ids {
            self.stop(&id, Termination::AppQuit, FORCE_KILL_SIGNAL);
        }
        let chats: Vec<_> = self.inner.chats.lock().keys().cloned().collect();
        for id in chats {
            self.stop_chat(&id);
        }
        self.inner.repository.flush();
    }

    fn start_job(
        &self,
        board: Arc<Board>,
        node: BoardNode,
        index: usize,
        count: usize,
    ) -> Result<()> {
        let node_id = node.id.clone();
        let control = Arc::new(JobControl {
            board_id: board.id.clone(),
            node_id: node_id.clone(),
            pid: AtomicU32::new(0),
            termination: Mutex::new(None),
        });
        self.inner
            .jobs
            .lock()
            .insert(node_id.clone(), control.clone());
        self.inner.repository.emit_work_changed();
        let engine = self.clone();
        let worker_control = control.clone();
        if let Err(error) = thread::Builder::new()
            .name(format!(
                "codex-generation-{}",
                &node_id[..node_id.len().min(8)]
            ))
            .spawn(move || engine.run_job(board, node, worker_control, index, count))
        {
            self.finish_control(&control);
            return Err(error).context("failed to start generation worker");
        }
        Ok(())
    }

    fn run_job(
        &self,
        board: Arc<Board>,
        node: BoardNode,
        control: Arc<JobControl>,
        index: usize,
        count: usize,
    ) {
        if let Err(error) = self.run_job_inner(&board, &node, &control, index, count)
            && self.is_current(&control)
        {
            let message = error.to_string();
            let _ = self
                .inner
                .repository
                .mutate_node(&board.id, &node.id, |node| {
                    if node.status == NodeStatus::Running {
                        node.status = NodeStatus::Error;
                        node.error = Some(message);
                        node.finished_at = Some(now_ms());
                    }
                });
        }
        self.finish_control(&control);
    }

    fn run_job_inner(
        &self,
        board: &Board,
        node: &BoardNode,
        control: &Arc<JobControl>,
        index: usize,
        count: usize,
    ) -> Result<()> {
        if control.termination.lock().is_some() {
            return self.finalize(board, node, control, &mut Runtime::new());
        }
        let workspace = self.inner.repository.paths().workspaces.join(&board.id);
        fs::create_dir_all(&workspace)?;
        let source_paths: Vec<_> = node
            .source_images
            .iter()
            .filter_map(|url| self.inner.repository.image_path(&board.id, url))
            .filter(|path| path.exists())
            .collect();
        // Only this run reads the prepared inputs. Keep them through finalize
        // and release them on every return, including cancellation and errors.
        let scratch = tempfile::Builder::new()
            .prefix("reingest-")
            .tempdir_in(&workspace)
            .ok();
        let source_paths = match &scratch {
            Some(dir) => conditioner::prepare_source_images(&source_paths, dir.path()),
            None => source_paths,
        };
        let same_run_conditioner = if conditioner::enabled() {
            same_run_conditioner_executable().and_then(|executable| {
                let directory = scratch.as_ref()?.path().join("same-run");
                fs::create_dir_all(&directory)
                    .ok()
                    .map(|()| (executable, directory))
            })
        } else {
            None
        };
        if control.termination.lock().is_some() {
            return self.finalize(board, node, control, &mut Runtime::new());
        }
        let prompt = build_node_prompt(
            &self.inner.repository,
            board,
            node,
            &source_paths,
            RunOptions {
                conditioner: same_run_conditioner
                    .as_ref()
                    .map(|(executable, directory)| (executable.as_path(), directory.as_path())),
                lineage_refs: self.inner.settings.get().lineage_refs,
                take: index,
                takes: count,
            },
        );
        let mut child = self
            .codex_exec(
                Sandbox::WorkspaceWrite,
                &workspace,
                prompt,
                Manifest::Required,
            )
            .spawn()
            .with_context(|| {
                format!(
                    "Failed to launch {}",
                    self.codex_invocation().executable.display()
                )
            })?;
        control.pid.store(child.id(), Ordering::Release);
        if control.termination.lock().is_some() {
            kill_process_group(child.id(), FORCE_KILL_SIGNAL);
        }
        let stdout = child
            .stdout
            .take()
            .context("Codex stdout was unavailable")?;
        let stderr = child
            .stderr
            .take()
            .context("Codex stderr was unavailable")?;
        let (line_tx, line_rx) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if line_tx.send(line).is_err() {
                    break;
                }
            }
        });
        let stderr_thread = thread::spawn(move || read_tail(stderr, 4 * 1024));
        let mut log = BufWriter::with_capacity(
            64 * 1024,
            OpenOptions::new().create(true).append(true).open(
                self.inner
                    .repository
                    .paths()
                    .logs
                    .join(format!("{}.jsonl", board.id)),
            )?,
        );
        let mut runtime = Runtime::new();
        let mut last_poll = Instant::now();
        let mut stdout_open = true;
        let mut log_dirty = false;
        let exit_status = loop {
            // A file awaiting its second look is checked again promptly, so an
            // image shows up right after Codex writes it.
            let poll_interval = if runtime.sizes.is_empty() {
                POLL_INTERVAL
            } else {
                STABILITY_RECHECK
            };
            let wait = poll_interval.saturating_sub(last_poll.elapsed());
            if stdout_open {
                match line_rx.recv_timeout(wait) {
                    Ok(line) => {
                        runtime.last_activity = Instant::now();
                        writeln!(log, "{line}")?;
                        log_dirty = true;
                        self.handle_event(board, node, &mut runtime, &line);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => stdout_open = false,
                }
            } else if !wait.is_zero() {
                // A process normally closes stdout as it exits. If it closes
                // the pipe early, retain cancellation and timeout checks
                // without spinning a CPU core.
                thread::sleep(wait.min(Duration::from_millis(80)));
            }
            while let Ok(line) = line_rx.try_recv() {
                runtime.last_activity = Instant::now();
                writeln!(log, "{line}")?;
                log_dirty = true;
                self.handle_event(board, node, &mut runtime, &line);
            }
            if last_poll.elapsed() >= poll_interval {
                // Keep logs externally observable without turning the 64 KiB
                // buffer back into one write syscall per streamed JSON line.
                if log_dirty {
                    log.flush()?;
                    log_dirty = false;
                }
                if self.collect_images(board, node, control, &mut runtime)? {
                    runtime.last_activity = Instant::now();
                }
                last_poll = Instant::now();
            }
            if control.termination.lock().is_none()
                && runtime.last_activity.elapsed() >= IDLE_TIMEOUT
            {
                *control.termination.lock() = Some(Termination::Timeout);
                kill_process_group(control.pid.load(Ordering::Acquire), FORCE_KILL_SIGNAL);
            }
            if let Some(status) = child.try_wait()? {
                break status;
            }
        };
        let _ = stdout_thread.join();
        while let Ok(line) = line_rx.try_recv() {
            writeln!(log, "{line}")?;
            self.handle_event(board, node, &mut runtime, &line);
        }
        log.flush()?;
        let stderr_tail = stderr_thread.join().unwrap_or_default();
        if !exit_status.success() && control.termination.lock().is_none() {
            runtime.failures.push(if stderr_tail.trim().is_empty() {
                format!("codex exited with {exit_status}")
            } else {
                tail_chars(stderr_tail.trim(), 1_000)
            });
        }

        let _ = self.collect_images(board, node, control, &mut runtime);
        if !runtime.sizes.is_empty() {
            thread::sleep(STABILITY_RECHECK);
            let _ = self.collect_images(board, node, control, &mut runtime);
        }
        if !self.is_current(control) {
            return Ok(());
        }
        self.finalize(board, node, control, &mut runtime)
    }

    fn handle_event(&self, board: &Board, node: &BoardNode, runtime: &mut Runtime, line: &str) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match event.get("type").and_then(Value::as_str) {
            Some("thread.started") => {
                if let Some(thread_id) = event.get("thread_id").and_then(Value::as_str) {
                    runtime.watchers.insert(thread_id.to_owned());
                }
            }
            Some("item.completed") => {
                let Some(item) = event.get("item") else {
                    return;
                };
                match item.get("type").and_then(Value::as_str) {
                    Some("agent_message") => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            runtime.last_agent_message = Some(text.to_owned());
                        }
                    }
                    Some("reasoning") => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            self.inner.repository.emit_activity(
                                &node.id,
                                tail_chars(text.lines().next().unwrap_or_default(), 140),
                            );
                        }
                    }
                    Some("command_execution") => {
                        if let Some(command) = item.get("command").and_then(Value::as_str) {
                            self.inner.repository.emit_activity(
                                &node.id,
                                format!("Running: {}", tail_chars(command, 140)),
                            );
                        }
                    }
                    _ => {}
                }
            }
            Some("turn.completed") => {
                runtime.turn_completed = true;
                if let Some(usage) = event.get("usage").and_then(Value::as_object) {
                    let _ = self
                        .inner
                        .repository
                        .mutate_node(&board.id, &node.id, |node| {
                            let totals = node.usage.get_or_insert_with(Default::default);
                            for (key, value) in usage {
                                if let Some(value) = value.as_u64() {
                                    *totals.entry(key.clone()).or_default() += value;
                                }
                            }
                        });
                }
            }
            Some("turn.failed") | Some("error") => {
                let message = event
                    .pointer("/error/message")
                    .or_else(|| event.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Generation failed");
                runtime.failures.push(message.to_owned());
            }
            _ => {}
        }
    }

    fn collect_images(
        &self,
        board: &Board,
        node: &BoardNode,
        control: &Arc<JobControl>,
        runtime: &mut Runtime,
    ) -> Result<bool> {
        if !self.is_current(control) {
            return Ok(false);
        }
        let mut changed = false;
        for thread_id in &runtime.watchers {
            let directory = self
                .inner
                .repository
                .paths()
                .generated_images
                .join(thread_id);
            let Ok(canonical_directory) = directory.canonicalize() else {
                continue;
            };
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if runtime.seen.contains(&path) {
                    continue;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if !metadata.is_file() || metadata.len() == 0 {
                    continue;
                }
                if image::ImageFormat::from_path(&path).is_err() {
                    continue;
                }
                match runtime.sizes.get_mut(&path) {
                    Some(previous) if *previous == metadata.len() => {}
                    Some(previous) => {
                        *previous = metadata.len();
                        continue;
                    }
                    None => {
                        runtime.sizes.insert(path.clone(), metadata.len());
                        continue;
                    }
                }
                let canonical = path.canonicalize()?;
                if !is_canonical_path_inside(&canonical_directory, &canonical) {
                    // Settled as unusable; a lingering size would keep the
                    // fast recheck running for the rest of the job.
                    runtime.sizes.remove(&path);
                    runtime.seen.insert(path);
                    continue;
                }
                let url = self
                    .inner
                    .repository
                    .import_generated(&board.id, &canonical)?;
                runtime.sizes.remove(&path);
                runtime.seen.insert(path);
                runtime.artifacts.insert(canonical, url.clone());
                self.inner
                    .repository
                    .mutate_node(&board.id, &node.id, |node| {
                        if !node.attempts.contains(&url) {
                            node.attempts.push(url.clone());
                        }
                    })?;
                changed = true;
            }
        }
        Ok(changed)
    }

    fn finalize(
        &self,
        board: &Board,
        node: &BoardNode,
        control: &Arc<JobControl>,
        runtime: &mut Runtime,
    ) -> Result<()> {
        let termination = *control.termination.lock();
        // A replaced job is finalized by the run that replaced it.
        if termination == Some(Termination::Replaced) {
            return Ok(());
        }
        // Keep whatever text the agent produced so it stays visible even when
        // the run failed, timed out, or was stopped: the manifest summary when
        // the message parses, the raw message otherwise.
        if let Some(message) = runtime.last_agent_message.as_deref() {
            let text = match crate::manifest::parse(message) {
                Ok(manifest) => manifest.summary,
                Err(_) => message.trim().chars().take(20_000).collect(),
            };
            if !text.is_empty() {
                self.inner
                    .repository
                    .mutate_node(&board.id, &node.id, |node| {
                        if node.status == NodeStatus::Running {
                            node.text = text;
                        }
                    })?;
            }
        }
        if let Some(termination) = termination {
            if let Some(reason) = termination.stop_reason() {
                return self
                    .inner
                    .repository
                    .mark_stopped(&board.id, &node.id, reason);
            }
            return self.record_timeout(board, node);
        }

        let generation_failure = runtime.failures.first().cloned();
        let mut manifest = runtime
            .turn_completed
            .then_some(runtime.last_agent_message.as_deref())
            .flatten()
            .and_then(|message| crate::manifest::parse(message).ok())
            .filter(|manifest| !manifest.outputs.is_empty() || runtime.artifacts.is_empty());

        if manifest.is_none() && !runtime.artifacts.is_empty() {
            self.inner.repository.emit_activity(
                &node.id,
                format!("Finalizing {} generated images", runtime.artifacts.len()),
            );
            manifest = self
                .recover_selection(board, node, control, runtime, generation_failure.as_deref())
                .ok()
                .flatten();
        }

        let mut error = None;
        if let Some(manifest) = manifest {
            if let Err(apply_error) = self.apply_manifest(board, node, runtime, &manifest) {
                error = Some(format!("Automatic final selection failed: {apply_error}"));
            } else if !manifest.complete {
                error = Some(if manifest.summary.is_empty() {
                    "Only part of the requested output set was completed.".into()
                } else {
                    manifest.summary.clone()
                });
            }
        } else {
            error = Some(generation_failure.unwrap_or_else(|| {
                if runtime.artifacts.is_empty() {
                    "Generation failed before producing an image.".into()
                } else {
                    format!(
                        "Automatic final selection failed; {} generated image(s) remain unfinalized.",
                        runtime.artifacts.len()
                    )
                }
            }));
        }
        self.inner
            .repository
            .mutate_node(&board.id, &node.id, |node| {
                if node.status != NodeStatus::Running {
                    return;
                }
                node.status = if error.is_some() {
                    NodeStatus::Error
                } else {
                    NodeStatus::Done
                };
                node.error = error;
                node.finished_at = Some(now_ms());
            })?;
        Ok(())
    }

    fn record_timeout(&self, board: &Board, node: &BoardNode) -> Result<()> {
        self.inner
            .repository
            .mutate_node(&board.id, &node.id, |node| {
                let attempts = node.attempts.len();
                node.status = NodeStatus::Error;
                node.error = Some(format!(
                    "No generation activity for 20 minutes. {}",
                    if attempts == 0 {
                        "No images were generated.".to_owned()
                    } else {
                        format!("{attempts} unfinalized image(s) were saved before the timeout.")
                    }
                ));
                node.finished_at = Some(now_ms());
            })?;
        Ok(())
    }

    fn apply_manifest(
        &self,
        board: &Board,
        node: &BoardNode,
        runtime: &mut Runtime,
        manifest: &OutputManifest,
    ) -> Result<()> {
        let mut images = Vec::new();
        let mut labels = Vec::new();
        let watcher_directories: Vec<_> = runtime
            .watchers
            .iter()
            .filter_map(|thread_id| {
                self.inner
                    .repository
                    .paths()
                    .generated_images
                    .join(thread_id)
                    .canonicalize()
                    .ok()
            })
            .collect();
        for output in &manifest.outputs {
            let canonical = absolute_file_path(&output.path)?.canonicalize()?;
            if !watcher_directories
                .iter()
                .any(|directory| is_canonical_path_inside(directory, &canonical))
            {
                bail!("a selected image was not generated by this run");
            }
            let url = match runtime.artifacts.get(&canonical) {
                Some(url) => url.clone(),
                None => {
                    let url = self
                        .inner
                        .repository
                        .import_generated(&board.id, &canonical)?;
                    runtime.artifacts.insert(canonical, url.clone());
                    url
                }
            };
            images.push(url);
            labels.push(output.label.clone());
        }
        self.inner
            .repository
            .mutate_node(&board.id, &node.id, |node| {
                node.images = images;
                node.image_labels = labels;
                node.text = manifest.summary.clone();
            })?;
        Ok(())
    }

    fn recover_selection(
        &self,
        board: &Board,
        node: &BoardNode,
        control: &Arc<JobControl>,
        runtime: &Runtime,
        failure: Option<&str>,
    ) -> Result<Option<OutputManifest>> {
        if !self.is_current(control) {
            return Ok(None);
        }
        let workspace = self.inner.repository.paths().workspaces.join(&board.id);
        let prompt = selection_recovery_prompt(node, runtime.artifacts.keys(), failure);
        let child = self
            .codex_exec(Sandbox::ReadOnly, &workspace, prompt, Manifest::Required)
            .spawn()?;
        control.pid.store(child.id(), Ordering::Release);
        let output = child.wait_with_output()?;
        if control.termination.lock().is_some() {
            return Ok(None);
        }
        if !output.status.success() {
            return Ok(None);
        }
        let mut last_message = None;
        let mut completed = false;
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if event.get("type").and_then(Value::as_str) == Some("turn.completed") {
                completed = true;
            }
            if event.get("type").and_then(Value::as_str) == Some("item.completed")
                && event.pointer("/item/type").and_then(Value::as_str) == Some("agent_message")
            {
                last_message = event
                    .pointer("/item/text")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
        Ok(if completed {
            last_message.and_then(|message| crate::manifest::parse(&message).ok())
        } else {
            None
        })
    }

    /// Builds a `codex exec` invocation that streams JSON events for `prompt`
    /// from within `workspace`, in its own process group so the whole job tree
    /// can be signalled at once. The model and reasoning effort come from the
    /// app's own settings, so they never depend on the user's CLI config.
    fn codex_exec(
        &self,
        sandbox: Sandbox,
        workspace: &Path,
        prompt: String,
        manifest: Manifest,
    ) -> Command {
        let settings = self.inner.settings.get();
        let mut command = self.codex_invocation().command();
        command
            .arg("exec")
            // The app keeps its own history; avoid duplicate Codex session files.
            .arg("--ephemeral")
            .arg("-s")
            .arg(sandbox.as_arg())
            .arg("-C")
            .arg(workspace)
            .arg("--json");
        if !settings.model.is_empty() {
            command.arg("-m").arg(&settings.model);
        }
        if !settings.reasoning_effort.is_empty() {
            command.arg("-c").arg(format!(
                "model_reasoning_effort=\"{}\"",
                settings.reasoning_effort
            ));
        }
        if matches!(manifest, Manifest::Required) {
            command
                .arg("--output-schema")
                .arg(&self.inner.repository.paths().output_schema);
        }
        command
            .arg("--skip-git-repo-check")
            .arg(prompt)
            .current_dir(workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_process_group(&mut command);
        command
    }

    fn is_current(&self, control: &Arc<JobControl>) -> bool {
        self.inner
            .jobs
            .lock()
            .get(&control.node_id)
            .is_some_and(|current| Arc::ptr_eq(current, control))
    }

    fn finish_control(&self, control: &Arc<JobControl>) {
        control.pid.store(0, Ordering::Release);
        let mut jobs = self.inner.jobs.lock();
        if jobs
            .get(&control.node_id)
            .is_some_and(|current| Arc::ptr_eq(current, control))
        {
            jobs.remove(&control.node_id);
            drop(jobs);
            self.inner.repository.emit_work_changed();
        }
    }

    fn stop(&self, node_id: &str, reason: Termination, signal: i32) {
        let control = self.inner.jobs.lock().get(node_id).cloned();
        let Some(control) = control else { return };
        *control.termination.lock() = Some(reason);
        let pid = control.pid.load(Ordering::Acquire);
        kill_process_group(pid, signal);
        #[cfg(unix)]
        if signal == GRACEFUL_TERMINATION_SIGNAL {
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(3));
                if control.pid.load(Ordering::Acquire) != 0 {
                    kill_process_group(control.pid.load(Ordering::Acquire), FORCE_KILL_SIGNAL);
                }
            });
        }
    }
}

/// Chat progress is reported under its own activity key so a card's running
/// status line never shows what a conversation about it is thinking.
pub fn chat_activity_key(node_id: &str) -> String {
    format!("chat:{node_id}")
}

/// Binary that Codex shells out to for same-run conditioning. Windows cannot
/// use the app binary: neither cmd nor PowerShell waits for a GUI-subsystem
/// process, so conditioning has to run through the console companion, and
/// same-run conditioning stays off when that companion is not installed.
fn same_run_conditioner_executable() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    #[cfg(target_os = "linux")]
    let executable = live_executable_path(executable);
    if !cfg!(target_os = "windows") {
        return Some(executable);
    }
    let companion = executable.with_file_name("codex-image-condition.exe");
    companion.is_file().then_some(companion)
}

/// Linux reports `/proc/self/exe` as `<path> (deleted)` once the running binary
/// is replaced on disk (a rebuild or package upgrade). Codex runs the
/// conditioner by path, so point it at the replacement installed there.
#[cfg(target_os = "linux")]
fn live_executable_path(executable: PathBuf) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let bytes = executable.as_os_str().as_bytes();
    match bytes.strip_suffix(b" (deleted)") {
        Some(original) => {
            let original = PathBuf::from(std::ffi::OsStr::from_bytes(original));
            if original.is_file() {
                original
            } else {
                executable
            }
        }
        None => executable,
    }
}

#[cfg(test)]
mod tests {
    use super::{GenerationEngine, JobControl, Termination};
    use crate::model::{NewNodesRequest, NodeStatus, StopReason};
    use crate::storage::{DataPaths, Repository};
    use async_channel::unbounded;
    use parking_lot::Mutex;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;
    use tempfile::TempDir;

    #[test]
    fn cancellation_before_spawn_finishes_the_node_without_launching_codex() {
        let directory = TempDir::new().unwrap();
        let generated = directory.path().join("generated");
        std::fs::create_dir_all(&generated).unwrap();
        let (sender, _receiver) = unbounded();
        let repository = Repository::open_at(
            DataPaths::at(directory.path().join("data"), generated),
            sender,
        )
        .unwrap();
        let board = repository.create_board().unwrap();
        let node = repository
            .add_nodes(
                &board.id,
                NewNodesRequest {
                    prompt: "test".into(),
                    parent_id: None,
                    merged_from: Vec::new(),
                    source_images: None,
                    aspect: "auto".into(),
                    count: 1,
                    attachment_paths: Vec::new(),
                    attachment_urls: Vec::new(),
                    position: None,
                },
            )
            .unwrap()
            .remove(0);
        let board = repository.board(&board.id).unwrap();
        let engine = GenerationEngine::new(repository.clone());
        let control = Arc::new(JobControl {
            board_id: board.id.clone(),
            node_id: node.id.clone(),
            pid: AtomicU32::new(0),
            termination: Mutex::new(Some(Termination::User)),
        });

        engine.run_job_inner(&board, &node, &control, 0, 1).unwrap();

        let stopped = repository.node(&board.id, &node.id).unwrap();
        assert_eq!(stopped.status, NodeStatus::Stopped);
        assert_eq!(stopped.stop_reason, Some(StopReason::User));
    }
}
