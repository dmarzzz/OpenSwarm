# Lifecycle helper implementation map

The normative contract is [RUST_LIFECYCLE.md](RUST_LIFECYCLE.md). The native helper is
`openswarm-lifecycle-helper /absolute/root-registration.json`; it is a normal root
service, never a setuid executable and never socket activated. The unprivileged
coordinator uses `Client` or `provider::RemoteProvider`. Every attempted START must
remain in coordinator ownership until successful STOP; `RemoteProvider::shutdown`
includes starts with lost replies.

The registration format is `config::Config`. `Config::public` derives immutable
public metadata for a participant. It accepts root-owned, link-count-one files and
requires distinct nonzero service/coordinator identities. The socket directory is
root owned with coordinator traversal, and fixed sockets are root:coordinator 0660.
The protocol accepts no caller-selected paths, executables, argv, UID, settings or
resource limits. The native adapter opens and copies registered artifacts into
root-only staging, hashes the copied descriptor and never hardlinks inputs.

`server` retains startup and facts tasks. Emergency STOP has a separate listener
and admission pool; kernel cancellation runs before the per-VM operation lock.
No durable I/O holds the global handle lookup lock. A cancelled startup cannot
spawn after the cancellation check because spawn and pidfd publication share a
short ownership lock with interrupt. If pidfd publication is uncertain, process
absence is not asserted. Native cleanup uses the owned pidfd and cgroup, verifies
`populated 0`, drains tasks and removes resources before releasing the UID claim.
Unknown allocator claims and incomplete publications remain occupied.

`store::Receipt` is the independent Witness input. Its fields are `protocol`,
`run`, `config` digest, `sequence`, `status`, optional `fact` and optional first
`startup` readback. Status binds the
handle, original request ID, recipe digest and role. Receipts have fixed names
`event-000000000000.json` under both the private state directory and
`evidence_dir/receipts`. The latter directory is root:Witness 0710 and its files
are root:Witness 0440 with one link. Both copies are fsynced before acknowledgement.
Witness reads these files itself; coordinator JSON is not authoritative evidence.

On restart, valid known history remains readable. A partial publication, missing
Witness mirror, unresolved VM, or malformed retained state denies new START.
Historical STOP cannot manufacture cleanup proof without live ownership. There is
no operator override before the separate M5 recovery implementation.

The native adapter consumes C8's registered admission limits and records the
independent startup readback before acknowledging Running. World recipes implement
the reviewed C7 bundle-drive, port and role-specific recipe fields described in
the normative contract. Native guest and whole-service acceptance remain separate
integration gates.
The registered image includes `launches_digest`; the helper requires facts v2 and
compares that digest before ready/terminal facts. Host cleanup and missing guest
facts remain separate outcomes.

## Verification boundary

The first Linux foundation run used an isolated compile preview while the facts
reader author was implementing its new APIs. Its four privileged tests verify
actual descriptor guards, distinct-UID admission for every verb, publication-crash
recovery, and pidfd cancellation. Those tests start no VM. Exact source/binary
hashes and cleanup readbacks are in `.runs/lifecycle/native-preview.json` in the
lifecycle worktree. Preview adapters do not verify facts, C6, Firecracker isolation
or performance. A fresh build from the integrated source and reviewed C6 image is
required before any full native claim.

Actual-source Linux checks through `9e0ed44` subsequently passed ordinary tests,
all-target Clippy, three lifecycle root fixtures and two sandbox root fixtures.
Their exact receipts and empty owned-resource readbacks are retained under
`.runs/lifecycle/native-9e0ed44/`. The C7 follow-up has portable contract evidence;
it has not yet launched a world VM or established a Witness verdict.
