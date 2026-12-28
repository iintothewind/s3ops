//! Integration tests against a local `rclone serve s3` (docs/design.md §12). Skipped with a
//! message when `rclone` is not on PATH.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command as Process, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use s3ops_core::config::{Account, AccountKind, SecretRef, Settings};
use s3ops_core::CoreError;
use s3ops_core::events::{Command, Event};
use s3ops_core::s3::{PropValue, S3Session, UrlStatus};
use s3ops_core::secrets::{Credentials, seal};
use s3ops_core::service::CoreHandle;
use s3ops_core::sftp::SshPaths;
use s3ops_core::storage::{Matcher, Page, SearchChunk};
use s3ops_core::transfer::{ConflictChoice, TaskAction, TaskId, TaskState};

const ACCESS_KEY: &str = "s3ops";
const SECRET_KEY: &str = "s3opssecret";

struct Server {
    child: Child,
    port: u16,
    root: tempfile::TempDir,
    /// s3ops data dir (transfer journal) of the cores talking to this server.
    data: tempfile::TempDir,
}

impl Server {
    fn journal(&self) -> std::path::PathBuf {
        self.data.path().join("transfers.db")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Serves a temp dir whose top-level directories are buckets, seeded by `seed`.
fn serve(seed: impl FnOnce(&Path)) -> Option<Server> {
    if Process::new("rclone")
        .arg("version")
        .stdout(Stdio::null())
        .status()
        .is_err()
    {
        eprintln!("skipping: rclone not on PATH");
        return None;
    }
    let root = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    seed(root.path());
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let child = Process::new("rclone")
        .args(["serve", "s3", "--auth-key", &format!("{ACCESS_KEY},{SECRET_KEY}")])
        .args(["--addr", &format!("127.0.0.1:{port}")])
        .arg(root.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let data = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    let server = Server {
        child,
        port,
        root,
        data,
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "rclone did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    Some(server)
}

fn account(port: u16) -> Account {
    let mut account = Account::new("rclone", AccountKind::S3Compatible);
    account.endpoint = format!("127.0.0.1:{port}");
    account.use_tls = false;
    account
}

fn session(server: &Server) -> S3Session {
    S3Session::new(
        account(server.port),
        Settings::default(),
        Credentials::new(ACCESS_KEY, SECRET_KEY),
    )
}

fn touch(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"x").unwrap();
}

fn keys(page: &Page) -> Vec<String> {
    page.folders
        .iter()
        .cloned()
        .chain(page.objects.iter().map(|o| o.key.clone()))
        .collect()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn lists_buckets_sorted() {
    let Some(server) = serve(|root| {
        for b in ["beta", "alpha"] {
            fs::create_dir(root.join(b)).unwrap();
        }
    }) else {
        return;
    };
    let names: Vec<String> = runtime()
        .block_on(session(&server).list_buckets())
        .unwrap()
        .into_iter()
        .map(|b| b.name)
        .collect();
    assert_eq!(names, ["alpha", "beta"]);
}

#[test]
fn separates_folders_and_files() {
    let Some(server) = serve(|root| {
        for key in ["a.txt", "中文 文件.txt", "sub1/x", "sub2/deeper/y"] {
            touch(&root.join("mixed").join(key));
        }
    }) else {
        return;
    };
    let s = session(&server);
    let rt = runtime();
    let root = rt.block_on(s.list_page("mixed", "", None, 1000)).unwrap();
    assert_eq!(root.folders, ["sub1/", "sub2/"]);
    let names: Vec<&str> = root.objects.iter().map(|o| o.key.as_str()).collect();
    assert_eq!(names, ["a.txt", "中文 文件.txt"]);
    assert_eq!(root.objects[0].size, 1);
    assert!(root.objects[0].last_modified.is_some());
    assert_eq!(root.next_token, None);

    let sub2 = rt.block_on(s.list_page("mixed", "sub2/", None, 1000)).unwrap();
    assert_eq!(keys(&sub2), ["sub2/deeper/"]);
}

#[test]
fn paginates_large_prefix() {
    let Some(server) = serve(|root| {
        for i in 0..2500 {
            touch(&root.join("big").join("many").join(format!("k{i:05}")));
        }
    }) else {
        return;
    };
    let s = session(&server);
    let rt = runtime();
    let list = |token: Option<String>, size: u32| rt.block_on(s.list_page("big", "many/", token, size)).unwrap();

    let p1 = list(None, 1000);
    let p2 = list(p1.next_token.clone(), 1000);
    let p3 = list(p2.next_token.clone(), 1000);
    assert_eq!([p1.len(), p2.len(), p3.len()], [1000, 1000, 500]);
    assert!(p1.next_token.is_some() && p2.next_token.is_some());
    assert_eq!(p3.next_token, None, "page 3 is the last page");

    let mut all: Vec<String> = [&p1, &p2, &p3].iter().flat_map(|p| keys(p)).collect();
    all.dedup();
    assert_eq!(all.len(), 2500);
    assert_eq!(all.first().map(String::as_str), Some("many/k00000"));

    // Prev/Next: re-fetching with a stored start token yields the same page.
    assert_eq!(list(p1.next_token.clone(), 1000), p2);

    // A UI page larger than 1000 is filled by consecutive calls.
    let whole = list(None, 2500);
    assert_eq!((whole.len(), whole.next_token.clone()), (2500, None));

    // A page smaller than one call.
    let small = list(None, 100);
    assert_eq!(small.len(), 100);
    assert_eq!(keys(&small), keys(&p1)[..100]);
}

#[test]
fn cancelled_request_emits_nothing() {
    let Some(server) = serve(|root| {
        for i in 0..2000 {
            touch(&root.join("big").join(format!("k{i:05}")));
        }
    }) else {
        return;
    };
    let core = CoreHandle::start(Arc::new(|| {}), &server.journal(), SshPaths::default()).unwrap();
    let list = |req_id| Command::ListPage {
        req_id,
        bucket: "big".into(),
        prefix: String::new(),
        start_token: None,
        page_size: 1000,
    };

    // Without an active account a listing fails fast instead of hanging.
    core.send(list(1));
    match next_event(&core) {
        Event::Page { req_id: 1, result } => assert!(result.is_err()),
        other => panic!("unexpected {other:?}"),
    }

    // Master-password account: avoids the OS keyring and exercises the unlock flow.
    let mut acc = account(server.port);
    let creds = Credentials::new(ACCESS_KEY, SECRET_KEY);
    acc.secret = SecretRef::Master(seal("pw", &creds.clone().into()).unwrap());
    let account_id = acc.id;
    core.send(Command::SetAccount {
        account: acc,
        settings: Settings::default(),
    });
    match next_event(&core) {
        Event::NeedMasterPassword {
            wrong_password: false, ..
        } => {}
        other => panic!("unexpected {other:?}"),
    }
    core.send(Command::Unlock {
        account_id,
        password: "wrong".into(),
    });
    match next_event(&core) {
        Event::NeedMasterPassword {
            wrong_password: true, ..
        } => {}
        other => panic!("unexpected {other:?}"),
    }
    core.send(Command::Unlock {
        account_id,
        password: "pw".into(),
    });
    match next_event(&core) {
        Event::AccountReady { account_id: id } => assert_eq!(id, account_id),
        other => panic!("unexpected {other:?}"),
    }

    // Request 2 is cancelled before its response can arrive; only request 3 answers.
    core.send(list(2));
    core.send(Command::CancelRequest { req_id: 2 });
    core.send(list(3));
    match next_event(&core) {
        Event::Page { req_id: 3, result } => assert_eq!(result.unwrap().len(), 1000),
        other => panic!("unexpected {other:?}"),
    }
    std::thread::sleep(Duration::from_millis(500));
    assert!(core.try_recv().is_none(), "cancelled request produced an event");

    // Stored keys of the unlocked account serve TestConnection without re-entering them.
    let mut tested = account(server.port);
    tested.id = account_id;
    tested.secret = SecretRef::Master(seal("other", &creds.clone().into()).unwrap());
    core.send(Command::TestConnection {
        req_id: 4,
        account: tested,
        settings: Settings::default(),
        secret: Some(creds.into()),
    });
    match next_event(&core) {
        Event::ConnectionTested { req_id: 4, result } => assert_eq!(result, Ok(1)),
        other => panic!("unexpected {other:?}"),
    }
}

fn seed_search(root: &Path) {
    let bucket = root.join("s");
    for key in [
        "root/a/clip01.mp4",
        "root/b/c/clip02.MP4",
        "root/b/notes.txt",
        "root/x.mp4.txt",
        "other/clip03.mp4",
    ] {
        touch(&bucket.join(key));
    }
    // More than one ListObjectsV2 call's worth of keys.
    for i in 0..1500 {
        touch(&bucket.join("root/many").join(format!("f{i:04}.dat")));
    }
}

fn run_search(s: &S3Session, pattern: &str, max: usize) -> Vec<SearchChunk> {
    let matcher = Matcher::new(pattern).unwrap();
    let mut chunks = Vec::new();
    runtime()
        .block_on(s.search("s", "root/", &matcher, max, |c| chunks.push(c)))
        .unwrap();
    chunks
}

fn matched(chunks: &[SearchChunk]) -> Vec<String> {
    chunks
        .iter()
        .flat_map(|c| c.matches.iter().map(|o| o.key.clone()))
        .collect()
}

#[test]
fn searches_recursively_with_globs_substrings_and_limit() {
    let Some(server) = serve(seed_search) else { return };
    let s = session(&server);

    let chunks = run_search(&s, "*.mp4", 10_000);
    assert_eq!(matched(&chunks), ["root/a/clip01.mp4", "root/b/c/clip02.MP4"]);
    assert!(chunks.len() >= 2, "results stream per listing call");
    let last = chunks.last().unwrap();
    assert!(last.done && !last.limit_reached);
    assert_eq!(last.scanned, 1504);
    assert!(chunks[..chunks.len() - 1].iter().all(|c| !c.done));

    assert_eq!(matched(&run_search(&s, "NOTES", 10_000)), ["root/b/notes.txt"]);
    assert_eq!(matched(&run_search(&s, "b/c/", 10_000)), ["root/b/c/clip02.MP4"]);

    let limited = run_search(&s, "f0", 3);
    assert_eq!(matched(&limited).len(), 3);
    assert!(limited.last().unwrap().limit_reached && limited.last().unwrap().done);
}

#[test]
fn object_head_urls_presign_and_props() {
    let Some(server) = serve(|root| {
        let dir = root.join("s").join("a b");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("视频 1.txt"), b"hello s3ops").unwrap();
    }) else {
        return;
    };
    let s = session(&server);
    let rt = runtime();
    let key = "a b/视频 1.txt";

    let head = rt.block_on(s.head_object("s", key)).unwrap();
    assert!(head.headers.iter().any(|(k, v)| k == "content-length" && v == "11"));
    let props = head.properties(key);
    assert!(props.contains(&("Size".into(), "11 bytes (11 bytes)".into())));
    assert!(rt.block_on(s.head_object("s", "missing")).is_err());

    let urls = rt.block_on(s.web_urls("s", vec![key.into()])).unwrap();
    assert_eq!(
        urls[0].url,
        format!("http://127.0.0.1:{}/s/a%20b/%E8%A7%86%E9%A2%91%201.txt", server.port)
    );
    assert_ne!(urls[0].status, UrlStatus::Public, "anonymous access must be refused");

    let presigned = rt.block_on(s.presign_get("s", key, 600)).unwrap();
    let body = rt.block_on(async { reqwest::get(&presigned).await.unwrap().bytes().await.unwrap() });
    assert_eq!(&body[..], b"hello s3ops");

    // rclone implements few bucket configuration calls; every row must still be present.
    let rows = rt.block_on(s.bucket_props("s")).unwrap();
    assert_eq!(rows.len(), 11);
    assert_eq!(rows[0], ("Region".into(), PropValue::Value("us-east-1".into())));
}

/// Next event other than an Event log line.
fn next_event(core: &CoreHandle) -> Event {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match core.try_recv() {
            Some(Event::Log { .. }) => continue,
            Some(e) => return e,
            None => {}
        }
        assert!(Instant::now() < deadline, "no event");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// --- uploads (M3) ---------------------------------------------------------------------------

/// Core with an unlocked master-password account (no OS keyring involved).
fn core_for(server: &Server, settings: Settings) -> CoreHandle {
    core_with(server, settings, &locked_account(server), &mut Tasks::default())
}

fn locked_account(server: &Server) -> Account {
    let mut acc = account(server.port);
    acc.secret = SecretRef::Master(seal("pw", &Credentials::new(ACCESS_KEY, SECRET_KEY).into()).unwrap());
    acc
}

/// Starts a core on the server's journal and unlocks `acc`; task events restored from the
/// journal on the way go to `tasks`.
fn core_with(server: &Server, settings: Settings, acc: &Account, tasks: &mut Tasks) -> CoreHandle {
    let core = CoreHandle::start(Arc::new(|| {}), &server.journal(), SshPaths::default()).unwrap();
    let account_id = acc.id;
    core.send(Command::SetAccount {
        account: acc.clone(),
        settings,
    });
    let mut until = |core: &CoreHandle, want: fn(&Event) -> bool| loop {
        let e = next_event(core);
        if want(&e) {
            break;
        }
        tasks.apply(e);
    };
    until(&core, |e| matches!(e, Event::NeedMasterPassword { .. }));
    core.send(Command::Unlock {
        account_id,
        password: "pw".into(),
    });
    until(&core, |e| matches!(e, Event::AccountReady { .. }));
    core
}

/// rclone serve s3 answers CreateMultipartUpload with a wrong XML root element
/// (rclone/rclone#10474) that aws-sdk-rust rejects, so these tests stay below the multipart
/// threshold; multipart uploads are covered by the live AWS test.
fn upload_settings() -> Settings {
    let mut s = Settings::default();
    s.upload.multipart_threshold_mib = 16;
    s.upload.concurrent_files = 2;
    s.network.max_retries = 2;
    s.network.retry_base_ms = 100;
    s
}

fn random_file(path: &Path, len: usize) -> Vec<u8> {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut data = vec![0u8; len];
    let mut x: u32 = len as u32 | 1;
    for b in &mut data {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *b = x as u8;
    }
    fs::write(path, &data).unwrap();
    data
}

/// Tracks task states from events until `done` says to stop.
#[derive(Default)]
struct Tasks {
    keys: HashMap<TaskId, String>,
    states: HashMap<TaskId, TaskState>,
    errors: HashMap<TaskId, String>,
    progress: HashMap<TaskId, u64>,
    /// Lowest progress reported since the entry was last cleared.
    lowest: HashMap<TaskId, u64>,
    logs: Vec<String>,
    /// Unanswered conflict prompts: (prompt id, path).
    prompts: VecDeque<(u64, String)>,
    max_running: usize,
}

impl Tasks {
    fn apply(&mut self, event: Event) {
        match event {
            Event::TaskAdded(info) => {
                self.keys.insert(info.id, info.key);
                self.states.insert(info.id, TaskState::Queued);
            }
            Event::TaskState { id, state, error } => {
                self.states.insert(id, state);
                if let Some(e) = error {
                    self.errors.insert(id, e);
                }
                let running = self.states.values().filter(|s| **s == TaskState::Running).count();
                self.max_running = self.max_running.max(running);
            }
            Event::TaskProgress { id, bytes_done, .. } => {
                self.progress.insert(id, bytes_done);
                let low = self.lowest.entry(id).or_insert(bytes_done);
                *low = (*low).min(bytes_done);
            }
            Event::Log { message, .. } => self.logs.push(message),
            Event::ConflictPrompt { prompt_id, path, .. } => self.prompts.push_back((prompt_id, path)),
            Event::TaskUpdated(info) => {
                self.keys.insert(info.id, info.key);
            }
            _ => {}
        }
    }

    fn id(&self, key: &str) -> TaskId {
        *self.keys.iter().find(|(_, k)| *k == key).expect("task exists").0
    }

    fn state(&self, key: &str) -> Option<TaskState> {
        self.states.get(&self.id(key)).copied()
    }

    fn pump_until(&mut self, core: &CoreHandle, secs: u64, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "timed out; states {:?} errors {:?}",
                self.states,
                self.errors
            );
            match core.try_recv() {
                Some(e) => self.apply(e),
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    fn all_finished(&self) -> bool {
        !self.states.is_empty()
            && self
                .states
                .values()
                .all(|s| matches!(s, TaskState::Completed | TaskState::Failed | TaskState::Cancelled))
    }
}

#[test]
fn uploads_files_and_folders_with_bounded_concurrency() {
    let Some(server) = serve(|root| fs::create_dir(root.join("up")).unwrap()) else {
        return;
    };
    let local = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    let small = random_file(&local.path().join("small.bin"), 100 * 1024);
    let big = random_file(&local.path().join("big.bin"), 12 * 1024 * 1024 + 123);
    let nested = random_file(&local.path().join("相册").join("a b").join("照片 1.jpg"), 7_000);
    let core = core_for(&server, upload_settings());
    core.send(Command::EnqueueUploads {
        bucket: "up".into(),
        prefix: "in/".into(),
        paths: vec![
            local.path().join("small.bin"),
            local.path().join("big.bin"),
            local.path().join("相册"),
        ],
    });

    let mut tasks = Tasks::default();
    tasks.pump_until(&core, 60, |t| t.keys.len() == 3 && t.all_finished());
    assert!(tasks.errors.is_empty(), "{:?}", tasks.errors);
    assert!(tasks.max_running <= 2, "ran {} at once", tasks.max_running);
    assert_eq!(tasks.progress[&tasks.id("in/big.bin")], big.len() as u64);

    let stored = server.root.path().join("up").join("in");
    assert_eq!(fs::read(stored.join("small.bin")).unwrap(), small);
    assert_eq!(fs::read(stored.join("big.bin")).unwrap(), big);
    assert_eq!(
        fs::read(stored.join("相册").join("a b").join("照片 1.jpg")).unwrap(),
        nested
    );
}

#[test]
fn cancel_pause_resume_and_bandwidth_limit() {
    let Some(server) = serve(|root| fs::create_dir(root.join("up")).unwrap()) else {
        return;
    };
    let local = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    random_file(&local.path().join("cancel.bin"), 12 * 1024 * 1024);
    let paused = random_file(&local.path().join("pause.bin"), 6 * 1024 * 1024);
    let mut settings = upload_settings();
    settings.network.upload_limit_kibps = 2048; // 2 MiB/s
    let core = core_for(&server, settings);
    let stored = server.root.path().join("up");
    let enqueue = |name: &str| {
        core.send(Command::EnqueueUploads {
            bucket: "up".into(),
            prefix: String::new(),
            paths: vec![local.path().join(name)],
        })
    };
    let mut tasks = Tasks::default();

    // Cancel a running upload: no object appears.
    enqueue("cancel.bin");
    tasks.pump_until(&core, 30, |t| {
        t.keys.len() == 1 && t.progress.get(&t.id("cancel.bin")).is_some_and(|b| *b > 0)
    });
    core.send(Command::TaskCtl {
        id: tasks.id("cancel.bin"),
        action: TaskAction::Cancel,
    });
    tasks.pump_until(&core, 30, |t| t.state("cancel.bin") == Some(TaskState::Cancelled));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!stored.join("cancel.bin").exists());

    // Pause, then resume from zero; the bandwidth limit makes 6 MiB take about 3 s.
    let started = Instant::now();
    enqueue("pause.bin");
    tasks.pump_until(&core, 30, |t| {
        t.keys.len() == 2 && t.progress.get(&t.id("pause.bin")).is_some_and(|b| *b > 0)
    });
    let id = tasks.id("pause.bin");
    core.send(Command::TaskCtl {
        id,
        action: TaskAction::Pause,
    });
    tasks.pump_until(&core, 30, |t| t.state("pause.bin") == Some(TaskState::Paused));
    let resumed = Instant::now();
    core.send(Command::TaskCtl {
        id,
        action: TaskAction::Resume,
    });
    tasks.pump_until(&core, 60, |t| t.state("pause.bin") == Some(TaskState::Completed));
    assert!(
        resumed.elapsed() >= Duration::from_millis(2500),
        "limit ignored: {:?}",
        resumed.elapsed()
    );
    assert!(started.elapsed() < Duration::from_secs(60));
    assert_eq!(fs::read(stored.join("pause.bin")).unwrap(), paused);
}

#[test]
fn upload_to_missing_bucket_fails_with_error() {
    let Some(server) = serve(|root| fs::create_dir(root.join("up")).unwrap()) else {
        return;
    };
    let local = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    random_file(&local.path().join("x.bin"), 10);
    let core = core_for(&server, upload_settings());
    core.send(Command::EnqueueUploads {
        bucket: "missing".into(),
        prefix: String::new(),
        paths: vec![local.path().join("x.bin")],
    });
    let mut tasks = Tasks::default();
    tasks.pump_until(&core, 60, |t| t.keys.len() == 1 && t.all_finished());
    assert_eq!(tasks.state("x.bin"), Some(TaskState::Failed));
    assert!(!tasks.errors[&tasks.id("x.bin")].is_empty());

    core.send(Command::TaskCtl {
        id: tasks.id("x.bin"),
        action: TaskAction::Retry,
    });
    tasks.pump_until(&core, 30, |t| t.state("x.bin") == Some(TaskState::Queued));
    tasks.pump_until(&core, 60, |t| t.state("x.bin") == Some(TaskState::Failed));
}

// --- downloads (M4) -------------------------------------------------------------------------

impl Tasks {
    /// Newest task for `key` (one key can be downloaded several times).
    fn newest(&self, key: &str) -> TaskId {
        *self
            .keys
            .iter()
            .filter(|(_, k)| *k == key)
            .map(|(id, _)| id)
            .max()
            .expect("task exists")
    }

    fn state_of(&self, id: TaskId) -> Option<TaskState> {
        self.states.get(&id).copied()
    }
}

fn download_settings() -> Settings {
    let mut s = Settings::default();
    s.download.concurrent_files = 3;
    s.download.ranges_per_file = 3;
    s.download.multithread_threshold_mib = 1;
    s.download.chunk_size_mib = 1;
    s.network.max_retries = 2;
    s.network.retry_base_ms = 100;
    s
}

fn no_part_files(dir: &Path) -> bool {
    fs::read_dir(dir).unwrap().all(|e| {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        !name.ends_with(".s3ops-part") && (!e.file_type().unwrap().is_dir() || no_part_files(&e.path()))
    })
}

#[test]
fn downloads_files_and_folders_in_ranges() {
    let mut seeded = HashMap::new();
    let Some(server) = serve(|root| {
        let b = root.join("dl");
        seeded.insert("big", random_file(&b.join("p").join("big.bin"), 5 * 1024 * 1024 + 5));
        seeded.insert("c", random_file(&b.join("p").join("a").join("b").join("c.txt"), 10));
        seeded.insert("cjk", random_file(&b.join("p").join("a").join("视频 1.mp4"), 3000));
        seeded.insert("empty", random_file(&b.join("p").join("a").join("empty.bin"), 0));
        for i in 0..8 {
            random_file(&b.join("p").join("a").join(format!("n{i}.bin")), 200_000 + i);
        }
        random_file(&b.join("p").join("x.txt"), 5);
        random_file(&b.join("other").join("ignored.txt"), 5);
    }) else {
        return;
    };
    let local = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    fs::write(local.path().join("x.txt"), b"mine").unwrap();
    let core = core_for(&server, download_settings());
    core.send(Command::EnqueueDownloads {
        bucket: "dl".into(),
        root: "p/".into(),
        files: vec![("p/big.bin".into(), 5 * 1024 * 1024 + 5), ("p/x.txt".into(), 5)],
        prefixes: vec!["p/a/".into()],
        target_dir: local.path().to_path_buf(),
    });

    let mut tasks = Tasks::default();
    // TRF-9: the existing x.txt is reported once; Skip leaves it alone.
    tasks.pump_until(&core, 60, |t| !t.prompts.is_empty());
    let (prompt_id, path) = tasks.prompts.pop_front().unwrap();
    assert!(path.ends_with("x.txt"), "{path}");
    core.send(Command::ResolveConflict {
        prompt_id,
        choice: ConflictChoice::Skip,
        apply_all: false,
    });
    tasks.pump_until(&core, 60, |t| t.keys.len() == 13 && t.all_finished());
    assert!(tasks.prompts.is_empty());
    let x = tasks.id("p/x.txt");
    assert_eq!(tasks.state_of(x), Some(TaskState::Cancelled));
    assert!(tasks.errors[&x].starts_with("Skipped"), "{:?}", tasks.errors);
    tasks.errors.remove(&x);
    assert!(tasks.errors.is_empty(), "{:?}", tasks.errors);
    assert!(tasks.max_running <= 3, "ran {} at once", tasks.max_running);
    assert_eq!(fs::read(local.path().join("x.txt")).unwrap(), b"mine");

    assert_eq!(fs::read(local.path().join("big.bin")).unwrap(), seeded["big"]);
    assert_eq!(tasks.progress[&tasks.id("p/big.bin")], seeded["big"].len() as u64);
    // FIL-3 AC: folder p/a/ lands as <target>/a/b/c.txt.
    let a = local.path().join("a");
    assert_eq!(fs::read(a.join("b").join("c.txt")).unwrap(), seeded["c"]);
    assert_eq!(fs::read(a.join("视频 1.mp4")).unwrap(), seeded["cjk"]);
    assert_eq!(fs::read(a.join("empty.bin")).unwrap(), seeded["empty"]);
    assert_eq!(fs::read(a.join("n7.bin")).unwrap().len(), 200_007);
    assert!(!local.path().join("other").exists());
    assert!(no_part_files(local.path()));
    // LOG-1: every state change is in the Event log.
    for state in ["Queued", "Running", "Completed"] {
        let line = format!("Download p/big.bin: {state}");
        assert!(tasks.logs.contains(&line), "missing {line:?}");
    }
}

#[test]
fn download_resumes_after_restart_and_restarts_on_change() {
    const SIZE: usize = 8 * 1024 * 1024;
    let mut original = Vec::new();
    let Some(server) = serve(|root| original = random_file(&root.join("dl").join("big.bin"), SIZE)) else {
        return;
    };
    let local = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    let mut settings = download_settings();
    settings.download.ranges_per_file = 2;
    settings.network.download_limit_kibps = 2048; // 8 MiB take about 4 s
    let acc = locked_account(&server);
    let download = |dir: &str| Command::EnqueueDownloads {
        bucket: "dl".into(),
        root: String::new(),
        files: vec![("big.bin".into(), SIZE as u64)],
        prefixes: Vec::new(),
        target_dir: local.path().join(dir),
    };

    // 1. Kill the app mid-download (drop the core; the journal survives).
    let mut tasks = Tasks::default();
    let core = core_with(&server, settings.clone(), &acc, &mut tasks);
    core.send(download("one"));
    tasks.pump_until(&core, 30, |t| {
        t.keys.len() == 1 && t.progress.get(&t.id("big.bin")).is_some_and(|b| *b >= 3 * 1024 * 1024)
    });
    // Chunk rows are committed at least once per second.
    std::thread::sleep(Duration::from_millis(1200));
    let id = tasks.id("big.bin");
    drop(core);
    let target = local.path().join("one").join("big.bin");
    assert!(!target.exists());
    assert!(local.path().join("one").join("big.bin.s3ops-part").exists());

    // 2. Restart: the task comes back Paused with its finished chunks; Resume fetches only the
    //    missing ones and the result is byte-identical (TRF-6 AC).
    let mut tasks = Tasks::default();
    let core = core_with(&server, settings.clone(), &acc, &mut tasks);
    tasks.pump_until(&core, 10, |t| {
        t.state_of(id) == Some(TaskState::Paused) && t.progress.contains_key(&id)
    });
    let restored = tasks.progress[&id];
    assert!(restored >= 1024 * 1024, "restored only {restored} bytes");
    tasks.lowest.clear();
    core.send(Command::TaskCtl {
        id,
        action: TaskAction::Resume,
    });
    tasks.pump_until(&core, 60, |t| t.state_of(id) == Some(TaskState::Completed));
    assert!(tasks.lowest[&id] >= restored, "resume started over: {:?}", tasks.lowest);
    assert_eq!(fs::read(&target).unwrap(), original);
    assert!(no_part_files(local.path()));

    // 3. The object changes while paused: the partial data is discarded and the download
    //    restarts from zero with the new content.
    core.send(download("two"));
    tasks.pump_until(&core, 30, |t| {
        let newest = t.newest("big.bin");
        newest > id && t.progress.get(&newest).is_some_and(|b| *b >= 2 * 1024 * 1024)
    });
    let second = tasks.newest("big.bin");
    core.send(Command::TaskCtl {
        id: second,
        action: TaskAction::Pause,
    });
    tasks.pump_until(&core, 30, |t| t.state_of(second) == Some(TaskState::Paused));
    // Same size, different content: only the ETag tells.
    let mut changed = original.clone();
    changed[0] ^= 0xff;
    changed[SIZE - 1] ^= 0xff;
    fs::write(server.root.path().join("dl").join("big.bin"), &changed).unwrap();
    core.send(Command::TaskCtl {
        id: second,
        action: TaskAction::Resume,
    });
    tasks.pump_until(&core, 60, |t| t.state_of(second) == Some(TaskState::Completed));
    assert_eq!(fs::read(local.path().join("two").join("big.bin")).unwrap(), changed);
    assert!(
        tasks.logs.iter().any(|l| l.contains("changed on the server")),
        "{:?}",
        tasks.logs
    );

    // 4. Cancel drops the partial file; Retry starts from zero and completes.
    core.send(download("three"));
    tasks.pump_until(&core, 30, |t| {
        let id = t.newest("big.bin");
        id > second && t.progress.get(&id).is_some_and(|b| *b > 0)
    });
    let third = tasks.newest("big.bin");
    core.send(Command::TaskCtl {
        id: third,
        action: TaskAction::Cancel,
    });
    tasks.pump_until(&core, 30, |t| t.state_of(third) == Some(TaskState::Cancelled));
    let part = local.path().join("three").join("big.bin.s3ops-part");
    let deadline = Instant::now() + Duration::from_secs(5);
    while part.exists() {
        assert!(Instant::now() < deadline, "cancel kept the partial file");
        std::thread::sleep(Duration::from_millis(20));
    }
    tasks.pump_until(&core, 10, |t| t.progress[&third] == 0);
    core.send(Command::TaskCtl {
        id: third,
        action: TaskAction::Retry,
    });
    tasks.pump_until(&core, 60, |t| t.state_of(third) == Some(TaskState::Completed));
    assert_eq!(fs::read(local.path().join("three").join("big.bin")).unwrap(), changed);
}

// --- conflicts and settings (M5) ------------------------------------------------------------

impl Tasks {
    /// Answers the next prompt with `choice`; returns its path.
    fn answer(&mut self, core: &CoreHandle, choice: ConflictChoice, apply_all: bool) -> String {
        self.pump_until(core, 60, |t| !t.prompts.is_empty());
        let (prompt_id, path) = self.prompts.pop_front().unwrap();
        core.send(Command::ResolveConflict {
            prompt_id,
            choice,
            apply_all,
        });
        path
    }
}

#[test]
fn download_conflicts_overwrite_skip_rename_and_apply_to_all() {
    let Some(server) = serve(|root| {
        for name in ["a", "b", "c", "d"] {
            let dir = root.join("cf").join("p");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("{name}.txt")), format!("new {name}")).unwrap();
        }
    }) else {
        return;
    };
    let local = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    for name in ["a", "b", "c", "d"] {
        fs::write(local.path().join(format!("{name}.txt")), b"old").unwrap();
    }
    let core = core_for(&server, download_settings());
    core.send(Command::EnqueueDownloads {
        bucket: "cf".into(),
        root: "p/".into(),
        files: Vec::new(),
        prefixes: vec!["p/".into()],
        target_dir: local.path().to_path_buf(),
    });
    let mut tasks = Tasks::default();
    let name = |path: String| Path::new(&path).file_name().unwrap().to_string_lossy().into_owned();
    let overwritten = name(tasks.answer(&core, ConflictChoice::Overwrite, false));
    let renamed = name(tasks.answer(&core, ConflictChoice::Rename, false));
    let skipped = name(tasks.answer(&core, ConflictChoice::Skip, true));
    tasks.pump_until(&core, 60, |t| t.keys.len() == 4 && t.all_finished());
    // "Apply to all" answered the fourth conflict without asking.
    assert!(tasks.prompts.is_empty(), "{:?}", tasks.prompts);
    let content = |n: &str| fs::read_to_string(local.path().join(n)).unwrap();
    let new = |n: &str| format!("new {}", n.trim_end_matches(".txt"));
    assert_eq!(content(&overwritten), new(&overwritten));
    assert_eq!(content(&renamed), "old");
    let numbered = s3ops_core::transfer::numbered_name(&renamed, 1);
    assert_eq!(content(&numbered), new(&renamed));
    assert_eq!(content(&skipped), "old");
    let fourth = ["a.txt", "b.txt", "c.txt", "d.txt"]
        .into_iter()
        .find(|n| ![&overwritten, &renamed, &skipped].contains(&&n.to_string()))
        .unwrap();
    assert_eq!(content(fourth), "old");
    let skipped_tasks = tasks.errors.values().filter(|e| e.starts_with("Skipped")).count();
    assert_eq!(skipped_tasks, 2, "{:?}", tasks.errors);
    assert!(no_part_files(local.path()));
}

#[test]
fn upload_conflicts_rename_to_a_free_key_and_overwrite() {
    let Some(server) = serve(|root| {
        let b = root.join("up");
        fs::create_dir_all(&b).unwrap();
        fs::write(b.join("k.txt"), b"old").unwrap();
        fs::write(b.join("k (1).txt"), b"old 1").unwrap();
    }) else {
        return;
    };
    let local = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    fs::write(local.path().join("k.txt"), b"mine").unwrap();
    let core = core_for(&server, upload_settings());
    let upload = || Command::EnqueueUploads {
        bucket: "up".into(),
        prefix: String::new(),
        paths: vec![local.path().join("k.txt")],
    };
    let stored = server.root.path().join("up");
    let mut tasks = Tasks::default();

    // Rename skips the taken "k (1).txt" and lands on "k (2).txt".
    core.send(upload());
    assert_eq!(tasks.answer(&core, ConflictChoice::Rename, false), "up/k.txt");
    tasks.pump_until(&core, 60, |t| t.keys.len() == 1 && t.all_finished());
    assert!(tasks.errors.is_empty(), "{:?}", tasks.errors);
    assert!(tasks.keys.values().any(|k| k == "k (2).txt"), "{:?}", tasks.keys);
    assert_eq!(fs::read(stored.join("k (2).txt")).unwrap(), b"mine");
    assert_eq!(fs::read(stored.join("k.txt")).unwrap(), b"old");
    assert_eq!(fs::read(stored.join("k (1).txt")).unwrap(), b"old 1");

    // Overwrite replaces the object.
    core.send(upload());
    tasks.answer(&core, ConflictChoice::Overwrite, false);
    tasks.pump_until(&core, 60, |t| t.keys.len() == 2 && t.all_finished());
    assert_eq!(fs::read(stored.join("k.txt")).unwrap(), b"mine");
}

#[test]
fn updated_settings_apply_to_files_started_afterwards() {
    let Some(server) = serve(|root| {
        for i in 0..6 {
            random_file(&root.join("st").join(format!("f{i}.bin")), 300_000);
        }
    }) else {
        return;
    };
    let local = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    let mut settings = download_settings();
    settings.download.concurrent_files = 1;
    settings.network.download_limit_kibps = 1024;
    let core = core_for(&server, settings.clone());
    let download = |dir: &str, files: std::ops::Range<usize>| Command::EnqueueDownloads {
        bucket: "st".into(),
        root: String::new(),
        files: files.map(|i| (format!("f{i}.bin"), 300_000)).collect(),
        prefixes: Vec::new(),
        target_dir: local.path().join(dir),
    };
    let mut tasks = Tasks::default();
    core.send(download("one", 0..3));
    tasks.pump_until(&core, 60, |t| t.keys.len() == 3 && t.all_finished());
    assert_eq!(tasks.max_running, 1);

    settings.download.concurrent_files = 3;
    core.send(Command::UpdateSettings(settings));
    tasks.max_running = 0;
    core.send(download("two", 3..6));
    tasks.pump_until(&core, 60, |t| t.keys.len() == 6 && t.all_finished());
    assert!(tasks.max_running >= 2, "still ran {} at once", tasks.max_running);
    assert!(tasks.errors.is_empty(), "{:?}", tasks.errors);
}

// --- server-side copy, move and delete ----------------------------------------------------------

#[test]
fn copies_moves_and_deletes_files_and_folders() {
    let Some(server) = serve(|root| {
        for key in ["ops/p/a.txt", "ops/p/sub/b.txt"] {
            touch(&root.join(key));
        }
    }) else {
        return;
    };
    let core = core_for(&server, upload_settings());
    let ops = server.root.path().join("ops");

    // Copy into `q/`: the destination mirrors the selection below the root, sources stay put.
    core.send(Command::EnqueueCopies {
        bucket: "ops".into(),
        root: "p/".into(),
        dest_prefix: "q/".into(),
        files: vec![("p/a.txt".to_owned(), 1)],
        prefixes: vec!["p/sub/".to_owned()],
        as_move: false,
    });
    let mut tasks = Tasks::default();
    tasks.pump_until(&core, 60, |t| t.keys.len() == 2 && t.all_finished());
    assert!(tasks.errors.is_empty(), "{:?}", tasks.errors);
    assert_eq!(fs::read(ops.join("q/a.txt")).unwrap(), b"x");
    assert_eq!(fs::read(ops.join("q/sub/b.txt")).unwrap(), b"x");
    assert!(ops.join("p/a.txt").exists() && ops.join("p/sub/b.txt").exists());

    // Move into `r/`: same layout, but each source is deleted once its copy completed.
    core.send(Command::EnqueueCopies {
        bucket: "ops".into(),
        root: "p/".into(),
        dest_prefix: "r/".into(),
        files: vec![("p/a.txt".to_owned(), 1)],
        prefixes: vec!["p/sub/".to_owned()],
        as_move: true,
    });
    tasks.pump_until(&core, 60, |t| t.keys.len() == 4 && t.all_finished());
    assert!(tasks.errors.is_empty(), "{:?}", tasks.errors);
    assert_eq!(fs::read(ops.join("r/a.txt")).unwrap(), b"x");
    assert_eq!(fs::read(ops.join("r/sub/b.txt")).unwrap(), b"x");
    assert!(!ops.join("p/a.txt").exists(), "move left the source behind");
    assert!(!ops.join("p/sub/b.txt").exists(), "move left the source behind");

    // Delete: a folder key removes everything below it, a plain key one object. `top.bin` is
    // created through S3 (not straight on disk): rclone serve caches directory listings for five
    // minutes and would answer the DELETE with success without removing an unseen file.
    let src = tempfile::Builder::new().prefix("s3ops-src-").tempdir().unwrap();
    fs::write(src.path().join("top.bin"), b"z").unwrap();
    core.send(Command::EnqueueUploads {
        bucket: "ops".into(),
        prefix: String::new(),
        paths: vec![src.path().join("top.bin")],
    });
    tasks.pump_until(&core, 60, |t| t.keys.len() == 5 && t.all_finished());
    assert!(tasks.errors.is_empty(), "{:?}", tasks.errors);
    core.send(Command::EnqueueDeletes {
        bucket: "ops".into(),
        keys: vec!["q/".to_owned(), "top.bin".to_owned()],
    });
    tasks.pump_until(&core, 60, |t| t.keys.len() == 7 && t.all_finished());
    assert!(tasks.errors.is_empty(), "{:?}", tasks.errors);
    // rclone also removes directories that became empty, so a missing `q` counts as deleted.
    let left = fs::read_dir(ops.join("q")).map_or(0, |d| d.count());
    assert_eq!(left, 0, "folder delete left objects");
    assert!(!ops.join("top.bin").exists());
}

#[test]
fn paste_onto_the_source_is_refused_with_a_log() {
    let Some(server) = serve(|root| fs::create_dir(root.join("ref")).unwrap()) else {
        return;
    };
    let core = core_for(&server, upload_settings());
    core.send(Command::EnqueueCopies {
        bucket: "ref".into(),
        root: "p/".into(),
        dest_prefix: "p/".into(),
        files: vec![("p/a.txt".to_owned(), 1)],
        prefixes: Vec::new(),
        as_move: false,
    });
    let mut tasks = Tasks::default();
    tasks.pump_until(&core, 20, |t| t.logs.iter().any(|m| m.contains("Paste refused")));
    assert!(tasks.keys.is_empty(), "a refused paste must queue nothing");
}

// --- folders: New folder and Rename -------------------------------------------------------------

#[test]
fn creates_folders_only_into_free_keys() {
    let Some(server) = serve(|root| touch(&root.join("mk").join("p").join("existing.txt"))) else {
        return;
    };
    let s = session(&server);
    runtime().block_on(async {
        // `p/` holds an object: nothing is written, and the call says so.
        assert_eq!(s.create_folder("mk", "p/").await.unwrap(), false);

        // The marker path (empty target) needs real S3 semantics: rclone's local backend stores
        // keys ending in `/` unreliably — it can answer 500 or drop the slash — so only a clean
        // result counts here; `live_aws.rs` covers markers and idempotence on AWS.
        let made = s.create_folder("mk", "p/a/b/").await;
        assert!(matches!(made, Ok(_) | Err(CoreError::S3 { .. })), "{made:?}");
    });
}

#[test]
fn renames_files_and_folders_through_core() {
    let Some(server) = serve(|root| {
        for key in ["ops/p/old.txt", "ops/p/dir/in.txt", "ops/p/taken.txt"] {
            touch(&root.join(key));
        }
    }) else {
        return;
    };
    let core = core_for(&server, upload_settings());
    let ops = server.root.path().join("ops");
    let mut tasks = Tasks::default();

    // File rename: one Move task swaps the key.
    core.send(Command::Rename { bucket: "ops".into(), key: "p/old.txt".into(), name: "new.txt".into() });
    match next_event(&core) {
        Event::Renamed { result: Ok(()), .. } => {}
        other => panic!("expected a successful Renamed, got {other:?}"),
    }
    tasks.pump_until(&core, 60, |t| t.keys.len() == 1 && t.all_finished());
    assert!(tasks.errors.is_empty(), "{:?}", tasks.errors);
    assert_eq!(fs::read(ops.join("p/new.txt")).unwrap(), b"x");
    assert!(!ops.join("p/old.txt").exists(), "rename left the source behind");

    // Folder rename: every object below moves, sources go away.
    core.send(Command::Rename { bucket: "ops".into(), key: "p/dir/".into(), name: "renamed".into() });
    match next_event(&core) {
        Event::Renamed { result: Ok(()), .. } => {}
        other => panic!("expected a successful Renamed, got {other:?}"),
    }
    tasks.pump_until(&core, 60, |t| t.keys.len() == 2 && t.all_finished());
    assert!(tasks.errors.is_empty(), "{:?}", tasks.errors);
    assert_eq!(fs::read(ops.join("p/renamed/in.txt")).unwrap(), b"x");
    let left = fs::read_dir(ops.join("p/dir")).map_or(0, |d| d.count());
    assert_eq!(left, 0, "folder rename left objects behind");

    // Refusals arrive as an error and queue no task.
    core.send(Command::Rename { bucket: "ops".into(), key: "p/new.txt".into(), name: "new.txt".into() });
    match next_event(&core) {
        Event::Renamed { result: Err(e), .. } => assert!(e.contains("different"), "{e}"),
        other => panic!("expected a refused Renamed, got {other:?}"),
    }
    core.send(Command::Rename { bucket: "ops".into(), key: "p/new.txt".into(), name: "taken.txt".into() });
    match next_event(&core) {
        Event::Renamed { result: Err(e), .. } => assert!(e.contains("already exists"), "{e}"),
        other => panic!("expected a refused Renamed, got {other:?}"),
    }
    // Give a stray task two seconds to show up; none must arrive after the refusals.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match core.try_recv() {
            Some(e) => tasks.apply(e),
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    assert_eq!(tasks.keys.len(), 2, "a refused rename must queue nothing");
    assert!(tasks.errors.is_empty(), "{:?}", tasks.errors);
}
