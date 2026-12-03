use super::*;

#[test]
fn worker_and_async_return_have_disjoint_exact_intervals() {
    let (sender, records) = channel();
    let origin = Instant::now();
    let mut profile = Profile::new(sender, origin, origin + Duration::from_nanos(10));
    profile.enter_at(origin + Duration::from_nanos(30));
    profile.finish_at(origin + Duration::from_nanos(80), true);
    profile.returned_at(origin + Duration::from_nanos(90));
    drop(profile);
    let summary = records.try_recv().unwrap();
    for (actual, offset, elapsed) in [
        (summary.dispatch, 10, 20),
        (summary.worker, 30, 50),
        (summary.return_to_async, 80, 10),
        (summary.enclosing, 10, 80),
    ] {
        let actual = actual.unwrap();
        assert_eq!(actual.offset, Duration::from_nanos(offset));
        assert_eq!(actual.elapsed, Duration::from_nanos(elapsed));
        assert!(actual.complete);
    }
    assert_eq!(summary.worker_success, Some(true));
    assert!(summary.returned);
    assert!(!summary.overflow);
}

#[test]
fn failed_load_and_unreceived_worker_result_are_not_successful_factories() {
    for (success, returned) in [(false, true), (true, false)] {
        let (sender, records) = channel();
        let mut profile = sender.profile(Instant::now());
        profile.enter();
        profile.finish(success);
        if returned {
            profile.returned();
        }
        drop(profile);
        let summary = records.try_recv().unwrap();
        assert_eq!(summary.worker_success, Some(success));
        assert_eq!(summary.worker.unwrap().complete, success);
        assert_eq!(summary.return_to_async.is_some(), returned);
        assert_eq!(summary.returned, returned);
        assert!(!summary.enclosing.unwrap().complete);
    }
}

#[test]
fn pending_dispatch_and_unwinding_worker_keep_incomplete_coverage() {
    let (sender, records) = channel();
    drop(sender.profile(Instant::now()));
    let summary = records.try_recv().unwrap();
    assert!(!summary.dispatch.unwrap().complete);
    assert!(summary.worker.is_none());
    assert!(summary.worker_success.is_none());

    let mut profile = sender.profile(Instant::now());
    let failed = std::panic::catch_unwind(move || {
        profile.enter();
        let mut artifact = Artifact::new(Some(&mut profile), Class::Rootfs, Mode::Fresh);
        let _timing = artifact.operation(Operation::Copy);
        panic!("injected worker failure");
    });
    assert!(failed.is_err());
    let summary = records.try_recv().unwrap();
    assert!(summary.dispatch.unwrap().complete);
    assert!(!summary.worker.unwrap().complete);
    assert!(summary.worker_success.is_none());
    let artifact = summary.classes[Class::Rootfs as usize][Mode::Fresh as usize];
    assert_eq!((artifact.attempted, artifact.completed), (1, 0));
    let copy = artifact.operations[Operation::Copy as usize];
    assert_eq!((copy.calls, copy.completed), (1, 0));
}

#[test]
fn aggregation_preserves_fresh_reused_and_failed_operation_counts() {
    let (sender, records) = channel();
    let mut profile = sender.profile(Instant::now());
    profile.enter();
    for bytes in [11, 13] {
        let mut artifact = Artifact::new(Some(&mut profile), Class::Rootfs, Mode::Fresh);
        for operation in OPERATIONS {
            artifact.operation(operation).unwrap().complete();
        }
        artifact.bytes(bytes);
        artifact.complete();
    }
    {
        let mut artifact = Artifact::new(Some(&mut profile), Class::Rootfs, Mode::Reused);
        artifact.bytes(11);
        artifact.operation(Operation::SetMode).unwrap().complete();
        drop(artifact.operation(Operation::Verify)); // Existing verification returned failure.
    }
    profile.finish(false);
    profile.returned();
    drop(profile);
    let summary = records.try_recv().unwrap();
    let fresh = summary.classes[Class::Rootfs as usize][Mode::Fresh as usize];
    assert_eq!((fresh.attempted, fresh.completed, fresh.bytes), (2, 2, 24));
    assert!(fresh.operations.iter().map(|v| v.elapsed_ns).sum::<u64>() <= fresh.elapsed_ns);
    assert!(fresh.operations.iter().all(|v| v.calls == 2 && v.completed == 2));
    let reused = summary.classes[Class::Rootfs as usize][Mode::Reused as usize];
    assert_eq!((reused.attempted, reused.completed, reused.bytes), (1, 0, 11));
    assert_eq!(reused.operations[Operation::Copy as usize].calls, 0);
    assert_eq!(reused.operations[Operation::SetMode as usize].completed, 1);
    assert_eq!(reused.operations[Operation::Verify as usize].calls, 1);
    assert_eq!(reused.operations[Operation::Verify as usize].completed, 0);
}

