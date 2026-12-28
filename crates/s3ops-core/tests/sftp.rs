//! SFTP accounts against local servers on 127.0.0.1: OpenSSH `sshd` (key and agent logins) and
//! `rclone serve sftp` (password logins). Tests are skipped when the program is missing. The
//! user's own `~/.ssh` is never touched.
//!
//! `sshd` serves the real file system, so nothing here sends delete tasks to it; they only run
//! against rclone, whose root is a temporary folder.
#![cfg(unix)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use s3ops_core::config::{Account, SecretRef, Settings, SftpConfig, SftpLogin};
use s3ops_core::events::{Command, Event};
use s3ops_core::secrets::{Secret, seal};
use s3ops_core::service::CoreHandle;
use s3ops_core::sftp::SshPaths;
use s3ops_core::storage::{BucketInfo, Page};
use s3ops_core::transfer::{ConflictChoice, TaskAction, TaskId, TaskState};

const HOST: &str = "127.0.0.1";

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind((HOST, 0)).unwrap().local_addr().unwrap().port()
}

fn wait_for(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while TcpStream::connect((HOST, port)).is_err() {
        assert!(Instant::now() < deadline, "server did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn keygen(file: &Path, kind: &str, passphrase: &str) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let status = Process::new("ssh-keygen")
        .args(["-q", "-t", kind, "-N", passphrase, "-f"])
        .arg(file)
        .status()
        .unwrap();
    assert!(status.success());
}

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap()
}

fn user() -> String {
    let out = Process::new("id").arg("-un").output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// An sshd accepting the keys in `home/.ssh/*.pub`; `home` stands in for the user's home of the
/// client side and `files` holds what the tests work on.
struct Sshd {
    port: u16,
    home: tempfile::TempDir,
    files: PathBuf,
    _child: Killed,
}

fn sshd(keys: &[(&str, &str, &str)]) -> Option<Sshd> {
    let program = ["/usr/sbin/sshd", "/usr/bin/sshd"]
        .into_iter()
        .find(|p| Path::new(p).exists());
    let Some(program) = program else {
        eprintln!("skipping: no sshd");
        return None;
    };
    let home = temp();
    let dir = home.path().canonicalize().unwrap();
    let server = dir.join("server");
    keygen(&server.join("host"), "ed25519", "");
    let mut authorized = String::new();
    for (name, kind, passphrase) in keys {
        let file = dir.join(".ssh").join(name);
        keygen(&file, kind, passphrase);
        authorized += &fs::read_to_string(file.with_extension("pub")).unwrap();
    }
    fs::write(server.join("authorized_keys"), authorized).unwrap();
    let files = dir.join("files");
    fs::create_dir(&files).unwrap();
    let port = free_port();
    let config = format!(
        "ListenAddress {HOST}:{port}\nHostKey {0}/host\nPidFile none\nAuthorizedKeysFile {0}/authorized_keys\n\
         StrictModes no\nUsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n\
         Subsystem sftp internal-sftp\n",
        server.display()
    );
    fs::write(server.join("config"), config).unwrap();
    let child = Process::new(program)
        .args(["-D", "-e", "-f"])
        .arg(server.join("config"))
        .stderr(fs::File::create(server.join("log")).unwrap())
        .spawn()
        .unwrap();
    wait_for(port);
    Some(Sshd {
        port,
        home,
        files,
        _child: Killed(child),
    })
}

impl Sshd {
    fn paths(&self) -> SshPaths {
        SshPaths::in_dir(self.home.path())
    }

    fn account(&self, key: &str) -> Account {
        self.account_at(key, self.port)
    }

    fn account_at(&self, key: &str, port: u16) -> Account {
        let config = SftpConfig {
            login: SftpLogin::Key {
                host: HOST.into(),
                port,
                user: user(),
                key_file: format!("~/.ssh/{key}"),
            },
            start_dir: self.files.to_str().unwrap().into(),
        };
        Account::new_sftp("sshd", config)
    }

    /// Key prefix of the working folder.
    fn root(&self) -> String {
        format!("{}/", self.files.to_str().unwrap().trim_start_matches('/'))
    }
}

fn settings() -> Settings {
    let mut s = Settings::default();
    s.network.max_retries = 3;
    s.network.retry_base_ms = 100;
    s.download.chunk_size_mib = 1;
    s
}

/// A core with everything it reported so far.
struct Client {
    core: CoreHandle,
    states: HashMap<TaskId, (String, TaskState)>,
    errors: Vec<String>,
    progress: HashMap<TaskId, u64>,
    logs: Vec<String>,
    /// Answer to every conflict prompt.
    on_conflict: ConflictChoice,
    req: u64,
}

impl Client {
    fn start(journal: &Path, ssh: SshPaths) -> Self {
        Self {
            core: CoreHandle::start(Arc::new(|| {}), &journal.join("transfers.db"), ssh).unwrap(),
            states: HashMap::new(),
            errors: Vec::new(),
            progress: HashMap::new(),
            logs: Vec::new(),
            on_conflict: ConflictChoice::Skip,
            req: 0,
        }
    }

    /// Opens `account` like the GUI does, accepting the host key once.
    fn open(&mut self, account: &Account, settings: Settings) -> Result<BucketInfo, String> {
        self.core.send(Command::SetAccount {
            account: account.clone(),
            settings,
        });
        if matches!(account.secret, SecretRef::Master(_)) {
            self.core.send(Command::Unlock {
                account_id: account.id,
                password: "pw".into(),
            });
        }
        self.wait(|e| matches!(e, Event::AccountReady { .. }).then_some(()));
        self.core.send(Command::ListBuckets);
        let mut unknown = None;
        let result = self.wait(|e| match e {
            Event::UnknownHostKey { key, test: false } => {
                unknown = Some(key.clone());
                None
            }
            Event::Buckets { result, .. } => Some(result.clone()),
            _ => None,
        });
        let result = match unknown {
            Some(key) => {
                assert!(result.is_err());
                self.core.send(Command::TrustHostKey(key));
                self.core.send(Command::ListBuckets);
                self.wait(|e| match e {
                    Event::UnknownHostKey { .. } => panic!("asked again"),
                    Event::Buckets { result, .. } => Some(result.clone()),
                    _ => None,
                })
            }
            None => result,
        };
        result.map(|mut b| b.remove(0))
    }

    fn next(&mut self) -> Option<Event> {
        let event = self.core.try_recv()?;
        match &event {
            Event::TaskAdded(info) => {
                self.states.insert(info.id, (info.key.clone(), TaskState::Queued));
            }
            Event::TaskState { id, state, error } => {
                self.states.get_mut(id).unwrap().1 = *state;
                self.errors.extend(error.clone());
            }
            Event::TaskProgress { id, bytes_done, .. } => {
                self.progress.insert(*id, *bytes_done);
            }
            Event::Log { message, .. } => self.logs.push(message.clone()),
            Event::ConflictPrompt { prompt_id, .. } => self.core.send(Command::ResolveConflict {
                prompt_id: *prompt_id,
                choice: self.on_conflict,
                apply_all: false,
            }),
            _ => {}
        }
        Some(event)
    }

    fn wait<T>(&mut self, mut want: impl FnMut(&Event) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            match self.next() {
                Some(e) => {
                    if let Some(found) = want(&e) {
                        return found;
                    }
                }
                None => std::thread::sleep(Duration::from_millis(5)),
            }
            assert!(
                Instant::now() < deadline,
                "timed out: {:?} {:?}",
                self.states,
                self.logs
            );
        }
    }

    /// Sends `command` and waits until its tasks (at least one) ended; returns the end states
    /// by key.
    fn run_tasks(&mut self, command: Command) -> BTreeMap<String, TaskState> {
        let before: Vec<TaskId> = self.states.keys().copied().collect();
        self.core.send(command);
        let ended = |s: TaskState| matches!(s, TaskState::Completed | TaskState::Failed | TaskState::Cancelled);
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            while self.next().is_some() {}
            let new: Vec<_> = self.states.iter().filter(|(id, _)| !before.contains(id)).collect();
            if !new.is_empty() && new.iter().all(|(_, (_, s))| ended(*s)) {
                return new.into_iter().map(|(_, (k, s))| (k.clone(), *s)).collect();
            }
            assert!(
                Instant::now() < deadline,
                "timed out: {:?} {:?}",
                self.states,
                self.logs
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn page(&mut self, prefix: &str, start_token: Option<String>, page_size: u32) -> Result<Page, String> {
        self.req += 1;
        let req = self.req;
        self.core.send(Command::ListPage {
            req_id: req,
            bucket: String::new(),
            prefix: prefix.into(),
            start_token,
            page_size,
        });
        self.wait(|e| match e {
            Event::Page { req_id, result } if *req_id == req => Some(result.clone()),
            _ => None,
        })
    }

    fn upload(&mut self, prefix: &str, paths: Vec<PathBuf>) -> BTreeMap<String, TaskState> {
        self.run_tasks(Command::EnqueueUploads {
            bucket: String::new(),
            prefix: prefix.into(),
            paths,
        })
    }

    fn rename(&mut self, key: &str, name: &str) -> Result<(), String> {
        self.core.send(Command::Rename {
            bucket: String::new(),
            key: key.into(),
            name: name.into(),
        });
        self.wait(|e| match e {
            Event::Renamed { result, .. } => Some(result.clone()),
            _ => None,
        })
    }
}

fn download(root: &str, files: &[(&str, u64)], prefixes: &[&str], target: &Path) -> Command {
    Command::EnqueueDownloads {
        bucket: String::new(),
        root: root.into(),
        files: files.iter().map(|(f, size)| (format!("{root}{f}"), *size)).collect(),
        prefixes: prefixes.iter().map(|p| format!("{root}{p}")).collect(),
        target_dir: target.into(),
    }
}

fn noise(len: usize) -> Vec<u8> {
    let mut x = len as u32 | 1;
    std::iter::repeat_with(|| {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x as u8
    })
    .take(len)
    .collect()
}

fn completed(e: &Event) -> Option<()> {
    let done = matches!(
        e,
        Event::TaskState {
            state: TaskState::Completed,
            ..
        }
    );
    done.then_some(())
}

#[test]
fn browses_and_manages_files() {
    let Some(server) = sshd(&[("id", "ed25519", "")]) else {
        return;
    };
    let (f, root) = (&server.files, server.root());
    fs::create_dir_all(f.join("dir b/sub")).unwrap();
    fs::create_dir(f.join("a")).unwrap();
    fs::write(f.join("x.txt"), "x").unwrap();
    fs::write(f.join("dir b/sub/视频 1.mp4"), "12345").unwrap();
    symlink("dir b", f.join("link")).unwrap();
    symlink("nowhere", f.join("dangling")).unwrap();
    let mut c = Client::start(server.home.path(), server.paths());
    let top = c.open(&server.account("id"), settings()).unwrap();
    assert_eq!((top.name.as_str(), top.home.as_deref()), ("", Some(root.as_str())));

    // Two pages; a symlink to a folder is a folder.
    let first = c.page(&root, None, 4).unwrap();
    let name = |k: &str| format!("{root}{k}");
    assert_eq!(first.folders, [name("a/"), name("dir b/"), name("link/")]);
    assert_eq!(first.objects[0].key, name("dangling"));
    let second = c.page(&root, first.next_token, 4).unwrap();
    let x = &second.objects[0];
    assert_eq!((&x.key, x.size, &second.next_token), (&name("x.txt"), 1, &None));
    assert!(x.last_modified.is_some() && x.storage_class.as_deref().unwrap().starts_with("-rw"));
    assert!(c.page(&name("none/"), None, 4).unwrap_err().contains("no such file"));

    // Recursive search does not loop through symlinked folders.
    c.core.send(Command::Search {
        req_id: 900,
        bucket: String::new(),
        prefix: root.clone(),
        pattern: "*.mp4".into(),
    });
    let mut found = Vec::new();
    c.wait(|e| match e {
        Event::Search { req_id: 900, result } => {
            let chunk = result.as_ref().unwrap();
            found.extend(chunk.matches.iter().map(|o| o.key.clone()));
            chunk.done.then_some(())
        }
        _ => None,
    });
    assert_eq!(found, [name("dir b/sub/视频 1.mp4")]);

    c.core.send(Command::HeadObject {
        req_id: 901,
        bucket: String::new(),
        key: name("x.txt"),
    });
    let head = c.wait(|e| match e {
        Event::ObjectHead { result, .. } => Some(result.clone().unwrap()),
        _ => None,
    });
    let rows = head.properties("");
    assert!(
        rows.iter().any(|(k, v)| k == "Permissions" && v.starts_with("-rw")),
        "{rows:?}"
    );

    // S3-only requests are answered, not ignored.
    c.core.send(Command::WebUrls {
        req_id: 902,
        bucket: String::new(),
        keys: vec![name("x.txt")],
    });
    assert!(c.wait(|e| match e {
        Event::WebUrls { result, .. } => Some(result.is_err()),
        _ => None,
    }));

    // Folders and native renames, never over something that exists.
    for expected in [Ok(true), Ok(false)] {
        c.core.send(Command::CreateFolder {
            bucket: String::new(),
            key: name("new one/deep/"),
        });
        let result = c.wait(|e| match e {
            Event::FolderCreated { result, .. } => Some(result.clone()),
            _ => None,
        });
        assert_eq!(result, expected);
    }
    c.rename(&name("dir b/"), "renamed (1)").unwrap();
    assert!(f.join("renamed (1)/sub/视频 1.mp4").exists() && !f.join("dir b").exists());
    assert!(c.rename(&name("x.txt"), "a").unwrap_err().contains("already exists"));
    assert!(c.rename(&name("x.txt"), "../x").is_err());

    // Cut & Paste moves whole items; Copy is refused.
    let moved = c.run_tasks(Command::EnqueueCopies {
        bucket: String::new(),
        root: root.clone(),
        dest_prefix: name("a/"),
        files: vec![(name("x.txt"), 1)],
        prefixes: vec![name("new one/")],
        as_move: true,
    });
    assert_eq!(moved.len(), 2);
    assert!(moved.values().all(|s| *s == TaskState::Completed), "{:?}", c.errors);
    assert!(f.join("a/x.txt").exists() && f.join("a/new one/deep").exists() && !f.join("x.txt").exists());
    c.core.send(Command::EnqueueCopies {
        bucket: String::new(),
        root: name("a/"),
        dest_prefix: root.clone(),
        files: vec![(name("a/x.txt"), 1)],
        prefixes: vec![],
        as_move: false,
    });
    c.wait(|e| matches!(e, Event::Log { message, .. } if message.contains("Paste refused")).then_some(()));
}

#[test]
fn uploads_and_downloads() {
    let Some(server) = sshd(&[("id", "rsa", "")]) else {
        return;
    };
    let (f, root) = (&server.files, server.root());
    let local = temp();
    let src = local.path().join("src");
    fs::create_dir_all(src.join("inner")).unwrap();
    let big = noise(9 * 1024 * 1024 + 123);
    fs::write(src.join("big.bin"), &big).unwrap();
    fs::write(src.join("inner/empty"), "").unwrap();
    fs::write(src.join("inner/small 1.txt"), "small").unwrap();
    let mut c = Client::start(server.home.path(), server.paths());
    c.open(&server.account("id"), settings()).unwrap();

    let up = c.upload(&format!("{root}up/"), vec![src.clone()]);
    assert_eq!(up.len(), 3);
    assert!(up.values().all(|s| *s == TaskState::Completed), "{:?}", c.errors);
    assert!(fs::read(f.join("up/src/big.bin")).unwrap() == big);
    assert_eq!(fs::read(f.join("up/src/inner/empty")).unwrap(), b"");
    let entries = fs::read_dir(f.join("up/src")).unwrap().count();
    assert_eq!(entries, 2, "temporary files are gone");

    // Conflicts: Skip keeps the file, Rename picks a free name, Overwrite keeps the permissions
    // and replaces a symlink's target.
    let small = src.join("inner/small 1.txt");
    let one = f.join("up/small 1.txt");
    fs::write(f.join("up/real"), "old").unwrap();
    symlink("real", &one).unwrap();
    fs::set_permissions(f.join("up/real"), fs::Permissions::from_mode(0o640)).unwrap();
    let to = format!("{root}up/");
    let skipped = c.upload(&to, vec![small.clone()]);
    assert_eq!(skipped.values().next(), Some(&TaskState::Cancelled));
    assert_eq!(fs::read_to_string(&one).unwrap(), "old");
    c.on_conflict = ConflictChoice::Rename;
    c.upload(&to, vec![small.clone()]);
    assert_eq!(fs::read_to_string(f.join("up/small 1 (1).txt")).unwrap(), "small");
    c.on_conflict = ConflictChoice::Overwrite;
    c.upload(&to, vec![small.clone()]);
    assert!(fs::symlink_metadata(&one).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(f.join("up/real")).unwrap(), "small");
    assert_eq!(
        fs::metadata(f.join("up/real")).unwrap().permissions().mode() & 0o777,
        0o640
    );

    // No write permission: a clear error.
    let locked = f.join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    let denied = c.upload(&format!("{root}locked/"), vec![small]);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(denied.values().next(), Some(&TaskState::Failed));
    assert!(c.errors.last().unwrap().contains("permission denied"), "{:?}", c.errors);

    // A pipe is neither followed nor waited for.
    assert!(Process::new("mkfifo").arg(f.join("pipe")).status().unwrap().success());
    let target = local.path().join("down");
    let got = c.run_tasks(download(&root, &[("pipe", 0)], &["up/"], &target));
    assert_eq!(got[&format!("{root}pipe")], TaskState::Failed);
    assert_eq!(
        got.values().filter(|s| **s == TaskState::Completed).count(),
        got.len() - 1
    );
    assert!(fs::read(target.join("up/src/big.bin")).unwrap() == big);
    assert_eq!(fs::read(target.join("up/src/inner/empty")).unwrap(), b"");
}

/// Forwards to the server until cut.
struct Proxy {
    port: u16,
    open: Arc<Mutex<Vec<TcpStream>>>,
}

impl Proxy {
    fn to(server: u16) -> Self {
        let listener = TcpListener::bind((HOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let open: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let streams = open.clone();
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let server = TcpStream::connect((HOST, server)).unwrap();
                streams
                    .lock()
                    .unwrap()
                    .extend([client.try_clone().unwrap(), server.try_clone().unwrap()]);
                for (mut from, mut to) in [
                    (client.try_clone().unwrap(), server.try_clone().unwrap()),
                    (server, client),
                ] {
                    std::thread::spawn(move || {
                        let mut buf = [0; 16384];
                        while let Ok(n @ 1..) = from.read(&mut buf) {
                            if to.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        let _ = to.shutdown(Shutdown::Both);
                    });
                }
            }
        });
        Self { port, open }
    }

    fn cut(&self) {
        for s in self.open.lock().unwrap().drain(..) {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

#[test]
fn transfers_survive_a_lost_connection_and_a_restart() {
    let Some(server) = sshd(&[("id", "ed25519", "")]) else {
        return;
    };
    let (f, root) = (&server.files, server.root());
    let proxy = Proxy::to(server.port);
    let data = noise(12 * 1024 * 1024);
    fs::write(f.join("big"), &data).unwrap();
    let local = temp();
    let account = server.account_at("id", proxy.port);
    let mut slow = settings();
    slow.network.download_limit_kibps = 4 * 1024;
    slow.network.upload_limit_kibps = 8 * 1024;
    let mut c = Client::start(server.home.path(), server.paths());
    c.open(&account, slow.clone()).unwrap();

    let target = local.path().join("down");
    let past = |mib: u64| {
        move |e: &Event| matches!(e, Event::TaskProgress { bytes_done, .. } if *bytes_done > mib << 20).then_some(())
    };
    c.core
        .send(download(&root, &[("big", data.len() as u64)], &[], &target));
    c.wait(past(3));
    proxy.cut();
    c.wait(past(5));
    assert!(c.logs.iter().any(|l| l.contains("retry 1/3")), "{:?}", c.logs);
    assert!(!c.logs.iter().any(|l| l.contains("from zero")), "{:?}", c.logs);

    // Browsing recovers on its own as well.
    proxy.cut();
    c.page(&root, None, 10).unwrap();
    c.wait(past(7));

    // Quit and start again: the rest is fetched, not everything.
    drop(c);
    let mut c = Client::start(server.home.path(), server.paths());
    c.open(&account, settings()).unwrap();
    let (&id, &(_, state)) = c.states.iter().next().expect("restored");
    assert_eq!(state, TaskState::Paused);
    assert!(c.progress[&id] > 4 << 20, "{:?}", c.progress);
    c.core.send(Command::TaskCtl {
        id,
        action: TaskAction::Resume,
    });
    c.wait(completed);
    assert!(!c.logs.iter().any(|l| l.contains("from zero")), "{:?}", c.logs);
    assert!(fs::read(target.join("big")).unwrap() == data);

    // An interrupted upload starts over and leaves no partial file.
    c.core.send(Command::UpdateSettings(slow));
    let source = local.path().join("up");
    fs::write(&source, &data).unwrap();
    c.core.send(Command::EnqueueUploads {
        bucket: String::new(),
        prefix: root.clone(),
        paths: vec![source],
    });
    c.wait(past(3));
    assert!(!f.join("up").exists(), "not visible before it is complete");
    proxy.cut();
    c.wait(completed);
    assert!(fs::read(f.join("up")).unwrap() == data);
    let mut names: Vec<_> = fs::read_dir(f).unwrap().map(|e| e.unwrap().file_name()).collect();
    names.sort();
    assert_eq!(names, ["big", "up"]);
}

#[test]
fn a_changed_file_is_downloaded_again() {
    let Some(server) = sshd(&[("id", "ed25519", "")]) else {
        return;
    };
    let root = server.root();
    let remote = server.files.join("big");
    fs::write(&remote, noise(8 * 1024 * 1024)).unwrap();
    let local = temp();
    let mut slow = settings();
    slow.network.download_limit_kibps = 4 * 1024;
    let mut c = Client::start(server.home.path(), server.paths());
    c.open(&server.account("id"), slow).unwrap();
    c.core.send(download(&root, &[("big", 8 << 20)], &[], local.path()));
    let id = c.wait(|e| match e {
        Event::TaskProgress { id, bytes_done, .. } if *bytes_done > 2 << 20 => Some(*id),
        _ => None,
    });
    c.core.send(Command::TaskCtl {
        id,
        action: TaskAction::Pause,
    });
    c.wait(|e| {
        let paused = matches!(
            e,
            Event::TaskState {
                state: TaskState::Paused,
                ..
            }
        );
        paused.then_some(())
    });
    let new = noise(3 * 1024 * 1024 + 1);
    fs::write(&remote, &new).unwrap();
    c.core.send(Command::TaskCtl {
        id,
        action: TaskAction::Resume,
    });
    c.wait(completed);
    assert!(c.logs.iter().any(|l| l.contains("changed on the server")));
    assert!(fs::read(local.path().join("big")).unwrap() == new);
}

/// An ssh-agent of its own on a socket below `home`.
fn agent(home: &Path, key: &Path) -> (Killed, PathBuf) {
    let socket = home.join("agent.sock");
    let child = Process::new("ssh-agent")
        .args(["-D", "-a"])
        .arg(&socket)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let child = Killed(child);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(Instant::now() < deadline, "ssh-agent did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let added = Process::new("ssh-add")
        .arg("-q")
        .arg(key)
        .env("SSH_AUTH_SOCK", &socket)
        .status()
        .unwrap();
    assert!(added.success());
    (child, socket)
}

fn by_alias(alias: &str) -> Account {
    let config = SftpConfig {
        login: SftpLogin::SshConfig {
            host_alias: alias.into(),
        },
        start_dir: String::new(),
    };
    Account::new_sftp(alias, config)
}

#[test]
fn logs_in_as_ssh_config_says() {
    let keys = [
        ("plain", "ed25519", ""),
        ("in_agent", "ecdsa", ""),
        ("locked", "ed25519", "open sesame"),
    ];
    let Some(server) = sshd(&keys) else { return };
    let ssh = server.home.path().join(".ssh");
    let (_agent, socket) = agent(server.home.path(), &ssh.join("in_agent"));
    fs::rename(ssh.join("in_agent"), server.home.path().join("moved away")).unwrap();
    let config = format!(
        "Host file\n  IdentityFile ~/.ssh/plain\n  IdentityAgent none\n\
         Host agent\n  IdentityFile ~/.ssh/in_agent\n  IdentitiesOnly yes\n  IdentityAgent {}\n\
         Host locked\n  IdentityFile ~/.ssh/locked\n  IdentityAgent none\n\
         Host jump\n  ProxyJump file\n\
         Host none\n  IdentityFile ~/.ssh/missing\n  IdentityAgent none\n\
         Host *\n  HostName {HOST}\n  Port {}\n  User {}\n",
        socket.display(),
        server.port,
        user(),
    );
    fs::write(ssh.join("config"), config).unwrap();
    let mut c = Client::start(server.home.path(), server.paths());
    for alias in ["file", "agent"] {
        let top = c
            .open(&by_alias(alias), settings())
            .unwrap_or_else(|e| panic!("{alias}: {e}"));
        assert!(top.home.is_some());
    }
    let e = c.open(&by_alias("locked"), settings()).unwrap_err();
    assert!(e.contains("is encrypted"), "{e}");
    let mut locked = by_alias("locked");
    for (passphrase, works) in [("wrong", false), ("open sesame", true)] {
        locked.secret = SecretRef::Master(seal("pw", &Secret::Passphrase(passphrase.into())).unwrap());
        let result = c.open(&locked, settings());
        assert_eq!(result.is_ok(), works, "{result:?}");
    }
    let e = c.open(&by_alias("jump"), settings()).unwrap_err();
    assert!(e.contains("proxy"), "{e}");
    let e = c.open(&by_alias("none"), settings()).unwrap_err();
    assert!(e.contains("no usable key"), "{e}");
    assert!(!ssh.join("known_hosts").exists(), "the user's file is never written");
}

#[test]
fn password_login_and_deletes() {
    if Process::new("rclone")
        .arg("version")
        .stdout(Stdio::null())
        .status()
        .is_err()
    {
        eprintln!("skipping: rclone not on PATH");
        return;
    }
    let home = temp();
    keygen(&home.path().join("host"), "ed25519", "");
    let files = home.path().join("files");
    fs::create_dir(&files).unwrap();
    fs::write(files.join("hello"), "hello").unwrap();
    let port = free_port();
    let child = Process::new("rclone")
        .args(["serve", "sftp", "--user", "joe", "--pass", "s3opspass"])
        .args(["--vfs-cache-mode", "writes", "--cache-dir"])
        .arg(home.path().join("cache"))
        .arg("--key")
        .arg(home.path().join("host"))
        .args(["--addr", &format!("{HOST}:{port}")])
        .arg(&files)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _child = Killed(child);
    wait_for(port);
    let config = SftpConfig {
        login: SftpLogin::Password {
            host: HOST.into(),
            port,
            user: "joe".into(),
        },
        start_dir: String::new(),
    };
    let mut account = Account::new_sftp("rclone", config);
    let mut c = Client::start(home.path(), SshPaths::in_dir(home.path()));

    // Test connection with unsaved values asks about the host key too.
    let mut tested = Vec::new();
    for password in ["s3opspass", "s3opspass", "wrong"] {
        c.core.send(Command::TestConnection {
            req_id: 1,
            account: account.clone(),
            settings: settings(),
            secret: Some(Secret::Password(password.into())),
        });
        let mut key = None;
        let result = c.wait(|e| match e {
            Event::UnknownHostKey { key: k, test: true } => {
                key = Some(k.clone());
                None
            }
            Event::ConnectionTested { result, .. } => Some(result.clone()),
            _ => None,
        });
        tested.push((key.is_some(), result.is_ok()));
        if let Some(key) = key {
            c.core.send(Command::TrustHostKey(key));
        }
    }
    assert_eq!(tested, [(true, false), (false, true), (false, false)]);

    account.secret = SecretRef::Master(seal("pw", &Secret::Password("s3opspass".into())).unwrap());
    let home_folder = c.open(&account, settings()).unwrap().home.unwrap();
    let page = c.page(&home_folder, None, 10).unwrap();
    assert_eq!(page.objects[0].key, format!("{home_folder}hello"));
    let source = home.path().join("up.bin");
    let data = noise(3 << 20);
    fs::write(&source, &data).unwrap();
    // This server has no atomic replace.
    c.on_conflict = ConflictChoice::Overwrite;
    for _ in 0..2 {
        let up = c.upload(&home_folder, vec![source.clone()]);
        assert_eq!(up.values().next(), Some(&TaskState::Completed), "{:?}", c.errors);
    }
    let target = home.path().join("down");
    c.run_tasks(download(&home_folder, &[("up.bin", data.len() as u64)], &[], &target));
    assert!(fs::read(target.join("up.bin")).unwrap() == data, "{:?}", c.errors);

    // The server's root is the temporary folder `files`.
    let tree = home.path().join("trash");
    for i in 0..40 {
        fs::create_dir_all(tree.join("deep/er")).unwrap();
        fs::write(tree.join(format!("deep/{i}")), "x").unwrap();
    }
    let up = c.upload(&home_folder, vec![tree]);
    assert!(up.values().all(|s| *s == TaskState::Completed), "{:?}", c.errors);
    let gone = c.run_tasks(Command::EnqueueDeletes {
        bucket: String::new(),
        keys: vec![format!("{home_folder}trash/"), format!("{home_folder}up.bin")],
    });
    assert!(gone.values().all(|s| *s == TaskState::Completed), "{:?}", c.errors);
    let left = c.page(&home_folder, None, 10).unwrap();
    assert_eq!((left.folders.len(), left.objects.len()), (0, 1), "{left:?}");
}
