//! Download journal (TRF-6): `transfers.db` records every unfinished download and its finished
//! chunks so a download resumes after Pause, a crash or a restart. Writes run on a dedicated
//! thread; chunk completions are committed in batches every second.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
use uuid::Uuid;

use super::{TaskId, TaskState};

const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tasks (
  id INTEGER PRIMARY KEY, kind TEXT NOT NULL, account_id TEXT NOT NULL, bucket TEXT NOT NULL,
  key TEXT NOT NULL, local_path TEXT NOT NULL, size INTEGER NOT NULL, etag TEXT,
  chunk_size INTEGER, state TEXT NOT NULL, error TEXT, created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS chunks (
  task_id INTEGER NOT NULL, idx INTEGER NOT NULL, PRIMARY KEY (task_id, idx)
);";

/// The object version a partial download belongs to and the chunks already on disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Progress {
    /// `None` until the first HeadObject: nothing has been downloaded.
    pub etag: Option<String>,
    pub size: u64,
    pub chunk_size: u64,
    pub done: BTreeSet<u64>,
}

impl Progress {
    pub fn started(&self) -> bool {
        self.chunk_size > 0
    }

    /// Bytes on disk according to `done`.
    pub fn done_bytes(&self) -> u64 {
        self.done
            .iter()
            .map(|&i| self.chunk_size.min(self.size.saturating_sub(i * self.chunk_size)))
            .sum()
    }
}

/// A download restored at startup.
#[derive(Debug)]
pub(crate) struct Stored {
    pub id: TaskId,
    pub account_id: Uuid,
    pub bucket: String,
    pub key: String,
    pub local_path: PathBuf,
    /// Size known when the task was queued.
    pub size: u64,
    /// `Paused` or `Failed`.
    pub state: TaskState,
    pub error: Option<String>,
    pub progress: Progress,
}

pub(crate) struct NewTask<'a> {
    pub id: TaskId,
    pub account_id: Uuid,
    pub bucket: &'a str,
    pub key: &'a str,
    pub local_path: &'a str,
    pub size: u64,
}

enum Op {
    Insert {
        id: TaskId,
        account_id: Uuid,
        bucket: String,
        key: String,
        local_path: String,
        size: u64,
    },
    State {
        id: TaskId,
        state: TaskState,
        error: Option<String>,
    },
    /// New object version (or a fresh start): forget all chunks.
    Begin {
        id: TaskId,
        etag: Option<String>,
        size: u64,
        chunk_size: u64,
    },
    Chunk {
        id: TaskId,
        idx: u64,
    },
    /// Renamed target (TRF-9).
    Path {
        id: TaskId,
        local_path: String,
    },
    Delete(Vec<TaskId>),
}

/// Sends journal writes to the writer thread. Writes never block the caller.
#[derive(Clone)]
pub(crate) struct Journal {
    tx: mpsc::Sender<Op>,
}

/// What `open` restores.
pub(crate) struct Opened {
    pub journal: Journal,
    pub writer: JoinHandle<()>,
    pub tasks: Vec<Stored>,
    /// First unused task id.
    pub next_id: TaskId,
}

impl Journal {
    /// Opens (creating) the journal, drops finished tasks, loads unfinished downloads as
    /// Paused (Failed stays Failed) and starts the writer thread. `on_error` reports failed
    /// writes; the thread ends after the last `Journal` clone is dropped.
    pub fn open(path: &Path, on_error: impl Fn(String) + Send + 'static) -> std::io::Result<Opened> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let (conn, tasks, next_id) = prepare(path).map_err(std::io::Error::other)?;
        let (tx, rx) = mpsc::channel();
        let writer = std::thread::Builder::new()
            .name("s3ops-journal".into())
            .spawn(move || write_loop(conn, rx, on_error))?;
        Ok(Opened {
            journal: Journal { tx },
            writer,
            tasks,
            next_id,
        })
    }

    fn send(&self, op: Op) {
        // The writer only stops after every sender is gone.
        let _ = self.tx.send(op);
    }

    pub fn insert(&self, t: NewTask<'_>) {
        self.send(Op::Insert {
            id: t.id,
            account_id: t.account_id,
            bucket: t.bucket.to_owned(),
            key: t.key.to_owned(),
            local_path: t.local_path.to_owned(),
            size: t.size,
        });
    }

    pub fn state(&self, id: TaskId, state: TaskState, error: Option<String>) {
        self.send(Op::State { id, state, error });
    }

    pub fn begin(&self, id: TaskId, progress: &Progress) {
        self.send(Op::Begin {
            id,
            etag: progress.etag.clone(),
            size: progress.size,
            chunk_size: progress.chunk_size,
        });
    }

    pub fn path(&self, id: TaskId, local_path: &str) {
        self.send(Op::Path {
            id,
            local_path: local_path.to_owned(),
        });
    }

