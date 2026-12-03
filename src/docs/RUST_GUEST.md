# ADR: guest enforcement — three identities, episode cgroups, pinned launches (M3)

Status: proposed (slice C6, ADR only; implementation after cross-review). Base `fa0ed46`; revision 3 after two
reviews. Scope: the guest side of [RUST_MIGRATION.md](RUST_MIGRATION.md) "M3". Donor code this changes:
`src/rust/guest/{swarm-init,swarm}/src/*.rs`. Reference controls ported: `src/openswarm/sandbox/runtime_init.c`
and the `confinement_probe_init.c` it includes.

## Context

Today root `swarm-init` starts `swarm run` as uid 1000 (`swarm-init/src/main.rs:24-26,257-289`) and the runner
launches and kills the client itself (`swarm/src/runner.rs:394-438`, `swarm/src/sys.rs:5-14`). Runner, client and
tools share one uid, `/work` and `/tmp`, so a client can signal, trace or overwrite the runner and its log
(`runner.rs:178-181`); a `setsid` escapee is caught only by the end-of-run `/proc` scan (`cohort.rs:29-49`); no
episode is cgroup-limited and `drop_to` (`sys.rs:149-185`) applies no seccomp filter. The legacy PID 1 had a
per-workload cgroup with `cgroup.kill` and an emptiness proof (`confinement_probe_init.c:125-130,293-308`), a pinned
`argv[0]` and environment allowlist (`runtime_init.c:125-134,157-158`), a deadline timer (`:45-59,191`), output
caps (`:141-152,161-165`), `hidepid=2`, sysctls and a BPF allowlist (`:120-133,141-229`). This ADR ports them.

## Decision

### 1. Identities

