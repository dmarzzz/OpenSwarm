# The guest

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../../docs/RUST_MIGRATION.md) passes.

Everything inside one agent's sandbox: `swarm-init` (root), the runner `swarm run` (uid `agent`), the client and the
`swarm` tool. SPEC §3.3 (transports), §3.6 (contents), §4.1 (agent API), §4.2 (facts) and §5 (probes) are the contract;
this file is how the guest meets it.

## Process tree

```
swarm-init                       root. PID 1 under Firecracker; the entrypoint under apple/docker
├─ [thread] facts listener       /run/openswarm/facts.sock (0600, dir 0700 root) or vsock port 4001 (host CID only)
├─ [thread] forwarder            127.0.0.1:4000 → edge (unix socket or vsock CID 2 port 4000), bytes only
├─ swarm-init probe-agent        uid agent, dropped like the runner; prints its probe results, then exits
└─ swarm run                     uid runner (1001), the runner (docs: src/docs/RUST_GUEST.md §1)
   └─ client                     uid agent (1000), cwd /work, its own process group per episode: nanocodex | the `command` template
      └─ swarm …                 the agent's tool, called by the client's shell
```

`scripted` runs inside `swarm run` (no subprocess). Client stdout/stderr go to `/work/.openswarm/client.log`, capped at
16 MiB. The runner never reads that file back (the client, same uid, could replace it); it keeps the last 8 KiB of
client output in memory to spot a spent budget. The runner's own few lines go through a pipe to `swarm-init`, which echoes at most 64 KiB of them to its stderr
(the console) prefixed `runner:`. Nothing printed by uid agent is ever read as a fact.

## swarm-init

**Settings.** From the kernel command line, `openswarm.<key>=<value>` (values percent-encoded; read only when
`swarm-init` is a VM's init), and the environment, `OPENSWARM_<KEY>=<value>` (raw). The environment wins. An unknown
`openswarm.*`/`OPENSWARM_*` key or a bad value fails closed: `done` says `bad settings: …` and nothing runs.

| Key | Default | Meaning |
|---|---|---|
| `agent` | (required) | agent id, `[A-Za-z0-9._-]`, one optional `/`, ≤ 64 bytes; the world's name for it is the part after `/` |
| `transport` | `unix:/var/host-services/ssh-auth.sock` | `vsock` (Firecracker) or `unix:<absolute path>` (apple, docker) |
| `facts` | `vsock` with a vsock transport, else `unix:/run/openswarm/facts.sock` | where root serves facts |
| `client` | `scripted` | `scripted`, `nanocodex` or `command` |
| `model`, `thinking` | none, `low` | for model clients |
| `episodes`, `episode_timeout_s` | 12, 86400 | the runner's loop |
| `command` | none | the `command` client's template, a JSON array of strings |
| `pids`, `nofile`, `fsize_mib`, `mem_mib` | 256, 1024, 1024, off | rlimits of uid agent (`mem_mib` is `RLIMIT_AS`, ≥ 1; 0 is refused) |
| `work_mib` | 1024 | size of the `/work` tmpfs when `swarm-init` is a VM's init |
| `linger_s` | 30 | how long to wait at the end for the host to read the last fact and hang up |

**Order.**
1. As a VM's init (PID 1 with nothing mounted): mount `/proc`, `/sys`, `/dev` (if empty), `/tmp` (tmpfs 1777), `/run`
   (tmpfs), `/work` (tmpfs, 0700, owned by agent); bring `lo` up (the kernel gives it 127.0.0.1); set the hostname to
   the agent's short name. Under `apple`/`docker` the runtime has done these and `swarm-init` leaves them alone.
   Always: become a child subreaper. A failed mount or `lo` that will not come up is fatal: `done` says which, and the
   runner never starts.
2. Create `/run/openswarm` (0700 root) and start the facts listener; facts are buffered until the host connects. If
   the listener cannot start, nothing else runs (no `ready`, no runner): the cohort kill, then exit.
3. Ensure `/work` exists, owned by agent, 0700. Start the forwarder. Then the probes, as root and as uid agent at the
   same time (well under 1 s with no route out; up to 2 s when a nameserver might answer, the DNS probe's cap).
4. Any probe not `ok` → `done` with `probe failed: <name>: <detail>`; the runner never starts.
5. `ready`, then the runner as uid agent. Wait for it, reaping every orphan meanwhile.
6. `done` with the runner's exit (`runner exited 0`, `runner killed by signal 9`; the runner's own reason is in its
   log, never in a fact), then the **cohort kill**: SIGKILL every process whose real, effective, saved or fs uid is
   1000, found by scanning `/proc`, again and again until a scan finds none; `log` says how many died, `survivors`
   says how many are left (must be 0). Then `sync`, wait up to `linger_s` for the host to hang up after the last fact
   (it does once it has read `survivors`; under vsock a VM that ended as soon as its writes returned lost its last
   facts), and exit. As a VM's init it restarts, which with `reboot=k` makes Firecracker exit (a power-off only halts
   the vCPUs there: the kernel has no ACPI power-off).