    pub fn chunk(&self, id: TaskId, idx: u64) {
        self.send(Op::Chunk { id, idx });
    }

    pub fn delete(&self, ids: Vec<TaskId>) {
        if !ids.is_empty() {
            self.send(Op::Delete(ids));
        }
    }
}

fn state_text(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "queued",
        TaskState::Running => "running",
        TaskState::Paused => "paused",
        TaskState::Completed => "completed",
        TaskState::Failed => "failed",
        TaskState::Cancelled => "cancelled",
    }
}

fn prepare(path: &Path) -> rusqlite::Result<(Connection, Vec<Stored>, TaskId)> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(SCHEMA)?;
    let (tasks, next_id) = load(&conn)?;
    Ok((conn, tasks, next_id))
}

fn load(conn: &Connection) -> rusqlite::Result<(Vec<Stored>, TaskId)> {
    conn.execute_batch(
        "BEGIN;
         DELETE FROM tasks WHERE state IN ('completed', 'cancelled') OR kind <> 'download';
         DELETE FROM chunks WHERE task_id NOT IN (SELECT id FROM tasks);
         COMMIT;",
    )?;
    let next_id: i64 = conn.query_row("SELECT COALESCE(MAX(id), 0) + 1 FROM tasks", [], |r| r.get(0))?;
    let mut tasks = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT id, account_id, bucket, key, local_path, size, etag, chunk_size, state, error
         FROM tasks ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        let account: String = r.get(1)?;
        let state: String = r.get(8)?;
        let size: i64 = r.get(5)?;
        let chunk_size: Option<i64> = r.get(7)?;
        let etag: Option<String> = r.get(6)?;
        Ok(Stored {
            id: r.get::<_, i64>(0)? as TaskId,
            account_id: Uuid::parse_str(&account).unwrap_or_default(),
            bucket: r.get(2)?,
            key: r.get(3)?,
            local_path: PathBuf::from(r.get::<_, String>(4)?),
            size: size as u64,
            state: if state == "failed" {
                TaskState::Failed
            } else {
                TaskState::Paused
            },
            error: r.get(9)?,
            progress: Progress {
                etag,
                size: size as u64,
                chunk_size: chunk_size.unwrap_or(0) as u64,
                done: BTreeSet::new(),
            },
        })
    })?;
    for row in rows {
        tasks.push(row?);
    }
    let mut stmt = conn.prepare("SELECT task_id, idx FROM chunks ORDER BY task_id, idx")?;
    let chunks = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)? as TaskId, r.get::<_, i64>(1)? as u64)))?;
    for chunk in chunks {
        let (id, idx) = chunk?;
        if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
            t.progress.done.insert(idx);
        }
    }
    // Running/Queued from the previous session come back Paused.
    conn.execute("UPDATE tasks SET state = 'paused' WHERE state <> 'failed'", [])?;
    Ok((tasks, next_id as TaskId))
}

fn write_loop(mut conn: Connection, rx: mpsc::Receiver<Op>, on_error: impl Fn(String)) {
    let mut pending: Vec<(TaskId, u64)> = Vec::new();
    let mut last_flush = Instant::now();
    loop {
        let wait = FLUSH_INTERVAL.saturating_sub(last_flush.elapsed());
        let received = rx.recv_timeout(wait);
        let disconnected = matches!(received, Err(RecvTimeoutError::Disconnected));
        match received {
            Ok(Op::Chunk { id, idx }) => pending.push((id, idx)),
            Ok(op) => {
                // Keep order: chunks reported before a reset/delete are written first.
                if let Err(e) = flush(&mut conn, &mut pending).and_then(|()| apply(&mut conn, op)) {
                    on_error(format!("transfer journal: {e}"));
                }
            }
            Err(_) => {}
        }
        if disconnected || last_flush.elapsed() >= FLUSH_INTERVAL {
            if let Err(e) = flush(&mut conn, &mut pending) {
                on_error(format!("transfer journal: {e}"));
            }
            last_flush = Instant::now();
        }
        if disconnected {
            return;
        }
    }
}

fn flush(conn: &mut Connection, pending: &mut Vec<(TaskId, u64)>) -> rusqlite::Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO chunks (task_id, idx) SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM tasks WHERE id = ?1)",
        )?;
        for (id, idx) in pending.iter() {
            stmt.execute(params![*id as i64, *idx as i64])?;
        }
    }
    tx.commit()?;
    pending.clear();
    Ok(())
}

