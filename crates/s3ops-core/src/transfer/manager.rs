//! Task queue (TRF-1, TRF-2, TRF-4, TRF-8): owns every task, runs uploads and downloads in two
//! lanes with their own `concurrent_files` and bandwidth limit, applies Pause/Resume/Cancel/Retry,
//! journals downloads (TRF-6) and reports progress at ≤ 10 Hz.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::body::RateLimiter;
use super::conflict::{Claims, Conflicts};
use super::copy::ObjectCopy;
use super::delete::Deletion;
use super::download::{Download, part_path};
use super::journal::{Journal, NewTask, Progress, Stored};
use super::plan::{CopyEntry, DownloadEntry, UploadEntry};
use super::upload::Upload;
use super::{
    ConflictChoice, CopyTarget, Failure, LogLevel, TaskAction, TaskAllAction, TaskId, TaskInfo, TaskKind, TaskState,
};
use crate::events::Event;
use crate::s3::S3Session;

pub(crate) type Sink = Arc<dyn Fn(Event) + Send + Sync>;

const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const SPEED_WINDOW: Duration = Duration::from_secs(5);

pub(crate) enum Msg {
    /// The active account changed; restored downloads of that account run with this session.
    Session(Option<Arc<S3Session>>),
    Enqueue {
        session: Arc<S3Session>,
        bucket: String,
        entries: Vec<UploadEntry>,
    },
    EnqueueDownloads {
        session: Arc<S3Session>,
        bucket: String,
        entries: Vec<DownloadEntry>,
    },
    /// Server-side copies (or moves) within one bucket; the same-bucket rule is checked before.
    EnqueueCopies {
        session: Arc<S3Session>,
        bucket: String,
        entries: Vec<CopyEntry>,
        as_move: bool,
    },
    /// Delete tasks: each key on its own; a folder key ends in `/`.
    EnqueueDeletes {
        session: Arc<S3Session>,
        bucket: String,
        keys: Vec<String>,
    },
    Ctl(TaskId, TaskAction),
    CtlAll(TaskAllAction),
    Finished {
        id: TaskId,
        result: Result<(), Failure>,
    },
    /// A worker found its target taken and waits for a decision (TRF-9).
    Conflict {
        id: TaskId,
        path: String,
        reply: oneshot::Sender<ConflictChoice>,
    },
    Resolve {
        prompt_id: u64,
        choice: ConflictChoice,
        apply_all: bool,
    },
    /// A worker renamed its target (already claimed by the worker).
    Renamed {
        id: TaskId,
        key: Option<String>,
        path: Option<PathBuf>,
    },
}

/// A conflict waiting for the user.
struct Prompt {
    id: u64,
    batch: u64,
    kind: TaskKind,
    path: String,
    reply: oneshot::Sender<ConflictChoice>,
}

#[derive(Clone)]
pub(crate) struct ManagerHandle {
    tx: mpsc::UnboundedSender<Msg>,
}

impl ManagerHandle {
    pub fn send(&self, msg: Msg) {
        let _ = self.tx.send(msg);
    }
}

/// Journal state restored at startup.
pub(crate) struct Restored {
    pub journal: Journal,
    pub tasks: Vec<Stored>,
    pub next_id: TaskId,
}

struct Entry {
    info: TaskInfo,
    account_id: Uuid,
    /// Session the task was queued with; `None` for downloads restored from the journal.
    session: Option<Arc<S3Session>>,
    state: TaskState,
    progress: Arc<AtomicU64>,
    /// `Some` while a worker for this task is alive (it may still be aborting after Pause).
    worker: Option<CancellationToken>,
    samples: VecDeque<(Instant, u64)>,
    /// Downloads only: object version and finished chunks.
    download: Option<Arc<Mutex<Progress>>>,
    /// Enqueue command the task came from; "Apply to all" answers a whole batch.
    batch: u64,
}