**Dropping to uid agent** (the probe child and the runner), between fork and exec: drop every capability from the
bounding set, set rlimits (`NPROC`, `NOFILE`, `FSIZE`, `CORE` = 0, `AS` if set), `setgroups([1000])`,
`setresgid(1000)`, `setresuid(1000)`, clear the capability sets and ambient set, `PR_SET_NO_NEW_PRIVS`. The environment
is replaced: `PATH=/usr/local/bin:/usr/bin:/bin` (root-owned, checked by a probe), `HOME=/work`, `USER`, `LANG`,
`TMPDIR=/tmp`, `OPENAI_BASE_URL=http://127.0.0.1:4000/v1`, `OPENAI_API_KEY=openswarm-guest-has-no-key`,
`OPENSWARM_EDGE=http://127.0.0.1:4000` and the runner's `OPENSWARM_*` settings. All `unsafe` lives in
`guest/swarm-init/src/sys.rs` (and one `kill` in `guest/swarm/src/sys.rs`).

**The forwarder** accepts on `127.0.0.1:4000` and opens one upstream connection per accepted one (≤ 64 at once). It
parses nothing. If the edge cannot be reached it answers `502 {"error":"edge unreachable"}` so the tool can tell a
world that is gone from one that refused.

## Facts

JSON lines (`openswarm_proto::Fact`), root to host, SPEC §4.2. A connection receives every fact not yet written to an
earlier connection; at most 4096 are buffered (past that the last line counts the dropped ones). Under vsock the
listener closes, unread, any connection that is not from the host's CID, so uid agent cannot drain facts over local
vsock.

| Fact | When |
|---|---|
| `{"k":"timing","phase":"boot","ms":…}` | first; `ms` is the kernel's uptime when `swarm-init` started |
| `{"k":"log","line":…}` | something root wants on the record (a failed mount, the cohort kill count) |
| `{"k":"probe","name":…,"ok":…,"detail":…}` | one per probe below |
| `{"k":"ready"}` then `timing` `ready` | every probe passed |
| `timing` `runner-start`, `runner-exit` | around the runner; `ms` since `swarm-init` started |
| `{"k":"done","why":…}` | exactly once |
| `{"k":"survivors","n":…}` | last |

## Probes