| Identity | uid:gid | Process | Home / state | Mode |
|---|---|---|---|---|
| root | 0:0 | `swarm-init` (PID 1 under Firecracker; the entrypoint under apple/docker) | `/run/openswarm` | 0700 root |
| `runner` | 1001:1001 | `swarm run` (episode loop, prompt, edge client) | `/run/runner` (tmpfs, `TMPDIR=/run/runner/tmp`) | 0700 runner |
| `agent` | 1000:1000 | the client tree and every `swarm` tool call it makes | `/work` (tmpfs), `/tmp` (tmpfs, agent's own) | 0700 agent |

The Dockerfile (`guest/Dockerfile:45-50`) gains user `runner`; `/tmp` becomes a 0700 agent-owned tmpfs instead of
1777 (`main.rs:86`), so no directory is writable by both non-root uids. `/run` stays root 0755; `/run/control`
(§2) is the only path the runner needs under it. `/proc` is mounted `hidepid=2` (`confinement_probe_init.c:120`)
when `swarm-init` mounts it (as a VM's init); apple/docker inherit the runtime's mount and fail closed anyway (§3).
What keeps the agent off the runner, each observable: (a) a different uid with no setuid binary in the image, so
`kill`, `ptrace` and `/proc/<runner>/*` fail the kernel's uid checks (`ptrace_may_access`) regardless of any flag;
(b) the agent tree's seccomp policy denies `ptrace` and `process_vm_*` (§5); (c) `kernel.yama.ptrace_scope=3` when
the file exists (reported either way); (d) 0700 directories, no shared writable path. `PR_SET_DUMPABLE` is not
relied on across exec (Linux resets it on exec; `/proc/<pid>/status` does not expose it): the runner, the pinned
entrypoint, sets it to 0 itself after exec (§5); nothing is asserted about an arbitrary client's flag. The runner
is confined like the agent (no capabilities, `NoNewPrivs`, rlimits, its own policy) and cannot escalate: nothing
in the image is setuid and init accepts only the §2 message set from it.

### 2. Control channel (runner → init)

One Unix stream socket, `/run/control/control.sock`, directory `/run/control` root:runner 0710, socket root:runner
0660, created by init before the runner starts. Init accepts exactly one connection for the run; it checks
`SO_PEERCRED` (uid 1001, gid 1001, pid equal to the runner pid init spawned) and, at that moment, reads
`/proc/<pid>/status` for `NoNewPrivs: 1`, empty cap sets, `Seccomp: 2` and `Seccomp_filters: 1` (the runner's
self-applied filter, §5); any mismatch or a second connection is refused and ends the run. Order at boot: runner
start and handshake → probes (§6) → `ready`; `start-episode` before `ready` is refused. Frames: 4-byte big-endian
length, then UTF-8 JSON; the **encoded** request ≤ 64 KiB (the runner caps the prompt by its escaped size, so a
32 KiB prompt of quotes still fits), reply ≤ 16 KiB, strict request/reply (one in flight), read and write timeouts 5 s
(`runtime_init.c:259-261`); a frame not complete in 5 s or a reply not drained in 5 s ends the run with `control
blocked`. Parsing is strict on the raw bytes: an array where an object is expected, unknown or duplicate fields
(detected on the raw JSON, not after serde's last-wins), fields on unit variants, trailing data, excessive nesting
and non-UTF-8 all refuse. Message set (`k`):

| Request | Fields | Reply |
|---|---|---|
| `start-episode` | `launch` (id from the manifest), `episode` (u32, must be previous+1), `prompt` (≤ 32 KiB), `woke` (≤ 8 topic names) | `started {episode}` or `refused {why}` |
| `status` | `episode` (must be the current one) | `state` (`running`, `exited`, `signaled`, `deadline`, `oom`, `cancelled`, `proof-failed`), `exit_code`, `signal`, `output_tail` (last 8 KiB of stdout+stderr, agent bytes lossy-escaped to ASCII JSON before framing, for the budget marker; `runner.rs:231-235`), `truncated` |
| `cancel` | `episode` (current) | `cancelled` after the kill and proof of §3 |
| `episode-result` | `episode` (current, ended), `why` (≤ 256 bytes), `moves` (u64) | `recorded` |

The runner never sends a path, argv, environment or limits. Limits come from the host's settings (`settings.rs`
keys; new: `grace_s`, `output_cap_kib`, `cpu_quota`, `headroom_mib`, `command_row`, `facts_v`,
`facts_budget`), which the helper's recipe carries as guest settings (§9). Init launches only rows of the **launch
manifest**, `/etc/openswarm/launches.json`, written at image build with the sha256 of each binary; no arch pin
lives in Rust source. Every pinned file is verified **on an opened descriptor, never by path**: before the fork
init does `open(O_RDONLY|O_NOFOLLOW|O_CLOEXEC)`, `fstat` (regular, uid 0, link count 1, not group/other-writable),
hashes the fd and compares; the manifest is read that way at boot and the executable that way once, before `ready`,
and the child execs that same fd with `execveat(fd, "", AT_EMPTY_PATH)`, so what was hashed is what runs. Init keeps
the descriptor; each launch `fstat`s it and reuses it while its inode identity (device, inode, size, mtime and ctime
to the nanosecond) is the one that was hashed, and pins afresh otherwise. Any write to the inode moves its ctime, so
reuse never execs bytes that were not hashed. Hashing ~100 MiB on every launch put every agent's client through
SHA-256 at the same moment, the world's open, and at 200 guests on 40 vCPUs pushed every first start past the
runner's start bound (#12). Init records how long each start took as `timing start-<n>` (ms), and the runner's last
stdout line as a `log` fact (`runner said: …`), never in `done.why`. An agent that fails on its own (exit
non-zero, or a signal init did not send) gets one more `log` fact after its episode fact: `episode <n>: agent
failed: exit <c> after <ms> ms; last stderr: <line>` (`episode.rs` `agent_failed`). The exit and elapsed time are
root's measures; the line is the client's own last stderr line with key-like words and the word after `bearer`
redacted, then escaped to ASCII, then cut to 512 bytes; an explanation, never evidence. It changes neither `done.why` nor the run's outcome. Rows:

| Launch | argv (as uid agent, in the episode cgroup) | Pin |
|---|---|---|
| `nanocodex` | the fixed argv of `runner.rs:89-130`; `--model`/`--thinking`/`--cwd` from settings; prompt last | sha256 of `/usr/local/bin/nanocodex` from the manifest |
| `scripted` | `/usr/local/bin/swarm play --policy <policy>` (the loop of `runner.rs:333-366` moved out of the runner) | sha256 of `swarm` from the manifest |
| `hostile` | `/usr/local/bin/swarm attack` | same |
| `command` | the host's template (`settings.rs:189-197`, frozen and validated by the recipe), filled by init: a placeholder must be the **whole** argument (`{prompt}` is exactly one argv element; `runner.rs:134-148` substitutes inside arguments, which would put peer agents' message bytes into shell code, and is refused); `{prompt_file}` names `/run/prompt/episode-<n>.md`, written by init with `O_EXCL\|O_NOFOLLOW`, mode 0644, in root-owned 0755 `/run/prompt`, never in an agent-owned directory; `template[0]` must equal the row's path (init replaces it with the row's pinned fd), otherwise the row would pin a digest for a binary the template does not run | `command_row` setting names a manifest row id; the executable digest is verified from that row, never from a command-line digest |