/// One FIFO queue with its own concurrency and bandwidth limit.
struct Lane {
    queue: VecDeque<TaskId>,
    running: usize,
    max_running: usize,
    limit_kibps: u32,
    limiter: Option<Arc<RateLimiter>>,
}

impl Lane {
    fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            running: 0,
            max_running: 1,
            limit_kibps: 0,
            limiter: None,
        }
    }

    /// Applies settings to files started from now on (SET-1).
    fn configure(&mut self, concurrent_files: u32, limit_kibps: u32) {
        self.max_running = concurrent_files.max(1) as usize;
        if limit_kibps != self.limit_kibps {
            self.limit_kibps = limit_kibps;
            self.limiter = RateLimiter::new(limit_kibps);
        }
    }
}

fn lane(kind: TaskKind) -> usize {
    match kind {
        TaskKind::Upload => 0,
        TaskKind::Download => 1,
        TaskKind::Copy | TaskKind::Move => 2,
        TaskKind::Delete => 3,
    }
}

pub(crate) struct Manager {
    tasks: BTreeMap<TaskId, Entry>,
    lanes: [Lane; 4],
    active: Option<Arc<S3Session>>,
    next_id: TaskId,
    journal: Option<Journal>,
    claims: Arc<Claims>,
    next_batch: u64,
    /// Batches answered with "Apply to all".
    batch_choice: HashMap<u64, ConflictChoice>,
    /// Front prompt is the one shown while `showing` is set.
    prompts: VecDeque<Prompt>,
    showing: Option<u64>,
    next_prompt: u64,
    sink: Sink,
    tx: mpsc::UnboundedSender<Msg>,
}

impl Manager {
    /// Starts the manager on the current tokio runtime with the downloads restored from the
    /// journal (Paused or Failed).
    pub fn spawn(sink: Sink, restored: Option<Restored>) -> ManagerHandle {
        let (tx, rx) = mpsc::unbounded_channel();
        let (journal, stored, next_id) = match restored {
            Some(r) => (Some(r.journal), r.tasks, r.next_id),
            None => (None, Vec::new(), 1),
        };
        let mut manager = Self {
            tasks: BTreeMap::new(),
            lanes: [Lane::new(), Lane::new(), Lane::new(), Lane::new()],
            active: None,
            next_id,
            journal,
            claims: Arc::default(),
            next_batch: 1,
            batch_choice: HashMap::new(),
            prompts: VecDeque::new(),
            showing: None,
            next_prompt: 1,
            sink,
            tx: tx.clone(),
        };
        for s in stored {
            manager.restore(s);
        }
        tokio::spawn(manager.run(rx));
        ManagerHandle { tx }
    }

