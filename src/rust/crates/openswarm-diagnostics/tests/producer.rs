use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Barrier, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use openswarm_diagnostics::{
    producer::{
        Class, Failure, Kind, Limits, Loss, PendingShutdown, Producer, Refusal, Snapshot, Writer,
    },
    Clock, ClockOrigin,
};

fn limits() -> Limits {
    Limits {
        queue_records: 64,
        queue_bytes: 4096,
        line_bytes: 256,
        data_records: 1000,
        data_bytes: 65536,
        control_records: 32,
        control_bytes: 4096,
    }
}

#[derive(Default)]
struct State {
    blocked: Mutex<bool>,
    changed: Condvar,
    entered: AtomicUsize,
    output: Mutex<Vec<u8>>,
    flushes: AtomicUsize,
    fail_after: Option<usize>,
    fail_flush: bool,
    panic_write: bool,
}

struct Sink(Arc<State>);

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.entered.fetch_add(1, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut blocked = self.0.blocked.lock().unwrap();
        while *blocked {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            };
            blocked = self.0.changed.wait_timeout(blocked, left).unwrap().0;
        }
        drop(blocked);
        assert!(!self.0.panic_write, "owned sink panic fixture");
        let mut output = self.0.output.lock().unwrap();
        let count = if let Some(cap) = self.0.fail_after {
            if output.len() >= cap {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            bytes.len().min(cap - output.len())
        } else {
            bytes.len()
        };
        output.extend_from_slice(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flushes.fetch_add(1, Ordering::SeqCst);
        if self.0.fail_flush {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        } else {
            Ok(())
        }
    }
}

// On every assertion/unwind path release the sink before dropping the owned writer handle.
struct Owner {
    state: Arc<State>,
    writer: Option<Writer>,
    pending: Option<PendingShutdown>,
}

impl Owner {
    fn start(limits: Limits, state: State) -> (Producer, Self) {
        let state = Arc::new(state);
        let (producer, writer) = Writer::start(Sink(state.clone()), limits, Clock::new()).unwrap();
        (producer, Self { state, writer: Some(writer), pending: None })
    }

    fn release(&self) {
        *self.state.blocked.lock().unwrap() = false;
        self.state.changed.notify_all();
    }

    fn started(&self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.state.entered.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "writer did not enter sink");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn wait(&mut self, duration: Duration) -> Option<Snapshot> {
        let result = if let Some(writer) = self.writer.take() {
            writer.shutdown_until(Instant::now() + duration)
        } else {
            self.pending.take().unwrap().wait_until(Instant::now() + duration)
        };
        match result {
            Ok(snapshot) => Some(snapshot),
            Err(pending) => {
                self.pending = Some(pending);
                None
            }
        }
    }

    fn finish(&mut self) -> Snapshot {
        self.wait(Duration::from_secs(2)).expect("writer failed to join")
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.release();
    }
}

fn lost(snapshot: &Snapshot, kind: Kind, reason: Loss) -> u64 {
    snapshot.losses[kind as usize][reason as usize]
}
fn total_lost(snapshot: &Snapshot) -> u64 {
    snapshot.losses.iter().flatten().sum()
}
fn assert_reconciled(snapshot: &Snapshot) {
    assert!(snapshot.quiescent);
    assert_eq!(
        (snapshot.outstanding, snapshot.reserved_records, snapshot.reserved_bytes),
        (0, 0, 0)
    );
    for kind in 0..snapshot.offered.len() {
        assert_eq!(
            snapshot.offered[kind],
            snapshot.written[kind] + snapshot.losses[kind].iter().sum::<u64>()
        );
    }
}

