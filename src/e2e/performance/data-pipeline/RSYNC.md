# Synthetic live-view sender profile

Dated measurements and source-pinned execution evidence belong in `notes/LOG.md`.

[`rsync_profile.py`](rsync_profile.py) measures the optional SSH viewer's transfer
path with synthetic files. It complements the [reader profile](DESIGN.md).
Required native capture remains a separate measurement. Results do not establish
slowdown of a live swarm, browser performance or off-host data processing cost.

## Source and ownership

The local caller supplies the expected host boot ID, literal root IP address,
private lease identity, pinned known-hosts file and explicit source SHA-256 pins.
SSH uses strict host-key checking, the one supplied identity and no user SSH
configuration. Only an exclusive directory immediately under
`/opt/openswarm-observer-profile/` is created remotely. The parent directory must
be root-owned and private. No run service or live run path is used or changed.
All synthetic sources and diagnostics remain in that owned directory.

Exact copies of the observer helper and sender harness are installed in that
directory. The native filter is extracted as data from the pinned viewer's
`Remote.NATIVE_FILTER`, without importing or launching the viewer. The original profile's reviewed
viewer source is `openswarm-viewer` commit
`a3a55b1f7ace459d55d5677c0c09a5282c46247d`, `src/viewer/tap/osviz.py` SHA-256
`bbe70b7d7fbb73c2a0e70f041dd2110bf7ca778eb42aa301b27727745b75fabc`.
New profiles pin their own viewer source. The parser also accepts the exact
leading sender hide for `controller/evidence/controller-run.rc.tmp`; the expected
inventory excludes that single publisher scratch file. Broader hide patterns are
refused. Local tests accept an explicit `OPENSWARM_VIEWER_SHA256` with the source
path to exercise a newly pinned viewer without rewriting the historical pin.

The host must be reserved and quiescent. A boot check and empty Firecracker
census run before each remote operation. Those checks do not prove that no
other process consumes resources. Runtime binary hashes are retained for both
rsync endpoints, SSH, remote Python and GNU time; remote runtime pins are checked
again before transfers and readback.

## Cases and correctness

The same 1 MiB and 24 MiB target histories from the reader harness are reused.
Synthetic helper receipts are copied to `evidence/receipts`, which the native
viewer filter admits. Deterministically generated JSONL bodies contain base85
pseudorandom payloads, with initial size at most 1 MiB or 24 MiB. These have more
entropy than repeated events and remain synthetic. Initial bytes and hashes are
retained. The append adds 100 events, spend rows and body rows.

Each size has three serial transfers: initial, appended and unchanged. The
production two-second pause after a completed transfer is preserved. The
transfer retains `rsync -az --delete` and the exact filter list. `--stats` and an
owned sender wrapper are added for measurement. Every local file, byte count and
SHA-256 must equal the remote manifest projected through the pinned filter.
Extra files or symlinks fail the check. Initial, append and unchanged sender
receipts must all exist, have exit zero and retain their timing hashes.

Each sender has a 90-second bound and each local rsync a 100-second bound.
There is no retry or replacement. New output and remote directories must not
exist. All first failures and transport stderr remain; remote scratch is retained
for the operator. Owned subprocess groups are stopped on timeout or interruption.

## Measurement boundary

GNU time wraps the actual rsync sender and records user/system CPU, elapsed time,
maximum RSS, block I/O and context switches. Its elapsed time includes waits for
the receiver/network and has centisecond resolution. Wrapper process identity,
boot, cgroup, `/proc/self/io` deltas and child CPU are separate fields. Wrapper
I/O is not attributed to the sender; complete sender logical read-byte counters
are not available from this method. Sender block I/O is complete.

Rsync stats retain literal bytes, matched bytes, transferred file bytes and
protocol bytes sent/received. The ratio of literal bytes to received protocol
bytes is an observed compression indicator including protocol overhead, not a
pure compressor ratio or encrypted network-wire count. It remains distinct from
the delta-transfer savings. Unchanged transfers have no literal-byte denominator.

Sender measurements exclude SSH encryption, the local receiver, Tap reduction,
browser rendering and collector/provider work. No claim of all-observer coverage
is permitted. No provider keys or non-synthetic payloads are transferred.

## Invocation

The local output parent and the explicit source files must already exist. The
output directory and remote scratch child must be new.

```sh
python3 -I -B src/e2e/performance/data-pipeline/rsync_profile.py --host root@<OWNED_IP> --boot-id <BOOT_ID> --identity <LEASE_IDENTITY> --known-hosts <LEASE_KNOWN_HOSTS> --root /opt/openswarm-observer-profile/<NEW_NAME> --observer-source <OBSERVER_PY> --observer-sha256 <OBSERVER_SHA256> --viewer-source <OSVIZ_PY> --viewer-sha256 <OSVIZ_SHA256> --output <NEW_LOCAL_OUTPUT>
```

## Local Linux compression mechanism

[`local_transfer.py`](local_transfer.py) compares `-az` and `-a` on the same
synthetic fixtures, with six alternating pairs per size and three phases per arm.
Both rsync endpoints run in one isolated Linux VM. `--no-whole-file` forces delta
transfer and `--protocol=29` selects the Mac viewer's protocol generation. GNU
rsync on both ends does not establish compatibility or performance of the Mac
openrsync client. SSH, network transport and browser work are absent.

[`process_cost.py`](process_cost.py) retains the owned terminal child until its
I/O counters are read, then collects CPU using `wait4` and reaps it. CPU and
read counters include waited-for descendants, so these results cover both local
endpoints. Logical reads include protocol bytes and exclude memory-mapped page
touches; they are not physical disk traffic or isolated sender reads. Terminal
counter access needs root on the calibrated Ubuntu VM. No production policy is
changed. The [Linux proc documentation](https://man7.org/linux/man-pages/man5/proc_pid_io.5.html)
defines those counters. Calibration tests cover exact reads, waited-for children,
deadline expiry, interruption, signal restoration and owned-group cleanup.

The runner records its plan, source copies, binary hashes, host and boot ID
before measurement. Each transfer retains cost, stdout/stderr, expected and
actual inventories. Temporary synthetic fixtures are removed after inspection.
Every phase must match byte counts and hashes exactly; unchanged phases must
send no literal data. No retry or replacement is performed. Per-transfer bounds
are thirty seconds, with a ten-minute campaign admission deadline. The VM must
also have an independent finite shutdown and explicit deletion readback.

For execution, copy the runner, accounting helper, observer helper, sender
helper and an explicit viewer source named `osviz.py` into a new private VM
directory. Run the accounting tests there before the comparison, then invoke
`sudo python3 -IB local_transfer.py --out <NEW_OUTPUT>`. Source hashes must match
the retained review/calibration readback. A component result is a mechanism
finding only; sender/SSH measurements and native interference gates still apply
before publication.