fn apply(conn: &mut Connection, op: Op) -> rusqlite::Result<()> {
    match op {
        Op::Insert {
            id,
            account_id,
            bucket,
            key,
            local_path,
            size,
        } => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM chunks WHERE task_id = ?1", [id as i64])?;
            tx.execute(
                "INSERT OR REPLACE INTO tasks
                 (id, kind, account_id, bucket, key, local_path, size, etag, chunk_size, state, error, created_at)
                 VALUES (?1, 'download', ?2, ?3, ?4, ?5, ?6, NULL, NULL, 'queued', NULL, ?7)",
                params![
                    id as i64,
                    account_id.to_string(),
                    bucket,
                    key,
                    local_path,
                    size as i64,
                    now
                ],
            )?;
            tx.commit()
        }
        Op::State { id, state, error } => conn
            .execute(
                "UPDATE tasks SET state = ?2, error = ?3 WHERE id = ?1",
                params![id as i64, state_text(state), error],
            )
            .map(drop),
        Op::Begin {
            id,
            etag,
            size,
            chunk_size,
        } => {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM chunks WHERE task_id = ?1", [id as i64])?;
            tx.execute(
                "UPDATE tasks SET etag = ?2, size = ?3, chunk_size = ?4 WHERE id = ?1",
                params![id as i64, etag, size as i64, chunk_size as i64],
            )?;
            tx.commit()
        }
        Op::Path { id, local_path } => conn
            .execute(
                "UPDATE tasks SET local_path = ?2 WHERE id = ?1",
                params![id as i64, local_path],
            )
            .map(drop),
        Op::Chunk { .. } => unreachable!("chunks are batched"),
        Op::Delete(ids) => {
            let tx = conn.transaction()?;
            for id in ids {
                tx.execute("DELETE FROM chunks WHERE task_id = ?1", [id as i64])?;
                tx.execute("DELETE FROM tasks WHERE id = ?1", [id as i64])?;
            }
            tx.commit()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(path: &Path) -> Opened {
        Journal::open(path, |e| panic!("{e}")).unwrap()
    }

    fn close(o: Opened) {
        drop(o.journal);
        o.writer.join().unwrap();
    }

    #[test]
    fn restores_unfinished_downloads_with_their_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data").join("transfers.db");
        let account = Uuid::new_v4();
        let o = open(&path);
        assert!(o.tasks.is_empty());
        assert_eq!(o.next_id, 1);
        let j = o.journal.clone();
        for (id, key) in [(1, "a"), (2, "b"), (3, "c"), (4, "d")] {
            j.insert(NewTask {
                id,
                account_id: account,
                bucket: "bk",
                key,
                local_path: "/tmp/x/视频",
                size: 25,
            });
        }
        let progress = Progress {
            etag: Some("\"e1\"".into()),
            size: 25,
            chunk_size: 10,
            done: BTreeSet::new(),
        };
        j.begin(1, &progress);
        j.state(1, TaskState::Running, None);
        j.chunk(1, 0);
        j.chunk(1, 2);
        j.state(2, TaskState::Failed, Some("boom".into()));
        j.state(3, TaskState::Completed, None);
        j.state(4, TaskState::Cancelled, None);
        drop(j);
        close(o);

        let o = open(&path);
        assert_eq!(o.next_id, 3);
        assert_eq!(o.tasks.len(), 2);
        let (a, b) = (&o.tasks[0], &o.tasks[1]);
        assert_eq!((a.id, a.state, a.account_id), (1, TaskState::Paused, account));
        assert_eq!(a.local_path, PathBuf::from("/tmp/x/视频"));
        assert_eq!(a.progress.etag.as_deref(), Some("\"e1\""));
        assert_eq!(a.progress.done, BTreeSet::from([0, 2]));
        assert_eq!(a.progress.done_bytes(), 15);
        assert_eq!(
            (b.id, b.state, b.error.as_deref()),
            (2, TaskState::Failed, Some("boom"))
        );
        assert!(!b.progress.started());
        close(o);
    }

    #[test]
    fn begin_forgets_chunks_and_delete_removes_the_task() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transfers.db");
        let o = open(&path);
        let j = o.journal.clone();
        j.insert(NewTask {
            id: 7,
            account_id: Uuid::nil(),
            bucket: "b",
            key: "k",
            local_path: "p",
            size: 30,
        });
        let mut p = Progress {
            etag: Some("old".into()),
            size: 30,
            chunk_size: 10,
            done: BTreeSet::new(),
        };
        j.begin(7, &p);
        j.chunk(7, 1);
        p.etag = Some("new".into());
        j.begin(7, &p);
        j.chunk(7, 0);
        j.path(7, "p (1)");
        j.insert(NewTask {
            id: 8,
            account_id: Uuid::nil(),
            bucket: "b",
            key: "gone",
            local_path: "q",
            size: 1,
        });
        j.chunk(8, 0);
        j.delete(vec![8]);
        j.chunk(8, 1);
        drop(j);
        close(o);

        let o = open(&path);
        assert_eq!(o.tasks.len(), 1);
        assert_eq!(o.tasks[0].progress.etag.as_deref(), Some("new"));
        assert_eq!(o.tasks[0].progress.done, BTreeSet::from([0]));
        assert_eq!(o.tasks[0].local_path, PathBuf::from("p (1)"));
        close(o);
    }
}