#[test]
fn preserves_exact_line_bytes_and_does_not_invent_protocol_or_clock_fields() {
    let (producer, mut owner) = Owner::start(limits(), State::default());
    let first = b"{\"k\":\"sample\", \"value\":1}\n";
    let second = "{\"label\":\"λ\"}\n".as_bytes();
    producer.offer(Kind::Sample, Class::Data, first).unwrap();
    producer.offer(Kind::Clock, Class::Control, second).unwrap();
    let result = owner.finish();
    assert_eq!(*owner.state.output.lock().unwrap(), [first.as_slice(), second].concat());
    assert_eq!(result.output_bytes as usize, first.len() + second.len());
    assert_eq!(result.clock.origin(), ClockOrigin::PrivateInstant);
    assert_eq!(result.loss_from_ns, None);
    assert!(result.drained);
    assert_eq!(owner.state.flushes.load(Ordering::SeqCst), 1);
    assert_reconciled(&result);
}

#[test]
fn abandoned_reservations_release_byte_capacity_and_count_exactly_once() {
    let mut bound = limits();
    bound.queue_bytes = 8;
    bound.line_bytes = 8;
    let (producer, mut owner) = Owner::start(bound, State::default());
    let held = producer.reserve(Kind::Span, Class::Data, 6).unwrap();
    assert!(matches!(
        producer.reserve(Kind::Entity, Class::Data, 3),
        Err(Refusal::Lost(Loss::QueueBytes))
    ));
    assert_eq!(producer.snapshot().reserved_bytes, 6);
    drop(held);
    producer.offer(Kind::Sample, Class::Data, b"ok\n").unwrap();
    let result = owner.finish();
    assert_eq!(lost(&result, Kind::Span, Loss::Abandoned), 1);
    assert_eq!(lost(&result, Kind::Entity, Loss::QueueBytes), 1);
    assert_eq!(*owner.state.output.lock().unwrap(), b"ok\n");
    assert_reconciled(&result);
}

#[test]
fn blocked_write_keeps_permits_and_timeout_retains_retryable_worker_ownership() {
    let mut bound = limits();
    bound.queue_records = 1;
    let (producer, mut owner) =
        Owner::start(bound, State { blocked: Mutex::new(true), ..State::default() });
    producer.offer(Kind::Sample, Class::Data, b"ok\n").unwrap();
    owner.started();
    assert!(matches!(
        producer.reserve(Kind::Span, Class::Data, 3),
        Err(Refusal::Lost(Loss::QueueRecords))
    ));
    assert!(owner.wait(Duration::from_millis(10)).is_none());
    let snapshot = owner.pending.as_ref().unwrap().snapshot();
    assert_eq!(
        (snapshot.reserved_records, snapshot.reserved_bytes, snapshot.outstanding),
        (1, 3, 1)
    );
    assert!(!snapshot.quiescent);
    assert_eq!(producer.offer(Kind::Sample, Class::Data, b"no\n"), Err(Refusal::Closed));
    owner.release();
    let result = owner.finish();
    assert_eq!(result.offered.iter().sum::<u64>(), 2);
    assert_eq!(total_lost(&result), 1);
    assert!(result.drained);
    assert_reconciled(&result);
}

#[test]
fn reservation_entered_before_close_can_commit_after_close_without_disappearing() {
    let (producer, mut owner) = Owner::start(limits(), State::default());
    let held = producer.reserve(Kind::Entity, Class::Data, 3).unwrap();
    assert!(owner.wait(Duration::from_millis(5)).is_none());
    held.commit(b"ok\n").unwrap();
    let result = owner.finish();
    assert_eq!(result.written[Kind::Entity as usize], 1);
    assert_reconciled(&result);
}

#[test]
fn pending_owner_drop_joins_instead_of_detaching_the_blocked_thread() {
    let (producer, mut owner) =
        Owner::start(limits(), State { blocked: Mutex::new(true), ..State::default() });
    producer.offer(Kind::Sample, Class::Data, b"ok\n").unwrap();
    owner.started();
    assert!(owner.wait(Duration::from_millis(5)).is_none());
    let pending = owner.pending.take().unwrap();
    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(1);
        let join = scope.spawn(move || {
            drop(pending);
            tx.send(()).unwrap();
        });
        let before_release = rx.recv_timeout(Duration::from_millis(20));
        owner.release();
        let after_release = rx.recv_timeout(Duration::from_secs(2));
        join.join().unwrap();
        assert!(matches!(before_release, Err(mpsc::RecvTimeoutError::Timeout)));
        assert!(after_release.is_ok());
    });
    assert_reconciled(&producer.snapshot());
}