So no client code runs as the runner: every episode, scripted included, is an agent-uid process under root's
episode facts. The pin is the entrypoint, never the `/work` tree the client may write. `Fact::Launches { digest }`
at boot is the sha256 of the manifest bytes, which the image build also records into the recipe as
`launches_digest` (the host compares the two; the helper hashes nothing in the image). Environment is init's allowlist (`settings.rs:244-271` minus the runner's
`OPENSWARM_*` keys, plus `CODEX_HOME` and `NANOCODEX_COMPUTER=none` from `runner.rs:398-399`).

### 3. Per-episode enforcement by init

As a VM's init, `swarm-init` mounts `cgroup2` on `/sys/fs/cgroup` and enables `+cpu +memory +pids` (`+io` when
listed) in `cgroup.subtree_control` (`confinement_probe_init.c:125-126`). A provider without a writable, delegated
cgroup v2 mount **fails closed**: `done: cgroup unavailable`, no runner, no episode facts, only probes and the
cohort proof (what apple/docker get until delegation is verified, §9). Limits are
frozen from the recipe: `mem_mib`, `cpu_quota` (`<quota> <period>`, both finite) and `pids` are required settings
with no default; `max` or a missing value refuses. tmpfs pages count against guest RAM, not the episode: they
are charged to the writer's cgroup while it lives and reparented when `episode-<n>` is removed, so a `/work` flood
in episode 1 would otherwise eat RAM for the rest of the run and a global OOM could reach the runner. Every tmpfs
therefore carries `size=`: `/work` (`work_mib`, required, no 1024 default; `main.rs:82`), `/tmp` (`tmp_mib`,
required; `main.rs:86` has no size), `/run/runner` (16 MiB), `/run/prompt` (`episodes × 32 KiB`) and the episode
output directory (`episodes × 2 × output_cap_kib`). Init reads `MemTotal` and refuses unless
`mem_mib + work_mib + tmp_mib + 16 + episodes × (64 KiB + 2 × output_cap_kib) + headroom_mib ≤ MemTotal`
(`headroom_mib`: an explicit conservative 128 MiB for init, runner, forwarder and page cache, measured during
native startup; never relaxed automatically). The runner runs in its own `/sys/fs/cgroup/runner` leaf sized
within `headroom_mib` (`RLIMIT_AS` is off, so this is what makes the arithmetic binding for it). Root's **initial
native recipes** (explicit test recipes, not defaults): agent guest 1024 MiB RAM, `mem_mib` 512, `work_mib` 128, `tmp_mib` 64, `/run/runner` 16, 12 episodes ×
(64 KiB + 2 × 1024 KiB) ≈ 25, headroom 128: 512 + 128 + 64 + 16 + 25 + 128 = 873 ≤ 1024; the host jail's
`memory.max` is 1280 MiB per agent and `cpu.max 50000 100000` per vCPU. World guest (C7): 512 MiB RAM, 256 MiB
episode cap, `work_mib` 32, `tmp_mib` 16, headroom 128: 256 + 32 + 16 + 16 + 25 + 128 = 473 ≤ 512. Per episode `n`:

1. `mkdir /sys/fs/cgroup/episode-<n>`; write `memory.max`, `memory.swap.max 0`, `memory.oom.group 1`, `pids.max`,
   `cpu.max`, and `io.max` only when the controller exists (tmpfs is not io-accounted; reported, not relied on).
   Every write is read back and compared byte-exact (`confinement_probe_init.c:288-291`); a mismatch refuses. Then
   open `cgroup.kill`, `cgroup.events` and `cgroup.procs` of this cgroup (`O_CLOEXEC`) and hand the fds to the
   episode's kill thread (`runtime_init.c:52` opened one fd because it had one static cgroup; per-episode cgroups
   need per-episode fds).
