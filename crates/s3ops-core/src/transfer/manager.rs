//! Task queue (TRF-1, TRF-2, TRF-8): owns every task, starts up to `concurrent_files` at a
//! time, applies Pause/Resume/Cancel/Retry and reports progress at ≤ 10 Hz.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use super::body::RateLimiter;
use super::plan::UploadEntry;
use super::upload::Upload;
use super::{Failure, LogLevel, TaskAction, TaskAllAction, TaskId, TaskInfo, TaskKind, TaskState};
use crate::events::Event;
use crate::s3::S3Session;

pub(crate) type Sink = Arc<dyn Fn(Event) + Send + Sync>;

const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const SPEED_WINDOW: Duration = Duration::from_secs(5);

pub(crate) enum Msg {
    Enqueue {
        session: Arc<S3Session>,
        bucket: String,
        entries: Vec<UploadEntry>,
    },
    Ctl(TaskId, TaskAction),
    CtlAll(TaskAllAction),
    Finished {
        id: TaskId,
        result: Result<(), Failure>,
    },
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

struct Entry {
    info: TaskInfo,
    session: Arc<S3Session>,
    state: TaskState,
    progress: Arc<AtomicU64>,
    /// `Some` while a worker for this task is alive (it may still be aborting after Pause).
    worker: Option<CancellationToken>,
    samples: VecDeque<(Instant, u64)>,
}

pub(crate) struct Manager {
    tasks: BTreeMap<TaskId, Entry>,
    queue: VecDeque<TaskId>,
    running: usize,
    max_running: usize,
    next_id: TaskId,
    limit_kibps: u32,
    limiter: Option<Arc<RateLimiter>>,
    sink: Sink,
    tx: mpsc::UnboundedSender<Msg>,
}

impl Manager {
    /// Starts the manager on the current tokio runtime.
    pub fn spawn(sink: Sink) -> ManagerHandle {
        let (tx, rx) = mpsc::unbounded_channel();
        let manager = Self {
            tasks: BTreeMap::new(),
            queue: VecDeque::new(),
            running: 0,
            max_running: 1,
            next_id: 1,
            limit_kibps: 0,
            limiter: None,
            sink,
            tx: tx.clone(),
        };
        tokio::spawn(manager.run(rx));
        ManagerHandle { tx }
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
                _ = tick.tick(), if self.running > 0 => self.report_progress(),
            }
        }
    }

    fn emit(&self, event: Event) {
        (self.sink)(event);
    }

    fn log(&self, level: LogLevel, message: String) {
        self.emit(Event::Log { level, message });
    }

    fn set_state(&mut self, id: TaskId, state: TaskState, error: Option<String>) {
        if let Some(entry) = self.tasks.get_mut(&id) {
            entry.state = state;
            self.emit(Event::TaskState { id, state, error });
        }
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Enqueue {
                session,
                bucket,
                entries,
            } => {
                let settings = session.settings();
                self.max_running = settings.upload.concurrent_files.max(1) as usize;
                if settings.network.upload_limit_kibps != self.limit_kibps || self.limiter.is_none() {
                    self.limit_kibps = settings.network.upload_limit_kibps;
                    self.limiter = RateLimiter::new(self.limit_kibps);
                }
                for e in entries {
                    let id = self.next_id;
                    self.next_id += 1;
                    let info = TaskInfo {
                        id,
                        kind: TaskKind::Upload,
                        bucket: bucket.clone(),
                        key: e.key,
                        local_path: e.path,
                        size: e.size,
                    };
                    self.emit(Event::TaskAdded(info.clone()));
                    self.tasks.insert(
                        id,
                        Entry {
                            info,
                            session: session.clone(),
                            state: TaskState::Queued,
                            progress: Arc::default(),
                            worker: None,
                            samples: VecDeque::new(),
                        },
                    );
                    self.queue.push_back(id);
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
                    for id in &done {
                        self.tasks.remove(id);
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
        }
        self.schedule();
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
        self.set_state(id, next, None);
        // A task whose previous worker is still winding down is queued when that worker ends.
        if next == TaskState::Queued && !has_worker {
            self.queue.push_back(id);
        }
    }

    fn schedule(&mut self) {
        while self.running < self.max_running {
            let Some(id) = self.queue.pop_front() else { break };
            if self
                .tasks
                .get(&id)
                .is_some_and(|e| e.state == TaskState::Queued && e.worker.is_none())
            {
                self.start(id);
            }
        }
    }

    fn start(&mut self, id: TaskId) {
        let sink = self.sink.clone();
        let limiter = self.limiter.clone();
        let tx = self.tx.clone();
        let Some(entry) = self.tasks.get_mut(&id) else { return };
        let token = CancellationToken::new();
        entry.worker = Some(token.clone());
        entry.progress.store(0, Ordering::Relaxed);
        entry.samples.clear();
        let key = entry.info.key.clone();
        let upload = Upload {
            session: entry.session.clone(),
            task: entry.info.clone(),
            progress: entry.progress.clone(),
            limiter,
            cancel: token,
            warn: Box::new(move |message| {
                sink(Event::Log {
                    level: LogLevel::Warn,
                    message: format!("{key}: {message}"),
                })
            }),
        };
        self.running += 1;
        self.set_state(id, TaskState::Running, None);
        tokio::spawn(async move {
            let result = upload.run().await;
            let _ = tx.send(Msg::Finished { id, result });
        });
    }

    fn finished(&mut self, id: TaskId, result: Result<(), Failure>) {
        self.running -= 1;
        let Some(entry) = self.tasks.get_mut(&id) else { return };
        entry.worker = None;
        let (state, key, size) = (entry.state, entry.info.key.clone(), entry.info.size);
        match (state, result) {
            (TaskState::Running, Ok(())) => {
                entry.progress.store(size, Ordering::Relaxed);
                self.emit(Event::TaskProgress {
                    id,
                    bytes_done: size,
                    speed: 0.0,
                });
                self.set_state(id, TaskState::Completed, None);
                self.log(LogLevel::Info, format!("Uploaded {key}"));
            }
            (TaskState::Running, Err(Failure::Error(e))) => {
                self.log(LogLevel::Error, format!("Upload of {key} failed: {e}"));
                self.set_state(id, TaskState::Failed, Some(e));
            }
            (TaskState::Running, Err(Failure::Cancelled)) => self.set_state(id, TaskState::Cancelled, None),
            // Resumed while the paused worker was still aborting: queue it now.
            (TaskState::Queued, _) => self.queue.push_back(id),
            // Paused or cancelled by the user: keep that state.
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