#[test]
fn invalid_lines_and_size_mismatch_are_losses_not_unbounded_retained_buffers() {
    let (producer, mut owner) = Owner::start(limits(), State::default());
    for line in [b"\n".as_slice(), b"no-lf", b"two\nlines\n", b"\r\n", b"\0\n", b"\xff\n"] {
        assert_eq!(
            producer.offer(Kind::Span, Class::Data, line),
            Err(Refusal::Lost(Loss::InvalidLine))
        );
    }
    assert_eq!(
        producer.reserve(Kind::Span, Class::Data, 3).unwrap().commit(b"long\n"),
        Err(Refusal::Lost(Loss::InvalidLine))
    );
    let result = owner.finish();
    assert_eq!(lost(&result, Kind::Span, Loss::InvalidLine), 7);
    assert_eq!(result.output_bytes, 0);
    assert_reconciled(&result);
}

#[test]
fn data_and_control_byte_caps_are_separate_latched_and_bound_total_output() {
    let mut bound = limits();
    bound.data_bytes = 5;
    bound.control_bytes = 3;
    let (producer, mut owner) = Owner::start(bound, State::default());
    for line in [b"aa\n".as_slice(), b"bb\n", b"c\n"] {
        producer.offer(Kind::Sample, Class::Data, line).unwrap();
    }
    for line in [b"d\n".as_slice(), b"e\n"] {
        producer.offer(Kind::Close, Class::Control, line).unwrap();
    }
    let result = owner.finish();
    assert_eq!(*owner.state.output.lock().unwrap(), b"aa\nd\n");
    assert_eq!(lost(&result, Kind::Sample, Loss::DataBytes), 2);
    assert_eq!(lost(&result, Kind::Close, Loss::ControlBytes), 1);
    assert!(result.output_bytes <= bound.data_bytes + bound.control_bytes);
    assert_reconciled(&result);
}

#[test]
fn record_caps_are_explicit_even_when_byte_capacity_remains() {
    let mut bound = limits();
    bound.data_records = 1;
    bound.control_records = 1;
    let (producer, mut owner) = Owner::start(bound, State::default());
    for _ in 0..2 {
        producer.offer(Kind::Sample, Class::Data, b"s\n").unwrap();
        producer.offer(Kind::Clock, Class::Control, b"c\n").unwrap();
    }
    let result = owner.finish();
    assert_eq!(lost(&result, Kind::Sample, Loss::DataRecords), 1);
    assert_eq!(lost(&result, Kind::Clock, Loss::ControlRecords), 1);
    assert_eq!(result.output_bytes, 4);
    assert_reconciled(&result);
}

#[test]
fn partial_write_retains_actual_bytes_and_poisoned_output_never_appends_again() {
    let (producer, mut owner) = Owner::start(
        limits(),
        State { blocked: Mutex::new(true), fail_after: Some(2), ..State::default() },
    );
    for _ in 0..3 {
        producer.offer(Kind::Observation, Class::Data, b"line\n").unwrap();
    }
    owner.started();
    owner.release();
    let result = owner.finish();
    assert_eq!(*owner.state.output.lock().unwrap(), b"li");
    assert_eq!(result.output_bytes, 2);
    assert_eq!(result.first_failure, Some(Failure::Write(io::ErrorKind::PermissionDenied)));
    assert_eq!(lost(&result, Kind::Observation, Loss::WriteFailure), 1);
    assert_eq!(lost(&result, Kind::Observation, Loss::WriterStopped), 2);
    assert!(!result.drained);
    assert_reconciled(&result);
}

