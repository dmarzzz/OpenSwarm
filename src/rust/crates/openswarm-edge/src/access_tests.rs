//! Disk-backed checks of access and connection log retention, restart accounting and terminal
//! writer failure.

use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use openswarm_proto::{Access, ConnClose, ConnEvent, Connection};
use tokio::sync::{mpsc, watch};

use crate::{
    open_access, open_connections, open_public, write_access, write_connections, ACCESS_BATCH,
    CONNECTION_TRUNCATED_RESERVE, MAX_ACCESS_LOG_BYTES, MAX_ACCESS_RECORD_BYTES,
    MAX_CONNECTION_LOG_BYTES,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Log(PathBuf);

impl Log {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "openswarm-access-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> PathBuf {
        self.0.join("access.jsonl")
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn access(n: usize) -> Access {
    Access {
        at_ms: 0,
        agent: "a".into(),
        request: format!("a-{n}"),
        method: "GET".into(),
        path: "/world/rules".into(),
        status: 200,
        ms: 0,
        bytes_in: 0,
        bytes_out: 0,
        refused: None,
    }
}

/// A restarted edge continues each agent's counter from the log, whether the log spells requests
/// canonically (`agent-N-K`) or with the agent's namespace, as before the one spelling.
#[tokio::test]
async fn request_counters_resume_from_either_spelling() {
    let log = Log::new();
    let line = |request: &str| {
        let a = Access { agent: "local/agent-1".into(), request: request.into(), ..access(0) };
        serde_json::to_string(&a).unwrap() + "\n"
    };
    fs::write(log.path(), line("local/agent-1-3") + &line("agent-1-5") + &line("agent-1-4"))
        .unwrap();
    let (_, ids) = open_access(&log.path()).unwrap();
    assert_eq!(ids.get("local/agent-1"), Some(&5));
}

/// The native host's public copy (LIVE_API N4) gets every batch the log gets, byte for byte; a
/// copy that cannot be written stops quietly while the log goes on.
#[tokio::test]
async fn the_public_copy_gets_every_batch_and_its_failure_never_stops_the_log() {
    let log = Log::new();
    let public_path = log.0.join("public-access.jsonl");
    fs::write(&public_path, b"").unwrap();
    let me = std::os::unix::fs::MetadataExt::uid(&fs::metadata(&public_path).unwrap());
    let public = tokio::fs::File::from_std(open_public(&public_path, me).unwrap());
    let records: Vec<_> = (0..ACCESS_BATCH + 3).map(access).collect();
    let expected =
        records.iter().map(|a| serde_json::to_string(a).unwrap() + "\n").collect::<String>();
    let (file, _) = open_access(&log.path()).unwrap();
    let (tx, rx) = mpsc::channel(records.len());
    let (lines, _written) = watch::channel(0);
    for record in records {
        tx.send(record).await.unwrap();
    }
    drop(tx);
    write_access(tokio::fs::File::from_std(file), Some(public), rx, lines, expected.len() as u64)
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(log.path()).unwrap(), expected);
    assert_eq!(fs::read_to_string(&public_path).unwrap(), expected, "the copy is the log");
    // a copy opened read-only fails its first write: the log is still complete
    let log = Log::new();
    let ro = log.0.join("ro.jsonl");
    fs::write(&ro, b"").unwrap();
    let broken = tokio::fs::File::from_std(fs::File::open(&ro).unwrap());
    let (file, _) = open_access(&log.path()).unwrap();
    let (tx, rx) = mpsc::channel(4);
    let (lines, _written) = watch::channel(0);
    tx.send(access(1)).await.unwrap();
    tx.send(access(2)).await.unwrap();
    drop(tx);
    write_access(tokio::fs::File::from_std(file), Some(broken), rx, lines, 1 << 20).await.unwrap();
    assert_eq!(fs::read_to_string(log.path()).unwrap().lines().count(), 2);
    assert_eq!(fs::read_to_string(&ro).unwrap(), "");
    // a symlink is never the public copy
    let link = log.0.join("link.jsonl");
    std::os::unix::fs::symlink(log.path(), &link).unwrap();
    assert!(open_public(&link, me).is_err());
}

#[tokio::test]
async fn retained_bytes_include_previous_process_and_exhaustion_closes_channel() {
    let log = Log::new();
    let first = serde_json::to_string(&access(1)).unwrap() + "\n";
    fs::write(log.path(), &first).unwrap();
    let (file, ids) = open_access(&log.path()).unwrap();
    assert_eq!(ids.get("a"), Some(&1));
    let (tx, rx) = mpsc::channel(2);
    let (lines, written) = watch::channel(0);
    tx.send(access(2)).await.unwrap();
    let err = write_access(tokio::fs::File::from_std(file), None, rx, lines, first.len() as u64)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "access log exceeds retained byte limit");
    assert!(tx.is_closed());
    assert_eq!(*written.borrow(), 0);
    assert_eq!(fs::read_to_string(log.path()).unwrap(), first);
}

