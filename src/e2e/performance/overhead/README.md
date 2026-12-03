# External performance harness fixture

The first PF-05/06/07 slice provides an external trial ledger, persistent host
claims, phase deadlines, admission of model attempts, a startup-fixture scorer
and serial paired execution. It is standard-library Python and does not launch
cloud hosts, execute workloads or call model providers.

From the repository root:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -I -m unittest discover -s src/e2e/performance -p 'test_*.py'
PYTHONDONTWRITEBYTECODE=1 python3 -I src/e2e/performance/overhead/fixture.py --out .runs/performance/fixture-01
```

The journey retains an intentionally failed attempt, then executes two pairs in
AB/BA order with 100 synthetic Ready records per trial. Every output directory
is exclusive; rerunning requires a new path. A failed trial remains independent
of later trials. The report and every score say that native acceptance is false.
Synthetic startup timestamps test arithmetic only.

## Adapter boundary

`supervisor.Trial` appends bounded, fsynced records. All supervisors controlling a
host must share one private campaign root. Claims survive process exit, and no
automatic recovery clears them. State transitions and reservations are serialized
within each supervisor. An uncertain write/fsync outcome prevents further admission.
Phase transitions check elapsed monotonic time;
the execution adapter must also poll `check_deadline()` during blocking work and
cancel workload on expiry. A budget reservation precedes every model attempt,
including retries, refusals and invalid responses. Retention has its own bound;
neither timeout removes evidence or destroys a host. Numeric failure codes avoid
storing arbitrary provider or guest output in the ledger.
Release checks the retention deadline itself. Late verified fixture cleanup can
release the host, while the attempt retains its deadline or earlier failure.

`release_fixture_host()` checks exact host/lease/trial identity, current archive
generation, every pending-work counter and empty cleanup readback. It is a
fixture-only gate. Native integration still needs root/provider verification and
an A13 archive-side fence that prevents new work from queuing between an idle
snapshot and host reuse. The Python receipt classes are adapter arguments, not
archive wire schemas or trusted evidence by themselves.

`overhead.schedule()` requires the same fixed-work digest and required evidence
enabled in both arms. Each arm also pins its observation-settings digest. Seeds
are shared within each pair and order alternates. `run_pairs()` runs one trial
at a time and stops after an ineligible arm; it does not retry or omit failures.
The execute callback must retain its attempt before returning or raising. The
paired percentage is descriptive and does not implement promotion thresholds
or statistical acceptance.

`evaluate.evaluate_startup_fixture()` requires a pinned input digest, an exact
entity inventory and timestamps from one supervisor clock. Missing, duplicated,
extra or cross-clock records are ineligible. An asserted `valid` flag is not
accepted. Timestamps are nonnegative signed-64-bit nanoseconds, and malformed
nested inputs fail closed. This fixture format is deliberately separate from A14.

## Remaining native work

- Connect PF-01 profile limits and PF-04 exact-work checks to the execution adapter.
- Integrate A14 observations/decisions and existing authoritative native, replay
  and accounting verifiers. Candidate output cannot assert acceptance.
- Enforce per-agent reservations and actual provider/token/host budgets at their
  owners; add process cancellation and recovery after a supervisor crash.
- Accept archive A13 fencing and retention receipts before host reuse; preserve
  partial evidence, quarantine ownership and external destruction readback.
- Integrate the [controlled reader driver](../readers/README.md) readiness and
  retained outcomes with paired native trials; add the calibrated statistical evaluator.

No native or live performance gate is satisfied by this fixture journey.
