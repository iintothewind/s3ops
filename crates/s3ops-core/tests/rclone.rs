//! Integration tests against a local `rclone serve s3` (docs/design.md §12). Skipped with a
//! message when `rclone` is not on PATH.

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command as Process, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use s3ops_core::config::{Account, AccountKind, SecretRef, Settings};
use s3ops_core::events::{Command, Event};
use s3ops_core::s3::{Page, S3Session};
use s3ops_core::secrets::{Credentials, seal};
use s3ops_core::service::CoreHandle;

const ACCESS_KEY: &str = "s3ops";
const SECRET_KEY: &str = "s3opssecret";

struct Server {
    child: Child,
    port: u16,
    _root: tempfile::TempDir,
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
    let server = Server {
        child,
        port,
        _root: root,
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
    let core = CoreHandle::start(Arc::new(|| {})).unwrap();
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
    acc.secret = SecretRef::Master(seal("pw", &creds).unwrap());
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
    tested.secret = SecretRef::Master(seal("other", &creds).unwrap());
    core.send(Command::TestConnection {
        req_id: 4,
        account: tested,
        settings: Settings::default(),
        credentials: Some(creds),
    });
    match next_event(&core) {
        Event::ConnectionTested { req_id: 4, result } => assert_eq!(result, Ok(1)),
        other => panic!("unexpected {other:?}"),
    }
}

fn next_event(core: &CoreHandle) -> Event {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(e) = core.try_recv() {
            return e;
        }
        assert!(Instant::now() < deadline, "no event");
        std::thread::sleep(Duration::from_millis(10));
    }
}