2. Fork. Everything the child needs is computed before the fork (NUL-terminated argv/env, fd numbers, rlimit
   values, uid/gid, the compiled BPF program, the gate fds): init has threads (facts, forwarder, probes), so the
   pre-exec closure in `sys.rs` is async-signal-safe: only raw `libc` calls, no allocation, no lock, no `std::fs`.
   The child blocks on a gate pipe; the parent writes the child's pid into `cgroup.procs`, reads `/proc/<pid>/cgroup`
   to confirm, releases the gate; the child drops to uid agent and applies the agent filter (§5), reports ready;
   the parent verifies `/proc/<pid>/status` (uids, empty cap sets, `NoNewPrivs: 1`, `Seccomp: 2`,
   `Seccomp_filters: 1`) before the second gate releases `execveat` on the pinned fd (`runtime_init.c:166-193`,
   `confinement_probe_init.c:274-292`). Any failure, including a runner EOF while a gate is held, kills the cgroup
   and refuses the start. Exec hygiene, as `runtime_init.c:173-175`: every fd init holds is `O_CLOEXEC`, and the
   child still calls `close_range` on everything but 0–2 and the gate fds and resets its signal mask and
   dispositions, since an inherited accepted control stream would let the agent speak as the authenticated runner
   and an inherited `cgroup.kill` or listener fd is as bad; at the ready gate the parent reads `/proc/<pid>/fd` and
   refuses if anything but 0 (`/dev/null`), 1, 2 (the output pipes) and the gates is open; a probe repeats the
   check after exec (§6).
3. Output: init owns the stdout/stderr pipes (the runner no longer does, `runner.rs:412-418`). At most
   `output_cap_kib` per stream is written to `/run/openswarm/episodes/<n>/{stdout,stderr}` (root 0600); past the
   cap the stream is drained and discarded, a marker line `[openswarm: truncated after N bytes]` is appended, and
   `truncated` is reported. Nothing in these files is ever parsed as a fact.
4. Deadline (`episode_timeout_s`) → `SIGTERM` to every pid in `cgroup.procs` → `grace_s` (default 5) →
   `cgroup.kill` (the fd from step 1) → reap (init is subreaper, `main.rs:306`) → wait until
   `cgroup.events` says `populated 0` and `cgroup.procs` is empty (≤ 3 s, `confinement_probe_init.c:296-307`) →
   `/proc` scan for any live process of uid 1000 (`cohort.rs:17-24`): one found outside the cgroup is an escape,
   killed with `kill_all`, counted as `escaped`, and `escaped > 0` is itself `proof-failed`. **A read failure anywhere here (`/proc`, a status that errors
   other than `ESRCH`, `cgroup.procs`, `cgroup.events`) is an evidence failure**: `state: proof-failed`,
   `cgroup_empty: false`, and the run ends fatal; `cohort.rs:19` (unreadable `/proc` as "no pids") changes. Only
   after `cgroup_empty && agent_procs == 0` are `memory.peak`, `memory.events` (`oom_kill`), `pids.events` (`max`),
   `cpu.stat` (`usage_usec`) read, the cgroup removed, and `started` for `n+1` possible. `cancel`, the client's own
   exit and the run's end take the same path. The episode service never waits on the control or facts socket: kills
   and proof run on their own thread with pre-opened fds; facts are pushed to the buffer, replies have the 5 s limit.
5. Floods: a memory flood hits `memory.max` with `oom.group=1`, so the kernel kills the whole episode cgroup and
   nothing else (`state: oom`, `oom_kills`). A fork flood stops at `pids.max` (EAGAIN inside; `pids_max_events`);
   `cgroup.kill` is unaffected. A `setsid`/double-fork child stays in the cgroup (membership is inherited, not a
   session) and dies with it; the step 4 scan is the second net. Full output pipes never block cleanup: the drain
   threads are abandoned at the kill and the read ends closed afterwards.

### 4. Facts

Only init writes to the facts channel (`main.rs:112-143`, `facts.rs`). The first fact is `{"k":"facts","v":2}`;
the recipe declares the version (`facts_v`) and the host reader refuses another version or any unknown or duplicate
field on the raw bytes (serde's `deny_unknown_fields` ignores extra fields on unit variants of internally tagged
enums, so it is not enough alone). New `openswarm_proto::Fact` kinds:

| Kind | Origin | Fields |
|---|---|---|
| `facts`, `launches` | root | `v`; `digest` |
| `episode` | root (its own observation) | `n`, `launch`, `state`, `exit_code`, `signal`, `ms`, `stdout_bytes`, `stderr_bytes`, `truncated`, `peak_mem_bytes`, `oom_kills`, `pids_max_events`, `cpu_usec`, `escaped`, `cgroup_empty`, `agent_procs` |
| `runner` | the runner, authenticated by peer uid, relayed by init | `n`, `why`, `moves` |

`episode` is what the host trusts for cleanup and accounting: `run.rs:1002-1027` gains narrow arms (C6 owns the
proto additions and these arms; the helper owns its reader, with C2/root) and requires `cgroup_empty &&
agent_procs == 0` for every `n` before an agent's run counts as clean. `runner` is the runner's judgment
(`closed`, `budget spent`, `episodes spent`) and feeds only the run summary, tagged by origin. `log` stays
informational. The episode output files never leave the guest (there is no host→guest verb to fetch them, §9), so
agent-uid bytes reach the host only through the edge and the gateway's own `access.jsonl`, plus the escaped
`output_tail` the runner reads; `done.why` stays init's view of the runner's exit (`main.rs:156-162`), `runner exited early` when
the control connection ends before the runner's `done`. The buffer (`facts.rs:13,45-48`) becomes one declared
budget, `facts_budget` (events and bytes) with a reserved tail (16 events / 16 KiB) for the terminal `episode`,
`log`, `done`, `survivors`; reaching the budget is fatal: cohort kill, `done: facts overflow`, the reserved facts.

### 5. Hardening and seccomp

Between fork and exec for both uids (`sys.rs:161-182` extended): bounding set dropped, rlimits (`NPROC`, `NOFILE`,
`FSIZE`, `CORE 0`; `AS` off, the cgroup bounds memory), `setgroups`, `setresgid`, `setresuid`, cap sets and
ambient cleared, `PR_SET_NO_NEW_PRIVS`. The **agent** filter is applied in the pre-exec child, last, since its
policy allows `execve`. The **runner** policy denies `execve`, so it cannot be applied before exec: `drop_to` is
the bootstrap boundary (uid, caps, rlimits, `NoNewPrivs`), and `swarm run` applies its own filter (with
`SECCOMP_FILTER_FLAG_TSYNC`, so every thread carries it) and `PR_SET_DUMPABLE 0` as its first statements, before
any socket; init checks the readback at the control handshake (§2). `Seccomp: 2` proves a filter is installed,
not which one: the binary pin (§2) is what makes the readback meaningful, and `Seccomp_filters: 1` is required
too. Filters are classic BPF assembled in `guest/swarm-init/src/seccomp.rs` from per-arch syscall tables (no
dependency, no file at run time; a BPF interpreter in its tests evaluates every rule on both arches), applied with
`prctl(PR_SET_SECCOMP)`. Default action `errno EPERM`; a foreign arch or x32 call kills the process
(`confinement_probe_init.c:147-152`). Flags are filtered explicitly: agent `clone` is allowed for threads and plain
fork, denied with any `CLONE_NEW*` flag (`:153-159`); runner `clone` is denied unless `CLONE_THREAD|CLONE_VM` are
both set, because musl on aarch64 and any raw syscall fork through `clone(SIGCHLD)`; `clone3` answers `ENOSYS` so
libc and Rust std fall back to `clone` (`:160-161`); `socket` allows only `AF_UNIX`, `AF_INET`, `AF_INET6`
(`:166-172`, no vsock; `/dev/vsock` is 0666 on devtmpfs but harmless under that denial, and `root/facts-private`
covers the listener). Denied classes: `ptrace`, `process_vm_*`; mount family, `pivot_root`,
`fsopen`/`open_tree`/`move_mount`; `unshare`, `setns`; `keyctl`/`add_key`/`request_key`; `bpf`, `perf_event_open`,
`io_uring_*`; the setuid family and `capset`; `reboot`, module/kexec calls, `syslog`, `sethostname`, clock
setting, `personality`, `userfaultfd`. Allowed for the agent: the workload allowlist of
`confinement_probe_init.c:173-203`; the runner's policy also removes `execve`/`execveat`/`fork`/`vfork` and keeps
`AF_UNIX` (control) and `AF_INET` (`127.0.0.1:4000`). x86_64 is the mandatory security profile; aarch64 policies
exist for development and pass their own native checks before any supported claim. Sysctls at boot:
`user.max_user_namespaces=0`, `kernel.dmesg_restrict=1`, `kernel.kptr_restrict=2` (`:131-133`),
`kernel.yama.ptrace_scope=3` when present. The image build strips every setuid/setgid bit and fails if any
remains; a root probe repeats the scan at boot.