#[test]
fn flush_failure_does_not_claim_bytes_never_written_or_durable_success() {
    let (producer, mut owner) =
        Owner::start(limits(), State { fail_flush: true, ..State::default() });
    producer.offer(Kind::Sample, Class::Data, b"s\n").unwrap();
    let result = owner.finish();
    assert_eq!(result.first_failure, Some(Failure::Flush(io::ErrorKind::BrokenPipe)));
    assert_eq!(result.written[Kind::Sample as usize], 1);
    assert_eq!(total_lost(&result), 0);
    assert!(!result.drained);
    assert_reconciled(&result);
}

#[test]
fn joined_failed_writer_does_not_claim_a_held_reservation_is_released() {
    let (producer, mut owner) = Owner::start(
        limits(),
        State { blocked: Mutex::new(true), fail_after: Some(0), ..State::default() },
    );
    let held = producer.reserve(Kind::Span, Class::Data, 3).unwrap();
    producer.offer(Kind::Sample, Class::Data, b"s\n").unwrap();
    owner.started();
    owner.release();
    let joined = owner.finish();
    assert!(!joined.quiescent && !joined.drained);
    assert_eq!((joined.outstanding, joined.reserved_records, joined.reserved_bytes), (1, 1, 3));
    drop(held);
    let final_snapshot = producer.snapshot();
    assert_eq!(lost(&final_snapshot, Kind::Span, Loss::Abandoned), 1);
    assert_eq!(lost(&final_snapshot, Kind::Sample, Loss::WriteFailure), 1);
    assert_reconciled(&final_snapshot);
}

#[test]
fn panicking_sink_is_joined_and_retains_unwritten_records_as_loss() {
    let (producer, mut owner) = Owner::start(
        limits(),
        State { blocked: Mutex::new(true), panic_write: true, ..State::default() },
    );
    for _ in 0..2 {
        producer.offer(Kind::Counts, Class::Data, b"c\n").unwrap();
    }
    owner.started();
    owner.release();
    let result = owner.finish();
    assert_eq!(result.first_failure, Some(Failure::Panicked));
    assert_eq!(lost(&result, Kind::Counts, Loss::WriterStopped), 2);
    assert!(!result.drained);
    assert_reconciled(&result);
}

#[test]
fn concurrent_refusals_have_monotone_cumulative_cells_and_no_invented_loss_interval() {
    let mut bound = limits();
    bound.queue_records = 1;
    let (producer, mut owner) =
        Owner::start(bound, State { blocked: Mutex::new(true), ..State::default() });
    producer.offer(Kind::Sample, Class::Data, b"s\n").unwrap();
    owner.started();
    let barrier = Barrier::new(9);
    let complete = AtomicUsize::new(0);
    thread::scope(|scope| {
        for i in 0..8 {
            let (barrier, complete, producer) = (&barrier, &complete, &producer);
            scope.spawn(move || {
                barrier.wait();
                let kind = if i % 2 == 0 { Kind::Span } else { Kind::Observation };
                for _ in 0..1000 {
                    assert_eq!(
                        producer.offer(kind, Class::Data, b"x\n"),
                        Err(Refusal::Lost(Loss::QueueRecords))
                    );
                }
                complete.fetch_add(1, Ordering::SeqCst);
            });
        }
        barrier.wait();
        let mut previous = [0; 2];
        while complete.load(Ordering::SeqCst) != 8 {
            let snapshot = producer.snapshot();
            assert_eq!(snapshot.loss_from_ns, None);
            assert!(!snapshot.quiescent);
            for (i, kind) in [Kind::Span, Kind::Observation].iter().enumerate() {
                let current = lost(&snapshot, *kind, Loss::QueueRecords);
                assert!(current >= previous[i]);
                previous[i] = current;
            }
            thread::yield_now();
        }
    });
    owner.release();
    let result = owner.finish();
    assert_eq!(result.offered.iter().sum::<u64>(), 8001);
    assert_eq!(lost(&result, Kind::Span, Loss::QueueRecords), 4000);
    assert_eq!(lost(&result, Kind::Observation, Loss::QueueRecords), 4000);
    assert_reconciled(&result);
}

