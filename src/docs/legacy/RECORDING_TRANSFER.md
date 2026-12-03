> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [`RUST_RECORDING.md`](../RUST_RECORDING.md) and the export in [`DEPLOY.md`](../DEPLOY.md).

# Sealed recording transfer

`recording_transfer.RecordingSource` and `RecordingSink` transfer an already
completed, independently acknowledged built-in world recording. They provide
bounded frames and durable local storage. They do not open a socket, authenticate
a peer, allocate a service UID or prove a distributed swarm completed. The future
two-box recorder service must bind the manifest digest to its authenticated game
contract and retain its own independent process and teardown evidence.

Both constructors require `expected_config`, the trusted configuration from the
admitted game contract. Its canonical encoding must equal the recorded bytes;
the receiver never takes its expected configuration from the incoming manifest.
Replay runs in a bounded Linux child, independently of the transfer service.
Unsupported resource enforcement refuses verification, including on macOS.
This is an experimental library seam, not a distributed service. At the
2026-10-13 wrap-up, local verification passed 52 tests and skipped nine Linux-only
cases. Actual Linux resource enforcement and a complete source-to-sink journey
using that worker remain unverified.

The source accepts the existing five fixed `recorder.FILES` only: configuration,
run metadata, ordered inputs, events and final state. It verifies the recorder
acknowledgement and exact replay, then opens regular files with `O_NOFOLLOW` and
`O_NONBLOCK` and checks their lengths and hashes. File descriptors stay owned
until `close()`. A changed source cannot obtain a successful receiver result
unless the received bytes still match the original manifest and replay exactly.

The canonical manifest is at most 8 KiB and contains the original recorder
acknowledgement. Its SHA-256 binds every chunk. A chunk names one fixed object,
its offset and at most 64 KiB of base64-encoded bytes; the complete JSON frame
is capped at 90,000 bytes. The five files together cannot exceed 64 MiB. Unknown
fields, duplicate JSON keys, path names, invalid hashes, noncanonical manifests,
holes, conflicting prefixes and oversized data refuse transfer. An EOF chunk
may be empty; an empty chunk before EOF is refused.

Both source and destination ancestor directories must be trusted host-owned
paths. The sink anchors file operations to an open directory descriptor, refuses
symlinks, nonregular leaves and writable hardlinks, and takes a nonblocking
exclusive lock. Writable
targets must be private files owned by the service. The destination parent must
already exist; creating or reopening the private destination syncs that parent.
A second receiver cannot share the destination. Its immutable manifest is published with
file and directory synchronization before object creation. Each accepted chunk
is synchronized before its next offset is returned. A write or sync error makes
the current receiver unusable. Reopening re-syncs retained files before exposing
any resume offset. Repeating identical bytes
is idempotent; a resumed receiver starts from durable file lengths. A partial
metadata staging file can resume only when it matches the intended prefix.

```python
from openswarm.recording_transfer import RecordingSource, RecordingSink
from openswarm.recorder import FILES
import json

# Local illustration of the codec. The distributed service supplies the
# authenticated transport between these independently owned endpoints.
with RecordingSource(recorded_directory, expected_config=game_contract.world()) as source:
    sizes = json.loads(source.manifest)["recording"]["files"]
    with RecordingSink(shipped_directory, source.manifest,
                       expected_config=game_contract.world()) as sink:
        for name in FILES:
            while sink.offset(name) < sizes[name]["bytes"]:
                sink.accept(source.chunk(name, sink.offset(name)))
        receipt = sink.finish()
```

`finish()` first verifies every complete file against the manifest and confirms
that the owned directory and file identities still match their paths. It then
replays the received inputs independently, requiring every event, score and
final state to agree, together with the declared input/event counts. Only then
does it publish `recorder.json`. The returned receipt includes the bounded
verifier's file digests and resource-limit readback. A directory-sync failure removes
a newly published acknowledgement and never returns success. An incomplete
transfer retains bounded partial evidence and has no completion acknowledgement.

Tests cover interrupted and repeated transfer, multi-chunk records, conflicting
resume, wrong manifests, unsafe leaves, replaced paths, malformed frames,
publication failure, hardlinks, failed-write recovery, and a sender that supplies
valid hashes for a forged score.
That forged score still fails independent replay. Local codec/storage tests use
trusted fixture replay; separate Linux worker tests are present for actual
resource limits but have not yet run on Linux.
Network authentication, live cross-host shipping, separate recorder/scorer
UIDs, and whole-swarm completion remain integration gates. Guest-world transcripts
must use their own guest replay protocol; this codec never imports world bundles.