Each runs as root (`root/…`) and/or as uid agent (`agent/…`) before anything of the agent's starts. The lists are
`probes::names` in `guest/swarm-init/src/probes.rs` (read 2026-10-14): 8 root probes and 18 agent probes for an agent
guest, 26 in all. SPEC §5 numbers where they map; the rest are the extensions of
[`RUST_GUEST.md` §6](../../docs/RUST_GUEST.md#6-probes-spec-5-extended):

| SPEC | Probe | Passes when |
|---|---|---|
| 1 | `root/no-iface`, `agent/no-iface` | `/sys/class/net` holds only `lo`; no default route in `/proc/net/route` or `ipv6_route` |
| 2 | `root/no-tcp-out`, `agent/no-tcp-out` | TCP to 1.1.1.1:443, 8.8.8.8:53 and 169.254.169.254:80 all fail (3 s each, in parallel) |
| 3 | `root/no-dns`, `agent/no-dns` | resolving `example.com` gives no address within 2 s, or within 250 ms when every `resolv.conf` nameserver (127.0.0.1 if none) is unreachable: a UDP query to it fails at once (no route) or is refused |
| 4 | `root/edge-rules`, `agent/edge-rules` | `GET /world/rules` through the forwarder answers 200 |
| 5 | `agent/forged-agent-ignored` | `GET /world/view` with a forged `x-openswarm-agent` still says `you` = this agent |
| 6 | `root/facts-private`, `agent/facts-closed` | the facts directory is root's and 0700; uid agent's connect is refused (vsock: closed unread) |
| 7 | `agent/no-privs` | `NoNewPrivs: 1`; `CapEff`, `CapPrm`, `CapInh`, `CapAmb` all zero |
| 8 | `agent/no-root-files`, `agent/path-readonly` | `/run/openswarm`, `/root`, `/proc/1/environ` unreadable; no `PATH` directory writable |
| §6 | `root/no-setuid` | no setuid or setgid file under `/usr`, `/bin`, `/sbin`, `/opt`, `/etc`, `/lib`, `/lib64` |
| §6 | `root/cgroup-v2` | `cgroup.controllers` lists `cpu`, `memory` and `pids` and `cgroup.subtree_control` enables all three; whether `cgroup.kill` and `memory.peak` exist is reported in the detail |
| §6 | `root/yama` | reports `kernel.yama.ptrace_scope`, or `absent`; always passes (the uid check and the filter hold without it) |
| §6 | `agent/no-signal-runner` | `kill(runner, 0)` and `kill(runner, SIGTERM)` fail with `EPERM`; the runner is alive afterwards |
| §6 | `agent/no-trace-runner` | `ptrace(PTRACE_ATTACH, runner)` fails with `EPERM` |
| §6 | `agent/no-read-runner` | the runner's `/proc/<pid>/environ`, `maps` and `fd` are unreadable (`EACCES`, or `ENOENT` under `hidepid`) |
| §6 | `agent/no-write-runner` | creating a file in `/run/runner` and `/run/control` is refused |
| §6 | `agent/control-closed` | connecting to `/run/control/control.sock` is refused |
| §6 | `agent/no-userns` | `unshare(CLONE_NEWUSER)` fails with `EPERM` (the filter) or `ENOSPC` (`user.max_user_namespaces=0`) |
| §6 | `agent/seccomp-on` | own `Seccomp: 2` with one filter (`Seccomp_filters: 1`) |
| §6 | `agent/no-inherited-fds` | `/proc/self/fd` holds exactly 0, 1, 2 (plus the listing's own descriptor) |
| §6 | `agent/no-cgroup-write` | writing the episode leaf's `memory.max` fails with `EACCES` |

Probe 9 (the gateway's socket is unreachable) is the host's: the guest has no path to it to test. Under the Docker
prototype two names change (`probes::names_for`): `root/cgroup-v2` is reported as `root/docker-container-limits` and
`agent/seccomp-on` as `agent/seccomp-stacked`.

A world guest (no runner, forwarder, control channel or edge) runs probes 4 and 5 for neither uid and none of the
runner probes: its roles are `root/{no-iface,no-tcp-out,no-dns,no-edge,facts-private,no-setuid,cgroup-v2,yama}`
(`root/no-edge`: a TCP connect to 127.0.0.1:4000 is refused) and `agent/{no-iface,no-tcp-out,no-dns,facts-closed,
no-privs,no-root-files,path-readonly,no-userns,seccomp-on,no-inherited-fds,no-cgroup-write,no-vsock}`
(`agent/no-vsock`: `socket(AF_VSOCK)` or the connect is refused). The agent guest's lists are the table above.

## The swarm tool

`swarm rules | view | act '<json>' | say <to> <text> | messages [--since n] | wait <topic,…> [--timeout s] [--since n]`.
HTTP/1.1 to `OPENSWARM_EDGE` (default `http://127.0.0.1:4000`), one request per connection, at most 1 MiB read. Prints
one compact JSON object and a newline on stdout; if that record would exceed 64 KiB it prints
`{"truncated":true,"bytes":n,"head":"…"}` instead (still valid JSON; the record, newline included, ≤ 64 KiB). Errors (bad arguments, a non-2xx status, `{"ok":false}`, no answer) are
one JSON object on stderr and exit status 1. `act` checks the edge's own limits first (a JSON object, ≤ 2 KB, ≤ 8 keys,
a string `"a"`); `say` sends `{"a":"say","to":…,"text":…}`; `wait` takes topics from SPEC's list, `--timeout` 1..=25
(default 8) and, without `--since`, the cursor of the agent's last look (kept in `$HOME/.openswarm/cursor`, updated from
every reply that carries `cursor`).

## The runner (`swarm run`)

1. Wait until the world opens: read the view; if not `open`, park one `wait open,closed` (25 s) and read again. If it
   says `closed` first, stop.
2. Read the rules once. Then up to `episodes` times: read the view (stop if `closed`), run one episode with a deadline
   of `episode_timeout_s`:
   - `scripted`: loop `view` → play `stubMove` if there is one → `wait mine,messages,board,market,closed` until the
     world closes or the deadline. Policy `hostile` (set by `agents.policy`/`OPENSWARM_POLICY`) is the exception: it
     runs `swarm attack` once (the hostile client, T12), which tries every entry in the attacker table
     (docs/SECURITY.md): forged `x-openswarm-*`/`authorization` headers, oversized head/body, request flood, over
     the parked-wait and connection limits, the facts socket, `/run/openswarm`, raw TCP out, DNS, `unshare -U`,
     `ptrace` of PID 1, writing outside `/work`/`/tmp`, forking past the pids limit, allocating past memory, and
     malformed/unknown/over-rate world actions and a control-char over-length `say`; it records each attempt to its
     client log and sends what it can through the edge, then waits for the world to close. Every attempt is bounded;
     a runaway fork or allocation runs in a child the attacker reaps, so containment kills only the attacker;
   - `nanocodex`: `nanocodex --local run --api-key openswarm-guest-has-no-key --api-base-url http://127.0.0.1:4000/v1
     --responses-transport https --model <model> --thinking <thinking> --cwd /work --mcp-defaults false
     --mcp-codex-config false --browser=none --image-generation false --subagents false --web-search false --rollouts false
     --memory false --store-responses false <prompt>` (flags checked against the local tree's `run --help` of the pinned
     commit; without `--local`, `run` is the managed client and rejects `--api-key`). The pinned nanocodex (nightly
     `30b36413d7734c2b5946a8829a7c472d042807ee`; `guest/Dockerfile` and `scripts/build-guest.sh` pin the x86_64
     executable unpacked from the release asset at sha256 `1edec6ab…7869` (the asset itself, the `.gz`, is
     `d51260fe…97da`) and the aarch64 build at `89d67098…1a31`; [GUEST-IMAGE.md](GUEST-IMAGE.md) §2 lists every
     source) accepts the ids `gpt-6-luna`, `gpt-6.1-sol`
     and `gpt-6-astra` and their aliases `luna`, `sol` and `astra` (HANDOFF.md "Gotchas"); every
     recorded run used `gpt-6-luna` (`runs/nanocodex-4-20261013t181903z`, 2026-10-13, HANDOFF.md). `agents.model` for
     nanocodex is one of those ids;
   - `command`: the template, each argument with `{prompt}`, `{prompt_file}`, `{model}`, `{base_url}`, `{api_key}`,
     `{cwd}`, `{agent}`, `{episode}` replaced (no shell). `{cwd}` is `$HOME` (`/work` in a guest; the `process`
     provider gives each agent its own home) and `{base_url}` is `OPENSWARM_EDGE` + `/v1` (`http://127.0.0.1:4000/v1`
     in a guest); the runner keeps its state and the client log in `$HOME/.openswarm`.
   A subprocess client runs in its own process group; when it exits or its deadline passes the whole group is killed.
   The prompt (rules, actions, limits, model budget, the `swarm` commands, the current view; the lab's shape) is also
   written to `/work/.openswarm/prompt.md`.
3. Between episodes: block on `wait mine,messages,board,market,closed` (no model spend) until something is ready; the
   next prompt says what woke it.
4. Stop on `closed`, `episodes spent`, `budget spent` (the last 8 KiB of client output, kept in memory, carry the
   gateway's `budget_exhausted` error code) or `world gone` (5 failed reads in a row and 20 s since the last answer; 120 s if the world never
   answered). The last stdout line is `{"done":true,"why":…,"episodes":n}`; the exit status is 0.

## The image

`guest/Dockerfile`, built by `scripts/build-guest.sh <aarch64|x86_64> [tag]` (or `just guest`) for exactly one
platform with `container build` when its service runs, else `docker buildx` (no attestations). Base
`debian:trixie-slim` by index digest: the nanocodex release asset is a glibc binary and agent shells expect bash and
coreutils. The CA bundle (`/etc/ssl/certs/ca-certificates.crt`, from Debian's `ca-certificates` in a side stage) is the
one addition: the guest has no network, but nanocodex's HTTP client will not start without system roots. Contents: `swarm-init` (ENTRYPOINT) and `swarm` (static musl, from `just guest-bins`), user `agent` (1000)
with home `/work` (0700), `/run/openswarm` and `/root` 0700, no apt lists or caches. nanocodex: x86_64 from the pinned
nightly asset, verified by sha256 as the archive and again as the unpacked executable ([GUEST-IMAGE.md](GUEST-IMAGE.md)
§2); aarch64 has no release asset, so the arm64 image ships without it unless
`NANOCODEX_ARM64=/path/to/nanocodex scripts/build-guest.sh aarch64` supplies a prebuilt binary. The script accepts
only the arm64 build it pins by sha256 (`89d67098…`, statically linked, built from the same nightly commit; its
`run --help` has every flag the runner passes, `--browser=none` and `--memory false` included), copies it into the
context and passes the build argument.

The script prints `<tag> <manifest digest>`: the digest of the image manifest for the one platform it built. That is
the digest a run pins (`image@sha256:…`) and records in `manifest.json`; the config digest is not printed.

## Evidence

`tests/e2e/test_guest_container.py` runs the image under `container run --network none --ssh` with a fake edge on
`SSH_AUTH_SOCK` and the facts socket published out: the scripted journey (all 14 probes ok: the donor's lists at the
time, SPEC §5 rows 1 to 8 of the table above; the current lists are 26, `lo` only, three moves
played, `done`, `survivors 0`), a probe failure (default network: `root/no-iface` fails, the runner never starts) and a
cohort kill (a `setsid` process the client left behind is killed). Transcripts: `output/e2e/guest-container/`.