#[test]
fn close_race_distinguishes_outside_segment_refusals_from_counted_losses() {
    let mut bound = limits();
    bound.queue_records = 1;
    let (producer, mut owner) =
        Owner::start(bound, State { blocked: Mutex::new(true), ..State::default() });
    producer.offer(Kind::Sample, Class::Data, b"s\n").unwrap();
    owner.started();
    let started = Arc::new(AtomicBool::new(false));
    let counted = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..4 {
            let (producer, counted, started) = (&producer, &counted, &started);
            scope.spawn(move || {
                started.store(true, Ordering::SeqCst);
                for _ in 0..1000 {
                    match producer.offer(Kind::Span, Class::Data, b"s\n") {
                        Err(Refusal::Lost(Loss::QueueRecords)) => {
                            counted.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(Refusal::Closed) => {}
                        _ => panic!("unexpected offer result"),
                    }
                }
            });
        }
        while !started.load(Ordering::SeqCst) {
            thread::yield_now();
        }
        assert!(owner.wait(Duration::from_millis(5)).is_none());
    });
    owner.release();
    let result = owner.finish();
    assert_eq!(
        lost(&result, Kind::Span, Loss::QueueRecords),
        counted.load(Ordering::SeqCst) as u64
    );
    assert_eq!(result.offered.iter().sum::<u64>(), counted.load(Ordering::SeqCst) as u64 + 1);
    assert_reconciled(&result);
}

#[test]
fn invalid_limits_refuse_before_starting_a_worker() {
    let state = Arc::new(State::default());
    let mut bound = limits();
    bound.queue_records = 0;
    assert!(
        matches!(Writer::start(Sink(state.clone()), bound, Clock::new()), Err(e) if e.kind() == io::ErrorKind::InvalidInput)
    );
    assert_eq!(state.entered.load(Ordering::SeqCst), 0);
    assert_eq!(state.flushes.load(Ordering::SeqCst), 0);
}

#[test]
fn zero_or_invalid_write_progress_poison_output_without_retry() {
    struct BadProgress(bool);
    impl Write for BadProgress {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(if self.0 { bytes.len() + 1 } else { 0 })
        }
        fn flush(&mut self) -> io::Result<()> {
            panic!("failed stream must not flush");
        }
    }
    for (overreport, kind) in
        [(false, io::ErrorKind::WriteZero), (true, io::ErrorKind::InvalidData)]
    {
        let (producer, writer) =
            Writer::start(BadProgress(overreport), limits(), Clock::new()).unwrap();
        producer.offer(Kind::Sample, Class::Data, b"s\n").unwrap();
        let result = match writer.shutdown_until(Instant::now() + Duration::from_secs(2)) {
            Ok(result) => result,
            Err(_) => panic!("unblocked writer failed to join"),
        };
        assert_eq!(result.first_failure, Some(Failure::Write(kind)));
        assert_eq!(result.output_bytes, 0);
        assert_eq!(lost(&result, Kind::Sample, Loss::WriteFailure), 1);
        assert_reconciled(&result);
    }
}

#[test]
fn real_file_is_owned_drained_and_read_back_byte_for_byte() {
    struct FileOwner(std::path::PathBuf);
    impl Drop for FileOwner {
        fn drop(&mut self) {
            fs::remove_file(&self.0).unwrap();
        }
    }
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let path =
        std::env::temp_dir().join(format!("openswarm-diag-writer-{}-{stamp}", std::process::id()));
    let file = OpenOptions::new().write(true).create_new(true).open(&path).unwrap();
    let path = FileOwner(path);
    let (producer, writer) = Writer::start(file, limits(), Clock::new()).unwrap();
    let lines = [b"{\"fixture\":1}\n".as_slice(), b"{\"fixture\":2}\n"];
    for line in lines {
        producer.offer(Kind::Sample, Class::Data, line).unwrap();
    }
    let result = match writer.shutdown_until(Instant::now() + Duration::from_secs(2)) {
        Ok(result) => result,
        Err(_) => panic!("local file writer failed to join"),
    };
    assert_eq!(fs::read(&path.0).unwrap(), lines.concat());
    assert!(result.drained);
    assert_reconciled(&result);
}