    fn restore(&mut self, s: Stored) {
        let info = TaskInfo {
            id: s.id,
            kind: TaskKind::Download,
            bucket: s.bucket,
            key: s.key,
            local_path: s.local_path,
            size: s.size,
            dest: None,
        };
        let done = s.progress.done_bytes();
        self.claims.claim_path(&info.local_path);
        let batch = self.take_batch();
        self.emit(Event::TaskAdded(info.clone()));
        self.emit(Event::TaskState {
            id: s.id,
            state: s.state,
            error: s.error,
        });
        self.emit(Event::TaskProgress {
            id: s.id,
            bytes_done: done,
            speed: 0.0,
        });
        self.tasks.insert(
            s.id,
            Entry {
                info,
                account_id: s.account_id,
                session: None,
                state: s.state,
                progress: Arc::new(AtomicU64::new(done)),
                worker: None,
                samples: VecDeque::new(),
                download: Some(Arc::new(Mutex::new(s.progress))),
                batch,
            },
        );
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Msg>) {
        let mut tick = tokio::time::interval(PROGRESS_INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(msg) => self.handle(msg),
                    None => break,
                },
                _ = tick.tick(), if self.lanes.iter().any(|l| l.running > 0) => self.report_progress(),
            }
        }
    }

    fn emit(&self, event: Event) {
        (self.sink)(event);
    }

    fn log(&self, level: LogLevel, message: String) {
        self.emit(Event::Log { level, message });
    }

    /// Every state change is logged (LOG-1).
    fn set_state(&mut self, id: TaskId, state: TaskState, error: Option<String>) {
        let Some(entry) = self.tasks.get_mut(&id) else { return };
        entry.state = state;
        let kind = entry.info.kind;
        let message = format!("{kind:?} {}: {state:?}", entry.info.key);
        if kind == TaskKind::Download
            && let Some(j) = &self.journal
        {
            j.state(id, state, error.clone());
        }
        self.log(LogLevel::Info, message);
        self.emit(Event::TaskState { id, state, error });
    }

    fn configure(&mut self, session: &S3Session) {
        let s = session.settings();
        self.lanes[0].configure(s.upload.concurrent_files, s.network.upload_limit_kibps);
        self.lanes[1].configure(s.download.concurrent_files, s.network.download_limit_kibps);
        // Server-side copies and deletes move no data through this machine: concurrency only.
        self.lanes[2].configure(s.upload.concurrent_files, 0);
        self.lanes[3].configure(s.upload.concurrent_files, 0);
    }

    fn add(&mut self, info: TaskInfo, session: &Arc<S3Session>, download: Option<Progress>, batch: u64) {
        let id = info.id;
        self.log(LogLevel::Info, format!("{:?} {}: Queued", info.kind, info.key));
        self.emit(Event::TaskAdded(info.clone()));
        self.lanes[lane(info.kind)].queue.push_back(id);
        self.tasks.insert(
            id,
            Entry {
                info,
                account_id: session.account().id,
                session: Some(session.clone()),
                state: TaskState::Queued,
                progress: Arc::default(),
                worker: None,
                samples: VecDeque::new(),
                download: download.map(|p| Arc::new(Mutex::new(p))),
                batch,
            },
        );
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Session(session) => {
                if let Some(s) = &session {
                    self.configure(s);
                }
                self.active = session;
            }
            Msg::Enqueue {
                session,
                bucket,
                entries,
            } => {
                self.configure(&session);
                let batch = self.take_batch();
                for e in entries {
                    self.claims.claim_key(&bucket, &e.key);
                    let info = TaskInfo {
                        id: self.take_id(),
                        kind: TaskKind::Upload,
                        bucket: bucket.clone(),
                        key: e.key,
                        local_path: e.path,
                        size: e.size,
                        dest: None,
                    };
                    self.add(info, &session, None, batch);
                }
            }
            Msg::EnqueueDownloads {
                session,
                bucket,
                entries,
            } => {
                self.configure(&session);
                let batch = self.take_batch();
                for e in entries {
                    self.enqueue_download(&session, &bucket, e, batch);
                }
            }
            Msg::EnqueueCopies {
                session,
                bucket,
                entries,
                as_move,
            } => {
                self.configure(&session);
                let batch = self.take_batch();
                let kind = if as_move { TaskKind::Move } else { TaskKind::Copy };
                for e in entries {
                    let info = TaskInfo {
                        id: self.take_id(),
                        kind,
                        bucket: bucket.clone(),
                        key: e.key,
                        local_path: PathBuf::new(),
                        size: e.size,
                        dest: Some(CopyTarget {
                            bucket: bucket.clone(),
                            key: e.dest_key,
                        }),
                    };
                    self.add(info, &session, None, batch);
                }
            }
            Msg::EnqueueDeletes { session, bucket, keys } => {
                self.configure(&session);
                let batch = self.take_batch();
                for key in keys {
                    let info = TaskInfo {
                        id: self.take_id(),
                        kind: TaskKind::Delete,
                        bucket: bucket.clone(),
                        key,
                        local_path: PathBuf::new(),
                        size: 0,
                        dest: None,
                    };
                    self.add(info, &session, None, batch);
                }
            }
            Msg::Ctl(id, action) => self.control(id, action),
            Msg::CtlAll(action) => {
                if action == TaskAllAction::ClearCompleted {
                    let done: Vec<TaskId> = self
                        .tasks
                        .iter()
                        .filter(|(_, e)| matches!(e.state, TaskState::Completed | TaskState::Cancelled))
                        .map(|(id, _)| *id)
                        .collect();
                    let mut journaled = Vec::new();
                    for id in &done {
                        if let Some(e) = self.tasks.remove(id) {
                            self.release(&e.info);
                            if e.info.kind == TaskKind::Download {
                                journaled.push(*id);
                            }
                        }
                    }
                    if let Some(j) = &self.journal {
                        j.delete(journaled);
                    }
                    self.emit(Event::TasksRemoved(done));
                } else {
                    let (action, from): (TaskAction, &[TaskState]) = match action {
                        TaskAllAction::StartAll => (TaskAction::Resume, &[TaskState::Paused]),
                        TaskAllAction::StopAll => (TaskAction::Pause, &[TaskState::Queued, TaskState::Running]),
                        TaskAllAction::CancelAll => (
                            TaskAction::Cancel,
                            &[TaskState::Queued, TaskState::Running, TaskState::Paused],
                        ),
                        TaskAllAction::ClearCompleted => unreachable!("handled above"),
                    };
                    let ids: Vec<TaskId> = self
                        .tasks
                        .iter()
                        .filter(|(_, e)| from.contains(&e.state))
                        .map(|(id, _)| *id)
                        .collect();
                    for id in ids {
                        self.control(id, action);
                    }
                }
            }
            Msg::Finished { id, result } => self.finished(id, result),
            Msg::Conflict { id, path, reply } => {
                let Some(entry) = self.tasks.get(&id) else { return };
                match self.batch_choice.get(&entry.batch) {
                    Some(&choice) => {
                        let _ = reply.send(choice);
                    }
                    None => {
                        let prompt = Prompt {
                            id: self.next_prompt,
                            batch: entry.batch,
                            kind: entry.info.kind,
                            path,
                            reply,
                        };
                        self.next_prompt += 1;
                        self.prompts.push_back(prompt);
                        self.show_prompt();
                    }
                }
            }
            Msg::Resolve {
                prompt_id,
                choice,
                apply_all,
            } => {
                if self.showing == Some(prompt_id)
                    && let Some(prompt) = self.prompts.pop_front()
                {
                    self.showing = None;
                    let _ = prompt.reply.send(choice);
                    if apply_all {
                        self.batch_choice.insert(prompt.batch, choice);
                        let (same, rest) = std::mem::take(&mut self.prompts)
                            .into_iter()
                            .partition(|p| p.batch == prompt.batch);
                        self.prompts = rest;
                        for p in same {
                            let _ = p.reply.send(choice);
                        }
                    }
                    self.show_prompt();
                }
            }
            Msg::Renamed { id, key, path } => {
                let Some(entry) = self.tasks.get_mut(&id) else { return };
                let old = entry.info.clone();
                if let Some(key) = key {
                    entry.info.key = key;
                }
                if let Some(path) = path {
                    entry.info.local_path = path;
                }
                let info = entry.info.clone();
                self.release(&old);
                if info.kind == TaskKind::Download
                    && let Some(j) = &self.journal
                    && let Some(text) = info.local_path.to_str()
                {
                    j.path(id, text);
                }
                self.log(
                    LogLevel::Info,
                    format!(
                        "{:?} {} renamed to avoid a conflict: {}",
                        info.kind,
                        old.key,
                        describe(&info)
                    ),
                );
                self.emit(Event::TaskUpdated(info));
            }
        }
        self.schedule();
    }

    fn take_batch(&mut self) -> u64 {
        self.next_batch += 1;
        self.next_batch
    }

    /// Frees the target of a task that no longer needs it. Copy/Move/Delete claim nothing.
    fn release(&self, info: &TaskInfo) {
        match info.kind {
            TaskKind::Upload => self.claims.release_key(&info.bucket, &info.key),
            TaskKind::Download => self.claims.release_path(&info.local_path),
            TaskKind::Copy | TaskKind::Move | TaskKind::Delete => {}
        }
    }

    /// Shows the next prompt whose worker is still waiting, if none is shown.
    fn show_prompt(&mut self) {
        if self.showing.is_some() {
            return;
        }
        while self.prompts.front().is_some_and(|p| p.reply.is_closed()) {
            self.prompts.pop_front();
        }
        if let Some(p) = self.prompts.front() {
            self.showing = Some(p.id);
            self.emit(Event::ConflictPrompt {
                prompt_id: p.id,
                kind: p.kind,
                path: p.path.clone(),
            });
        }
    }

    fn take_id(&mut self) -> TaskId {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn enqueue_download(&mut self, session: &Arc<S3Session>, bucket: &str, e: DownloadEntry, batch: u64) {
        // Two tasks writing one file would corrupt it.
        if !self.claims.claim_path(&e.path) {
            self.log(
                LogLevel::Warn,
                format!("Skipped {}: {} is already being downloaded", e.key, e.path.display()),
            );
            return;
        }
        // The journal stores paths as text.
        let Some(path_text) = e.path.to_str() else {
            self.claims.release_path(&e.path);
            self.log(
                LogLevel::Error,
                format!("Skipped {}: {} is not valid UTF-8", e.key, e.path.display()),
            );
            return;
        };
        let id = self.take_id();
        if let Some(j) = &self.journal {
            j.insert(NewTask {
                id,
                account_id: session.account().id,
                bucket,
                key: &e.key,
                local_path: path_text,
                size: e.size,
            });
        }
        let info = TaskInfo {
            id,
            kind: TaskKind::Download,
            bucket: bucket.to_owned(),
            key: e.key,
            local_path: e.path,
            size: e.size,
            dest: None,
        };
        self.add(info, session, Some(Progress::default()), batch);
    }

    fn control(&mut self, id: TaskId, action: TaskAction) {
        let Some(entry) = self.tasks.get(&id) else { return };
        let (state, has_worker) = (entry.state, entry.worker.is_some());
        let next = match (action, state) {
            (TaskAction::Pause, TaskState::Queued | TaskState::Running) => TaskState::Paused,
            (TaskAction::Cancel, TaskState::Queued | TaskState::Running | TaskState::Paused | TaskState::Failed) => {
                TaskState::Cancelled
            }
            (TaskAction::Resume | TaskAction::Retry, TaskState::Paused | TaskState::Failed | TaskState::Cancelled) => {
                TaskState::Queued
            }
            _ => return,
        };
        if state == TaskState::Running
            && let Some(token) = &entry.worker
        {
            token.cancel();
        }
        let kind = entry.info.kind;
        self.set_state(id, next, None);
        // A task whose previous worker is still winding down is queued / discarded when that
        // worker ends.
        if !has_worker {
            match next {
                TaskState::Queued => self.lanes[lane(kind)].queue.push_back(id),
                TaskState::Cancelled => self.discard(id),
                _ => {}
            }
        }
    }

    /// A cancelled download keeps nothing: its partial file and journaled chunks are dropped,
    /// so Retry starts from zero.
    fn discard(&mut self, id: TaskId) {
        let Some(entry) = self.tasks.get(&id) else { return };
        let Some(download) = &entry.download else { return };
        *download.lock().expect("download state poisoned") = Progress::default();
        entry.progress.store(0, Ordering::Relaxed);
        if let Some(j) = &self.journal {
            j.begin(id, &Progress::default());
        }
        let part = part_path(&entry.info.local_path);
        if let Err(e) = std::fs::remove_file(&part)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            self.log(LogLevel::Warn, format!("Could not delete {}: {e}", part.display()));
        }
        self.emit(Event::TaskProgress {
            id,
            bytes_done: 0,
            speed: 0.0,
        });
    }

    fn schedule(&mut self) {
        for index in 0..self.lanes.len() {
            while self.lanes[index].running < self.lanes[index].max_running {
                let Some(id) = self.lanes[index].queue.pop_front() else {
                    break;
                };
                if self
                    .tasks
                    .get(&id)
                    .is_some_and(|e| e.state == TaskState::Queued && e.worker.is_none())
                {
                    self.start(id);
                }
            }
        }
    }

    /// The session a task runs with: the active one when it belongs to the task's account (so
    /// edited keys apply), else the one it was queued with.
    fn session_for(&self, entry: &Entry) -> Option<Arc<S3Session>> {
        self.active
            .clone()
            .filter(|s| s.account().id == entry.account_id)
            .or_else(|| entry.session.clone())
    }

    fn start(&mut self, id: TaskId) {
        let Some(entry) = self.tasks.get(&id) else { return };
        let Some(session) = self.session_for(entry) else {
            let error = "Open the account this download belongs to, then resume it".to_owned();
            self.set_state(id, TaskState::Failed, Some(error));
            return;
        };
        let sink = self.sink.clone();
        let tx = self.tx.clone();
        let journal = self.journal.clone();
        let claims = self.claims.clone();
        let queue = &mut self.lanes[lane(entry.info.kind)];
        let limiter = queue.limiter.clone();
        queue.running += 1;
        let entry = self.tasks.get_mut(&id).expect("checked above");
        let token = CancellationToken::new();
        entry.worker = Some(token.clone());
        let conflicts = Conflicts {
            task: id,
            tx: tx.clone(),
            claims,
            cancel: token.clone(),
        };
        entry.samples.clear();
        let key = entry.info.key.clone();
        let warn: Box<dyn Fn(String) + Send + Sync> = Box::new(move |message| {
            sink(Event::Log {
                level: LogLevel::Warn,
                message: format!("{key}: {message}"),
            })
        });
        match entry.info.kind {
            TaskKind::Copy | TaskKind::Move => {
                entry.progress.store(0, Ordering::Relaxed);
                let copy = ObjectCopy {
                    session,
                    task: entry.info.clone(),
                    progress: entry.progress.clone(),
                    cancel: token,
                    warn,
                };
                tokio::spawn(async move {
                    let result = copy.run().await;
                    let _ = tx.send(Msg::Finished { id, result });
                });
            }
            TaskKind::Delete => {
                // Progress counts deleted objects and survives Pause/Resume: never reset it here.
                let deletion = Deletion {
                    session,
                    task: entry.info.clone(),
                    progress: entry.progress.clone(),
                    cancel: token,
                    warn,
                };
                tokio::spawn(async move {
                    let result = deletion.run().await;
                    let _ = tx.send(Msg::Finished { id, result });
                });
            }
            TaskKind::Upload | TaskKind::Download => match &entry.download {
                None => {
                    entry.progress.store(0, Ordering::Relaxed);
                    let upload = Upload {
                        session,
                        task: entry.info.clone(),
                        progress: entry.progress.clone(),
                        limiter,
                        cancel: token,
                        warn: warn.into(),
                        conflicts,
                    };
                    tokio::spawn(async move {
                        let result = upload.run().await;
                        let _ = tx.send(Msg::Finished { id, result });
                    });
                }
                Some(state) => {
                    let done = state.lock().expect("download state poisoned").done_bytes();
                    entry.progress.store(done, Ordering::Relaxed);
                    let download = Download {
                        session,
                        task: entry.info.clone(),
                        progress: entry.progress.clone(),
                        limiter,
                        cancel: token,
                        warn,
                        state: state.clone(),
                        journal,
                        conflicts,
                    };
                    tokio::spawn(async move {
                        let result = download.run().await;
                        let _ = tx.send(Msg::Finished { id, result });
                    });
                }
            },
        }
        self.set_state(id, TaskState::Running, None);
    }

    fn finished(&mut self, id: TaskId, result: Result<(), Failure>) {
        let Some(entry) = self.tasks.get_mut(&id) else { return };
        self.lanes[lane(entry.info.kind)].running -= 1;
        entry.worker = None;
        let (state, kind) = (entry.state, entry.info.kind);
        // A download's size is the one HeadObject reported.
        let size = entry
            .download
            .as_ref()
            .map_or(entry.info.size, |d| d.lock().expect("download state poisoned").size);
        let info = entry.info.clone();
        match (state, result) {
            (TaskState::Running, Ok(())) => {
                // Delete counts objects; store()ing its byte size would wipe the tally.
                let done = if kind == TaskKind::Delete {
                    entry.progress.load(Ordering::Relaxed)
                } else {
                    entry.progress.store(size, Ordering::Relaxed);
                    size
                };
                self.emit(Event::TaskProgress {
                    id,
                    bytes_done: done,
                    speed: 0.0,
                });
                self.set_state(id, TaskState::Completed, None);
                self.release(&info);
                if kind == TaskKind::Download {
                    self.log(LogLevel::Info, format!("Downloaded {}", describe(&info)));
                    if let Some(j) = &self.journal {
                        j.delete(vec![id]);
                    }
                }
            }
            (TaskState::Running, Err(Failure::Error(e))) => {
                let verb = match kind {
                    TaskKind::Upload => "Upload",
                    TaskKind::Download => "Download",
                    TaskKind::Copy | TaskKind::Move if kind == TaskKind::Move => "Move",
                    TaskKind::Copy | TaskKind::Move => "Copy",
                    TaskKind::Delete => "Delete",
                };
                self.log(LogLevel::Error, format!("{verb} of {} failed: {e}", info.key));
                self.set_state(id, TaskState::Failed, Some(e));
            }
            (TaskState::Running, Err(Failure::Skipped(why))) => {
                self.log(LogLevel::Warn, format!("Skipped {}: {why}", info.key));
                self.set_state(id, TaskState::Cancelled, Some(format!("Skipped: {why}")));
                self.discard(id);
            }
            (TaskState::Running, Err(Failure::Cancelled)) => {
                self.set_state(id, TaskState::Cancelled, None);
                self.discard(id);
            }
            // Resumed while the paused worker was still aborting: queue it now.
            (TaskState::Queued, _) => self.lanes[lane(kind)].queue.push_back(id),
            // Cancelled while running: the worker has stopped writing, drop its data.
            (TaskState::Cancelled, _) => self.discard(id),
            // Paused by the user: keep that state and the partial data.
            _ => {}
        }
    }

    fn report_progress(&mut self) {
        let now = Instant::now();
        let mut updates = Vec::new();
        for (id, entry) in &mut self.tasks {
            if entry.state != TaskState::Running {
                continue;
            }
            let bytes = entry.progress.load(Ordering::Relaxed);
            entry.samples.push_back((now, bytes));
            while entry.samples.front().is_some_and(|(t, _)| now - *t > SPEED_WINDOW) {
                entry.samples.pop_front();
            }
            let (t0, b0) = *entry.samples.front().expect("just pushed");
            let elapsed = (now - t0).as_secs_f64();
            let speed = if elapsed > 0.0 {
                bytes.saturating_sub(b0) as f64 / elapsed
            } else {
                0.0
            };
            updates.push(Event::TaskProgress {
                id: *id,
                bytes_done: bytes,
                speed,
            });
        }
        for event in updates {
            self.emit(event);
        }
    }
}

/// `bucket/key` for uploads, `key → local path` for downloads, `src → dest` for copies.
fn describe(info: &TaskInfo) -> String {
    match info.kind {
        TaskKind::Upload => format!("{}/{}", info.bucket, info.key),
        TaskKind::Download => format!("{} to {}", info.key, info.local_path.display()),
        TaskKind::Copy | TaskKind::Move => match &info.dest {
            Some(dest) => format!("{}/{} → {}/{}", info.bucket, info.key, dest.bucket, dest.key),
            None => format!("{}/{}", info.bucket, info.key),
        },
        TaskKind::Delete => format!("{}/{}", info.bucket, info.key),
    }
}