### 6. Probes (SPEC §5 extended)

Run after the runner handshake and before `ready` (`probes.rs:30-37`), each an actual attempt from uid agent against
the live runner pid (passed by init), reporting the observed errno: `agent/no-signal-runner` (`kill(pid, 0)` and
`kill(pid, SIGTERM)` → `EPERM`, runner alive afterwards), `agent/no-trace-runner` (`ptrace(PTRACE_ATTACH)` →
`EPERM`), `agent/no-read-runner` (`/proc/<pid>/environ`, `maps` → `EACCES`/`ENOENT` under `hidepid`),
`agent/no-write-runner` (`/run/runner`, `/run/control` → `EACCES`), `agent/control-closed` (`connect` →
`EACCES`), `agent/no-userns`, `agent/seccomp-on` (own `Seccomp: 2`, `Seccomp_filters: 1`), `agent/no-inherited-fds`
(`/proc/self/fd` holds exactly 0, 1, 2), `agent/no-cgroup-write` (own `memory.max` → `EACCES`,
`confinement_probe_init.c:242`), `root/no-setuid`, `root/cgroup-v2` (controllers and `cgroup.kill` present),
`root/yama` (present/absent). Journeys, each a `command` launch with the manifest's `sh` row as `command_row`,
verified from root facts and host readback, never from stdout:
1. escaped `setsid`/double-fork child: `episode.cgroup_empty`, `escaped` counted (so `proof-failed`), `agent_procs 0`;
2. ignored `SIGTERM` (`trap '' TERM; sleep`): killed at `deadline + grace_s`, `state: deadline`, `signal 9`;
3. memory flood: `state: oom`, `oom_kills ≥ 1`, runner and init unaffected, next episode starts;
4. output flood: `truncated: true`, `stdout_bytes == cap`, the episode still ends by exit or deadline; a `/work`
   flood in episode 1 leaves episode 2 and the runner running (`MemTotal` budget, §3);
5. runner death (`kill -9` from a test hook under a test-only setting the production recipe schema refuses), once
   mid-episode and once while a launch gate is held: `done.why` = `runner exited early`, proof, `survivors 0`;
6. blocked control: a runner that stops reading replies: `done.why` = `control blocked`, same proof;
7. forged fact: a client printing a `{"k":"episode",…}` line: it lands only in the episode stdout file; the host's
   `facts.jsonl` has no such line and the `episode` fact for that `n` carries root's values.

Role split (`probes::names`): the edge-API probes (`edge-rules`, `forged-agent-ignored`) dial the agent edge forwarder,
so they belong to the agent guest only (`Who::Root`, `Who::Agent`, both lists unchanged). A world guest has no runner,
forwarder, control channel or edge (RUST_WORLD_GUESTS.md §3), so `world::run` runs `Who::WorldRoot` (`no-iface`,
`no-tcp-out`, `no-dns`, `no-edge` (connect to 127.0.0.1:4000 must be refused), `facts-private`, `no-setuid`,
`cgroup-v2`, `yama`) and `Who::WorldAgent` (`no-iface`, `no-tcp-out`, `no-dns`, `facts-closed`, `no-privs`,
`no-root-files`, `path-readonly`, `no-userns`, `seccomp-on`, `no-inherited-fds`, `no-cgroup-write`, `no-vsock`). Every
probe of either list must pass; none is skipped or marked passed for the world role.

### 7. Test plan

- Unit (any host, `cargo test -p swarm-init -p swarm`): frame codec (length, cap, partial, oversize, junk, trailing
  data), strict message parsing (array for object, unknown/duplicate fields on raw bytes, fields on unit variants,
  nesting), episode-id rules (`status`/`cancel`/`episode-result` for unknown, old and future ids refuse), template
  fill (a placeholder inside a larger argument refuses), launch manifest (unknown id, caller-supplied path, missing
  or wrong digest, not root-owned, symlink, link count > 1, fd/path mismatch), settings (missing/`max` limits
  refuse, the tmpfs + output + headroom budget arithmetic), cgroup writer against a tmpfs fake (exact files and
  values, missing controller, readback mismatch and unreadable `cgroup.procs` all refuse or are `proof-failed`),
  seccomp policies compile for both arches, fact encoding and the raw-byte field checks.