#[test]
fn queue_refusal_is_separate_from_a_completed_worker() {
    let (sender, records) = channel();
    for _ in 0..2 {
        let mut profile = sender.profile(Instant::now());
        profile.enter();
        profile.finish(true);
        profile.returned();
    }
    assert_eq!(records.counters(), Counters { offered: 2, queued: 1, full: 1, disconnected: 0 });
    assert_eq!(records.try_recv().unwrap().worker_success, Some(true));
    assert!(matches!(records.try_recv(), Err(TryRecvError::Empty)));
    drop(records);
    drop(sender.profile(Instant::now()));
    assert_eq!(
        sender.counts.snapshot(),
        Counters { offered: 3, queued: 1, full: 1, disconnected: 1 }
    );
}

#[test]
fn saturating_diagnostic_totals_are_explicit_without_changing_completion() {
    let (sender, records) = channel();
    let mut profile = sender.profile(Instant::now());
    profile.enter();
    profile.summary.classes[0][0].bytes = u64::MAX;
    {
        let mut artifact = Artifact::new(Some(&mut profile), Class::Tool, Mode::Fresh);
        artifact.bytes(1);
        artifact.complete();
    }
    profile.finish(true);
    profile.returned();
    drop(profile);
    let summary = records.try_recv().unwrap();
    assert!(summary.overflow);
    assert_eq!(summary.classes[0][0].bytes, u64::MAX);
    assert_eq!(summary.worker_success, Some(true));
}

#[test]
fn disabled_artifact_has_no_operation_timers() {
    let mut artifact = Artifact::new(None, Class::Bundle, Mode::Fresh);
    for operation in OPERATIONS {
        assert!(artifact.operation(operation).is_none());
    }
    artifact.bytes(u64::MAX);
    artifact.complete();
    assert!(artifact.observed.is_none());
}

#[test]
fn cancelled_async_await_does_not_claim_the_blocking_worker_returned_to_it() {
    let (sender, records) = channel();
    let mut profile = sender.profile(Instant::now());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let (started, entered) = tokio::sync::oneshot::channel();
    let (release, wait) = mpsc::sync_channel(1);
    let task = runtime.spawn(async move {
        let mut profile = tokio::task::spawn_blocking(move || {
            profile.enter();
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            profile.finish(true);
            profile
        })
        .await
        .unwrap();
        profile.returned();
    });
    let entered =
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(5), entered).await });
    task.abort();
    let cancelled = runtime.block_on(task);
    let released = release.send(());
    drop(runtime); // Retains and joins the blocking worker before reading its dropped result.
    assert!(entered.is_ok_and(|entered| entered.is_ok()));
    assert!(released.is_ok());
    assert!(cancelled.unwrap_err().is_cancelled());
    let summary = records.try_recv().unwrap();
    assert_eq!(summary.worker_success, Some(true));
    assert!(summary.worker.unwrap().complete);
    assert!(!summary.returned);
    assert!(summary.return_to_async.is_none());
    assert!(!summary.enclosing.unwrap().complete);
}