#[tokio::test]
async fn finite_batches_preserve_every_record_and_accept_exact_byte_limit() {
    let log = Log::new();
    let records: Vec<_> = (0..ACCESS_BATCH * 3 + 1).map(access).collect();
    let expected =
        records.iter().map(|a| serde_json::to_string(a).unwrap() + "\n").collect::<String>();
    let (file, _) = open_access(&log.path()).unwrap();
    let (tx, rx) = mpsc::channel(records.len());
    let (lines, written) = watch::channel(0);
    for record in records {
        tx.send(record).await.unwrap();
    }
    drop(tx);
    write_access(tokio::fs::File::from_std(file), None, rx, lines, expected.len() as u64)
        .await
        .unwrap();
    assert_eq!(*written.borrow(), (ACCESS_BATCH * 3 + 1) as u64);
    assert_eq!(fs::read_to_string(log.path()).unwrap(), expected);
}

#[tokio::test]
async fn oversized_record_never_reaches_disk() {
    let log = Log::new();
    let (file, _) = open_access(&log.path()).unwrap();
    let (tx, rx) = mpsc::channel(1);
    let (lines, _) = watch::channel(0);
    let mut record = access(1);
    record.path = "x".repeat(MAX_ACCESS_RECORD_BYTES);
    tx.send(record).await.unwrap();
    let err = write_access(tokio::fs::File::from_std(file), None, rx, lines, MAX_ACCESS_LOG_BYTES)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "access record exceeds byte limit");
    assert!(tx.is_closed());
    assert_eq!(fs::metadata(log.path()).unwrap().len(), 0);
}

#[test]
fn oversized_existing_log_is_refused_before_parsing() {
    let log = Log::new();
    let file = fs::File::create(log.path()).unwrap();
    file.set_len(MAX_ACCESS_LOG_BYTES + 1).unwrap();
    let err = open_access(&log.path()).unwrap_err();
    assert_eq!(err.to_string(), "access log exceeds retained byte limit");
    assert_eq!(file.metadata().unwrap().len(), MAX_ACCESS_LOG_BYTES + 1);
}

fn conn(n: u64, event: ConnEvent) -> Connection {
    Connection::new(0, "local/agent-8".into(), n, event, 8)
}

/// The connection log's line shape: optional fields only where they apply.
#[test]
fn connection_lines_carry_only_their_events_fields() {
    let refused = Connection { request: Some("agent-8-84".into()), ..conn(9, ConnEvent::Refused) };
    assert_eq!(
        serde_json::to_string(&refused).unwrap(),
        r#"{"at_ms":0,"agent":"local/agent-8","conn":9,"event":"refused","open":8,"request":"agent-8-84"}"#
    );
    let closed = Connection {
        open: 7,
        ms: Some(61_000),
        requests: Some(3),
        idle_ms: Some(60_000),
        how: Some(ConnClose::Idle),
        ..conn(4, ConnEvent::Close)
    };
    let text = serde_json::to_string(&closed).unwrap();
    assert_eq!(
        text,
        r#"{"at_ms":0,"agent":"local/agent-8","conn":4,"event":"close","open":7,"ms":61000,"requests":3,"idle_ms":60000,"how":"idle"}"#
    );
    assert_eq!(serde_json::from_str::<Connection>(&text).unwrap(), closed);
}