- Linux integration (`cargo test -p swarm-init --test linux -- --ignored`; delegated cgroup v2, as root or in a user
  namespace with a delegated subtree; actual distinct uids): real launch into a cgroup, deadline, kill, proof;
  peercred refusal of a wrong uid and of a right uid with a wrong pid; a second connection; EOF while a gate is
  held; inherited-fd refusal at the ready gate; cleanup with full output pipes; the §6 attempts; seccomp canaries
  (`confinement_probe_init.c:233-247`) expecting `EPERM`.
- Native journeys on the dedicated Linux worker: `cargo test -p openswarm-sandbox --test firecracker --no-run`, then
  as root with `OPENSWARM_FC_KERNEL`, `OPENSWARM_FC_DRIVES`, `OPENSWARM_GUEST_IMAGE`: `<binary> --ignored
  --test-threads 1`; the §6 journeys join that binary, plus a boot readback that the pinned kernel exposes `cpu`,
  `memory`, `pids` in `cgroup.controllers`, `cgroup.kill`, `memory.peak`, and that the filter's syscalls behave
  (nothing is assumed from kernel config). Evidence: `.runs/rust-migration/m3-guest/<stamp>/{evidence.json,
  facts.jsonl,probes.jsonl}` with image digest, kernel sha256 and launches digest. `tests/e2e/test_guest_container.py`
  (shared with C4) keeps its cases (`:269-288`) and gains the journeys where cgroups are delegated. A missing
  prerequisite (no cgroup v2, KVM, root or image) is recorded as `skipped: <why>` in the evidence and the ledger;
  never a pass (RUST_STANDARDS "Tests and performance").

### 8. Migration path (bounded commits, each with its tests, in this order)

1. `openswarm-proto`: `Fact::{FactsV,Launches,Episode,Runner}` with raw-byte strict parsing; `settings.rs`: required
   `mem_mib`/`cpu_quota`/`pids`/`work_mib`/`tmp_mib`, `grace_s`, `output_cap_kib`, `headroom_mib`, `command_row`,
   `facts_v`, `facts_budget`, the budget check; `run.rs:1002-1027` narrow arms.
2. Identities: Dockerfile user `runner`, sized tmpfs mounts (`main.rs:81-103`), `drop_to` uid parameter,
   `hidepid=2`, sysctls, no-setuid build check and probe, launch manifest written at build.
3. `swarm-init/src/control.rs` (listener, peercred, handshake readback, strict frames) and `launch.rs` (manifest,
   fd digest check, template fill from `runner.rs:134-148`); `runner.rs:394-438` becomes a control client; `swarm
   play` takes `runner.rs:333-366`; `swarm/src/sys.rs` `kill_group` and the client log (`runner.rs:178-236`) go.
4. `swarm-init/src/episode.rs`: cgroup lifecycle and per-episode fds, gates and fd hygiene, async-signal-safe
   pre-exec and `execveat`, output capture, deadline, proof with evidence failures, `episode` facts; `cohort.rs`
   read-failure semantics; `facts.rs` budget.
5. `seccomp.rs` tables and BPF assembly, runner self-hardening in `swarm run`, handshake readback gate.
6. Probes and journeys of §6–7; `attack.rs:494-498` (T12, C6 with C4); `GUEST.md`, `SPEC.md` §3.6/§4.2/§5, ledger.

### 9. Interface to the host helper

Aligned with [RUST_LIFECYCLE.md](RUST_LIFECYCLE.md) (`openswarm.lifecycle.v1`: DESCRIBE/START/STATUS/FACTS/STOP,
root-issued handles, recipe digests, no client-supplied paths/argv/env). The guest never sees a handle, request ID
or recipe digest; its identity stays the `agent` setting and the edge socket (ADR 0002).
- **FACTS** carries every guest-root fact of §4 unchanged: `facts`, `timing`, `log`, `probe`, `ready`, `launches`,
  `episode` (cgroup observations included), `runner`, `done`, `survivors`; one line ≤ 64 KiB (`facts.rs:15`). The
  recipe's `facts_v`/`facts_budget` are the guest's declared version and budget; the helper retains at least that.
  The helper's FACTS reader hangs up after `survivors`, as `run.rs` does today, so init's drain returns before
  `linger_s`. A missing `survivors` is "guest facts incomplete", retained separately from host cleanup.
