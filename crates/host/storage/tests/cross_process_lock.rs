use std::fs;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;
use std::thread;

use hameo_protocol::ErrorCode;
use hameo_protocol::EventSeq;
use hameo_protocol::ProtocolError;
use hameo_protocol::SessionId;
use hameo_session::SchemaVersion;
use hameo_session::SessionError;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::SessionStore;
use hameo_session::VisibilityScope;
use hameo_storage::JsonlSessionStore;
use hameo_storage::JsonlStoreRequest;

struct ThreadWaker(thread::Thread);
impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let mut pinned = std::pin::pin!(future);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

#[test]
fn lock_holder_subprocess_helper() {
    let Ok(root) = std::env::var("HAMEO_TEST_LOCK_ROOT") else {
        return;
    };
    let raw_sid = std::env::var("HAMEO_TEST_LOCK_SID").expect("HAMEO_TEST_LOCK_SID set");
    let sid = SessionId::new(raw_sid).expect("valid session id");
    let cfg = JsonlStoreRequest {
        root_dir: PathBuf::from(root),
        repair_truncated_tail: Some(false),
    }
    .resolve()
    .expect("resolve store config");
    let store = JsonlSessionStore::new(cfg).expect("open store in child");
    block_on(store.acquire_write_lock(&sid)).expect("acquire write lock in child");

    println!("LOCKED");
    std::io::stdout().flush().expect("flush stdout");

    let mut buf = [0_u8; 64];
    while let Ok(n) = std::io::stdin().read(&mut buf) {
        if n == 0 {
            break;
        }
    }
}

#[test]
fn cross_process_exclusive_lock_blocks_second_process() {
    let root =
        std::env::temp_dir().join(format!("hameo-storage-proc-lock-{}", SessionId::generate()));
    let cfg = JsonlStoreRequest {
        root_dir: root.clone(),
        repair_truncated_tail: Some(false),
    }
    .resolve()
    .expect("resolve store config");

    let sid = SessionId::generate();
    {
        let setup_store = JsonlSessionStore::new(cfg.clone()).expect("create setup store");
        block_on(setup_store.create_session(&sid)).expect("create session");
        block_on(setup_store.append(
            &sid,
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 1,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::SessionCreated {
                    session_id: sid.clone(),
                    approval_mode: None,
                },
            },
        ))
        .expect("append seq 0");
    }

    let exe = std::env::current_exe().expect("current test binary");
    let mut child = Command::new(exe)
        .args(["--exact", "lock_holder_subprocess_helper", "--nocapture"])
        .env("HAMEO_TEST_LOCK_ROOT", &root)
        .env("HAMEO_TEST_LOCK_SID", sid.as_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child lock holder");

    let child_stdin = child.stdin.take().expect("child stdin");
    let child_stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(child_stdout);
    let mut line = String::new();
    let mut saw_locked = false;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read child stdout");
        if n == 0 {
            break;
        }
        if line.trim() == "LOCKED" {
            saw_locked = true;
            break;
        }
    }
    assert!(saw_locked, "child process never signaled LOCKED");

    let parent_store = JsonlSessionStore::new(cfg).expect("open parent store");
    let lock_err = block_on(parent_store.acquire_write_lock(&sid))
        .expect_err("parent acquire_write_lock must fail while child holds lock");
    assert_eq!(lock_err, SessionError::SessionLocked(sid.clone()));

    let ev1 = SessionEventEnvelope {
        seq: EventSeq::new(1),
        timestamp_ms: 2,
        schema_version: SchemaVersion::CURRENT,
        visibility: VisibilityScope::AuditOnly,
        ignorable: false,
        payload: SessionEventPayload::AuditNote {
            category: "cross_process".to_owned(),
            detail: "blocked while child holds OS lock".to_owned(),
        },
    };
    let append_err = block_on(parent_store.append(&sid, ev1.clone()))
        .expect_err("parent append must fail while child holds lock");
    assert_eq!(append_err, SessionError::SessionLocked(sid.clone()));
    assert_eq!(
        ProtocolError::from(append_err).code(),
        ErrorCode::SessionLocked
    );

    // Closing child stdin triggers child exit and automatic OS lock release.
    drop(child_stdin);
    let status = child.wait().expect("wait child exit");
    assert!(status.success(), "child exited unsuccessfully: {status}");

    block_on(parent_store.append(&sid, ev1)).expect("parent append succeeds after child exit");
    assert_eq!(
        block_on(parent_store.read_all(&sid))
            .expect("read_all after child exit")
            .len(),
        2
    );

    let _ = fs::remove_dir_all(&root);
}