/// A restarted edge numbers connections after the highest already logged, skipping a torn line.
#[test]
fn connection_numbers_resume_after_the_highest_logged() {
    let log = Log::new();
    let path = log.0.join("connections.jsonl");
    let line = |c: Connection| serde_json::to_string(&c).unwrap() + "\n";
    fs::write(
        &path,
        line(conn(3, ConnEvent::Open)) + &line(conn(7, ConnEvent::Refused)) + "{\"conn\":99",
    )
    .unwrap();
    let (_, last) = open_connections(&path).unwrap();
    assert_eq!(last, 7);
    let (_, last) = open_connections(&log.0.join("fresh.jsonl")).unwrap();
    assert_eq!(last, 0);
}

/// The connection log is a diagnostic: at its cap it ends with one `truncated` line inside the cap
/// and never closes its channel, so the edge goes on routing; an oversized log is refused at open
/// (the edge then runs without one).
#[tokio::test]
async fn connection_log_truncates_at_its_cap_and_never_closes() {
    let log = Log::new();
    let path = log.0.join("connections.jsonl");
    let one = serde_json::to_string(&conn(1, ConnEvent::Open)).unwrap() + "\n";
    // room for three ordinary lines before the reserve
    let max = CONNECTION_TRUNCATED_RESERVE + 3 * one.len() as u64;
    let (file, _) = open_connections(&path).unwrap();
    let (tx, rx) = mpsc::channel(4);
    let (lines, written) = watch::channel(0);
    let writer =
        tokio::spawn(write_connections(Some(tokio::fs::File::from_std(file)), rx, lines, max));
    for n in 1..=20 {
        tx.send(conn(n, ConnEvent::Open)).await.expect("the channel stays open");
    }
    drop(tx);
    writer.await.unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.len() as u64 <= max, "{} > {max}", text.len());
    let got: Vec<Connection> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let last = got.last().unwrap();
    assert_eq!(
        (last.event, last.why.as_deref()),
        (ConnEvent::Truncated, Some("connection log exceeds retained byte limit"))
    );
    assert!(got[..got.len() - 1].iter().all(|c| c.event == ConnEvent::Open), "{got:#?}");
    assert_eq!(*written.borrow(), got.len() as u64);

    let file = fs::File::create(&path).unwrap();
    file.set_len(MAX_CONNECTION_LOG_BYTES + 1).unwrap();
    let err = open_connections(&path).unwrap_err();
    assert_eq!(err.to_string(), "connection log exceeds retained byte limit");
}

/// A connection log that cannot be written (here a read-only descriptor), or was never opened,
/// drops its lines and keeps taking them: senders never see a closed channel.
#[tokio::test]
async fn a_failed_connection_log_keeps_taking_lines() {
    let log = Log::new();
    let ro = log.0.join("ro.jsonl");
    fs::write(&ro, b"").unwrap();
    for file in [Some(tokio::fs::File::from_std(fs::File::open(&ro).unwrap())), None] {
        let (tx, rx) = mpsc::channel(1);
        let (lines, written) = watch::channel(0);
        let writer = tokio::spawn(write_connections(file, rx, lines, MAX_CONNECTION_LOG_BYTES));
        for n in 1..=5 {
            tx.send(conn(n, ConnEvent::Open)).await.expect("the channel stays open");
        }
        assert!(!tx.is_closed());
        drop(tx);
        writer.await.unwrap();
        assert_eq!(*written.borrow(), 0);
    }
    assert_eq!(fs::read_to_string(&ro).unwrap(), "");
}