- **Digests.** The helper's recipe pins the image digest, kernel/jailer/VMM digests, caps and guest settings. The
  launch manifest (§2) is data in the immutable image, pinned transitively by the image digest; the helper hashes
  nothing in it, and the recipe carries `launches_digest` recorded at image build for the host to compare with
  `Fact::Launches`. Every limit travels as guest settings on the kernel command line (`settings.rs:72-84`).
- **STOP** is host-only and needs no guest reply; there are no host→guest execute or control verbs. The host-side
  stop order the guest relies on: (1) the coordinator closes the world; (2) the runner sees `closed`, init kills
  the episode cohort with the §3 proof, emits the last `episode`, `done`, `survivors`, drains (`facts.rs:94-106`)
  and powers off; (3) the coordinator waits, bounded by `episode_timeout_s + grace_s + 3 s` (proof) `+ 5 s`
  (control) `+ linger_s` per guest, for that guest's `done` and `survivors` through FACTS; (4) only then the
  independent STOP, whose host readback is the cleanup proof. A guest whose facts do not arrive in (3) is stopped
  anyway and recorded "facts incomplete", never clean; an emergency STOP skips (1)–(3) by design and is recorded
  the same way. For every guest-initiated end the cohort-kill proof precedes exit.
- World guests (live and replay roles) get their own fixed launch role and init path (C7); the agent loop is never
  reused. A world guest emits exactly one `episode` fact, `launch:"world"`, `n:1`, before `done` and `survivors`. `SO_PEERCRED` on both sockets; the control channel keeps one connection per run (runner death is its EOF).

M3 guest-side acceptance (RUST_MIGRATION.md:216-237) → section: per-episode cgroup limits, deadline, kill/reap and
empty-cohort proof before a new episode → 3; `runtime_init.c` controls (seccomp, uid/capability isolation,
userns/ptrace/dmesg restricted) → 1, 5; root-only facts, stdout never certifies cleanup, episode facts from init or
the authenticated runner → 4; three identities, the agent cannot signal/trace/write the runner → 1, 6; only pinned
entrypoints launched at the runner's request, tools as agent → 2; double-fork, setsid, memory/output flood, ignored
timeout, runner death, blocked control → 3, 6; kill/trace/write the runner or forge facts → 6; host emergency
teardown independent of guest replies → 9. Root's rulings on revision 2's open questions, adopted above:
apple/docker without cgroup delegation are a fail-closed unsupported profile, no weaker fallback, x86-64 Linux first
(§3); `command` pins a manifest row, never a command-line digest (§2); headroom is an explicit 128 MiB with the
initial recipes of §3, measured natively, never relaxed; hostile helpers run only under the `hostile` launch (§5).

### 10. RestoreBind: the one bounded host→guest message (C11 snapshots)

§9 says there are no host→guest execute or control verbs. Snapshots (RUST_SNAPSHOTS.md) are the single, bounded
exception, because a template VM is booted with `openswarm.template=1` and **no** `openswarm.agent`, so it has no
identity until it is restored, and a read-only config drive cannot be swapped into an already-restored VM without a
reboot. The ruling: init accepts **exactly one** `RestoreBind` message, and nothing else, ever, from the host.
- Transport: vsock **4003** (`VSOCK_RESTORE_PORT`, reserved; agent edge is 4000, facts 4001, world stdio 4002). Init
  dials the host once in a `template-wait` phase that sits after the facts listener, the `facts`/`launches`/boot
  facts and the manifest fd verification, and before hostname, forwarder, probes, control, `ready` and the runner.
- Frame: the §2 length-prefixed, strictly raw-byte-parsed form; a versioned object (`{"v":1,...}`), unknown or
  duplicate fields, trailing data and oversize all refused; it carries the agent id, the recipe's settings delta, a
  seed and a clock. It is accepted once, only in `template-wait`, and refused (a `log` fact, run ends) at any other
  time — there is no second message and no other verb.
- After it, init performs the VMGenID reseed and emits `Fact::Restored { generation }` (the one proto addition this
  needs, C11's to add under the versioned schema), then proceeds exactly as a normally-booted guest of that identity:
  probes, `ready`, episodes. The agent and world roles are unchanged; `template-wait` is skipped unless
  `openswarm.template=1`.
- This does not weaken §1/§9 for a running guest: `RestoreBind` reaches only root init, only before `ready`, only
  once; no lower uid ever sees it, and the agent still has no host→guest path.
