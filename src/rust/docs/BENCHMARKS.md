> Imported T12 donor document at `534b4011`. Measurements below are historical
> donor results, not measurements or native admission of the canonical build.
> The [migration gates](../../docs/RUST_MIGRATION.md) govern current status.

# Benchmarks

`openswarm bench` measures the SPEC §6 targets on this machine and writes one JSON file, `bench.json`, the file
an optimiser tunes against. Code: `bin/openswarm/src/bench.rs`.

```sh
openswarm bench                          # full: about a minute on an M1 Max; writes ./bench.json
openswarm bench --quick --out b.json     # shorter windows: under 2 minutes (about 30 s here)
openswarm bench --only edge,gateway      # some measurements only: edge, world, python, gateway, apple, firecracker, image
openswarm bench --image openswarm-guest:bench   # the guest image for the apple run (default openswarm-guest:dev,
                                                # or OPENSWARM_GUEST_IMAGE)
just bench --quick                       # the same, built in release
jq .edge_act_rtt_us_p50 bench.json
```

Every measurement starts the real host processes from this same binary (`openswarm world`, `edge`, `gateway`, `run`)
in a scratch directory `/tmp/osb-<pid>-*`, and stops (SIGTERM, then SIGKILL after 15 s) and deletes all of it when it
ends. The apple run tears its own containers down; any of its containers still listed afterwards are removed with
`container rm --force` and named in `detail.apple_leftover_containers`. Progress goes to stderr.

## `bench.json`

Top level, one number per field (rounded to 0.01), `null` when not measured:

| Field | Unit | Better | SPEC §6 target | What and how |
|---|---|---|---|---|
| `edge_act_rtt_us_p50`, `edge_act_rtt_us_p99` | µs | lower | ≤ 2 ms / ≤ 10 ms | `POST /world/act` round trip through the real edge to the world server with the native echo world. 8 agents, each its own kept-alive loopback TCP connection to its own edge listener (as the `process` provider gives them), no identity headers (the listener is the agent). Each agent acts, waits for the reply, then pauses 10 ms (about 800 acts/s in all). Request written → whole reply read. Warm-up 1 s (quick 0.5 s) not counted, then 10 s (quick 3 s). Edge limits raised to 100 000 rps so the bucket never holds |
| `world_actions_per_s` | actions/s | higher | ≥ 5 000 | Sustained closed loop against `openswarm world --native echo`: 200 agents, each one kept-alive unix connection straight to the world socket with valid edge tags, acting as fast as replies come. Accepted acts (200 and `"ok":true`) completed in the window ÷ window. Warm-up 2 s (quick 1 s), window 10 s (quick 3 s) |
| `world_actions_per_s_python` | actions/s | higher | | The same against the Python echo world program, started as `openswarm run` starts a built-in world (`uv run … python -m openswarm.host echo` in a checkout, `openswarm-world echo` when installed; `detail.world_python_via`) |
| `gateway_added_latency_us_p50`, `gateway_added_latency_us_p99` | µs | lower | p50 ≤ 1 ms (streamed) | A fake OpenAI upstream on loopback answers every `POST /v1/responses` with a chunked SSE stream of 22 events, each its own write. The same request, on one kept-alive connection each, goes straight to the upstream (TCP) and through `openswarm gateway` (`mode = "upstream"`, its unix socket, tagged as the edge would). Time: request written → last byte of the stream. Added = quantile via the gateway − the same quantile direct. 100 warm-up calls per path (quick 50), then 2 000 (quick 300), interleaved in blocks of 100. The raw quantiles are in `detail.gateway` |
| `apple_cold_start_ms_p50`, `apple_cold_start_ms_max` | ms | lower | all 8 guests ready ≤ 6 s | A real `openswarm run` of a generated spec: echo world, 8 scripted agents, `sandbox.kind = "apple"`, 1 CPU and 512 MiB each, `start_parallel = 8`, a 10 s game (quick 5 s). The host `ready` timing of each agent from `timings.jsonl` (the provider's start call begins → the guest's `ready` fact). The max is the time to all 8 ready |
| `apple_container_run_ms_p50` | ms | lower | | The host `start` timing: the `container run --detach` CLI call, per guest |
| `apple_guest_boot_to_ready_ms_p50` | ms | lower | | Guest timings: kernel start → `swarm-init` (`boot`) plus `swarm-init` → every probe passed (`ready`). The two parts are in `detail.apple` (`guestKernelToInitMsP50`, `guestInitToReadyMsP50`) |
| `host_rss_mb_per_guest` | MiB | lower | ≤ 120 MB per idle guest | Sampled once during the same apple run, 2 s after every guest was ready (the scripted agents are pinging the echo world). Counted, per guest: the RSS of its `com.apple.Virtualization.VirtualMachine` XPC process (matched to the container by `lsof`: it holds that container's `kernel.bin`, `initfs.ext4`, `rootfs.ext4`) plus the RSS of its `container-runtime-linux` process (matched by its `--root`). Shared daemons (`container-apiserver`, the vmnet and image plugins, `containermanagerd`) are not counted. Sum ÷ guests. The VM process's RSS includes the guest RAM the guest has touched. Split in `detail.host_rss` |
| `firecracker_boot_ms_p50` | ms | lower | ≤ 1 s per guest | The p50 of each VM's host start → ready. The firecracker provider needs root and is test-only in v0.1 (SPEC §3.1), so this unprivileged `bench` cannot boot a jailed VM itself; the provider's own root-run journey does and writes each VM's `host_start_to_ready_ms`, which `bench` reads here (the newest `output/e2e/sandbox-firecracker/*/evidence.json`, or `OPENSWARM_FC_EVIDENCE_DIR`). Off Linux or with no `/dev/kvm`: skipped. On a KVM host with no such evidence yet: skipped, naming the provider journey to run. `detail.firecracker` has every VM's timing and its source |
| `guest_image_mb` | MB (10⁶ bytes) | lower | | The size of the guest image's variant for this architecture in Apple `container`'s store (`container image inspect`, what `container image ls` shows as FULL SIZE). macOS only |

The rest of the file:

| Key | What |
|---|---|
| `units` | `{field: {"unit": …, "better": "lower" \| "higher"}}` for every field above |
| `skipped` | `{field: reason}` for every `null`: not available here (not macOS, no `container` 1.5.x, its service not running, the image absent, not Linux), `not selected (--only)`, or `failed: <error>` |
| `detail` | sample counts, the raw quantiles behind the derived numbers, the plan (agents, windows, calls), the apple run's exit and per-guest timings, the image measured, `wallS` |
| `machine` | `os`, `arch`, `cores`, `cpu`, `model`, `memoryGiB`, `osVersion`, `containerCli` (macOS) or `kernel` (Linux). No hostname |
| `quick` | whether `--quick` was given |
| `openswarm` | `{version, commit}` of the binary |
| `atMs` | when the file was written, Unix ms |

An apple measurement is skipped, not failed, when the provider is unavailable: not macOS, no `container` CLI 1.5.x,
the service not running, or the image not in the store. A run that fails (a probe, a guest that is never ready) makes
the apple fields `null` with `failed: …` and the run's last stderr lines.

## Measured here

2026-10-13, a MacBook Pro `MacBookPro18,2`, Apple M1 Max (10 cores: 8 performance, 2 efficiency), 32 GiB, macOS 27.0
(26A428), `container` CLI 1.5.0. The Mac was shared with other agents' builds and runs, so the tails are pessimistic.
Commit: the T12 branch (`t/T12-hostile-bench`). Guest image `openswarm-guest:dev`, rebuilt from this tree with
`just guest` (no nanocodex, so 31.1 MB); its guest takes the `OPENSWARM_POLICY` setting and the apple run exits 0.

| Field | Full (55 s) | Quick (26 s) | Target |
|---|---|---|---|
| `edge_act_rtt_us_p50` | 1 120 | 947 | ≤ 2 000 |
| `edge_act_rtt_us_p99` | 7 049 | 5 973 | ≤ 10 000 |
| `world_actions_per_s` | 5 891 | 6 009 | ≥ 5 000 |
| `world_actions_per_s_python` | 12 568 | 12 284 | |
| `gateway_added_latency_us_p50` | 106 | 69 | ≤ 1 000 |
| `gateway_added_latency_us_p99` | 136 | 105 | |
| `apple_cold_start_ms_p50` | 6 722 | 6 839 | |
| `apple_cold_start_ms_max` (all 8 ready) | 6 992 | 7 084 | ≤ 6 000 |
| `apple_container_run_ms_p50` | 6 487 | 6 614 | |
| `apple_guest_boot_to_ready_ms_p50` | 3 923 | 4 005 | |
| `firecracker_boot_ms_p50` | skipped: not Linux | skipped | ≤ 1 000 |
| `guest_image_mb` | 31.1 | 31.1 | |
| `host_rss_mb_per_guest` | 393 | 355 | ≤ 120 |

Notes on these numbers:
- **Apple cold start** misses the target: about 7 s to all 8 ready. Nearly all of it is the `container run` call
  (6.5 s p50 of 6.7 s); after it returns, the guest is ready about 0.2 s later. Inside the guest, the kernel → `swarm-init`
  part is 3.7 s p50 and `swarm-init` → every probe passed is 0.26 s, so the guest's own work is small and the cost is VM
  and container creation and kernel boot under 8 parallel starts.
- **Host memory** misses the target: about 355 MiB is the VM process (it maps the touched part of the 512 MiB guest's
  RAM), 37 MiB the `container-runtime-linux` helper.
- **World throughput**: the Python echo world program is about twice as fast as the native echo world in the same
  server (12.5k vs 5.9k actions/s, repeated runs agree). The likely cause is batching: a world program's round trip lets
  more inputs queue per sequencer step. Worth a look; the native number is the SPEC one and passes.
- **Edge p99** is at the target; p50 is half the budget. The edge round trip is driven by `bench`'s own kept-alive TCP
  client, one connection per agent as the `process` provider gives them, not by the `scripted` guest client; the number
  is the same edge + world round trip either way. Driving `swarm` itself would add the client's own overhead, not the
  edge's.
- `openswarm-guest:dev` with nanocodex is 68.1 MB; the image without it (what `just guest` builds here, and what
  `guest_image_mb` measured) is 31.1 MB.

## Firecracker (from the provider's root-run journey)

`bench` reads the firecracker boot timing from the provider journey's evidence (above). The numbers below are from
T11's review on a DigitalOcean c-8 box (8 dedicated vCPUs, KVM), 8 guests of 512 MiB; re-run the journey on the next
KVM box and `bench --only firecracker` will pick up the new `host_start_to_ready_ms`:

```sh
# as root on a KVM host, with OPENSWARM_FC_KERNEL, OPENSWARM_FC_DRIVES and the guest drive built (docs/SANDBOXES.md):
sudo -E cargo nextest run -p openswarm-sandbox --run-ignored only firecracker
openswarm bench --only firecracker        # reads the newest output/e2e/sandbox-firecracker/*/evidence.json
```

| Measure | Value |
|---|---|
| kernel boot → `swarm-init` | 160–240 ms |
| host start → ready, per guest | 2.43–2.47 s (8 VMs ready in 2.56 s wall) |
| cgroup memory peak per guest | 51–52 MiB |
| Firecracker process RSS per guest | 53 MiB |

About 2 s of host start → ready was the guest's `no-dns` probe waiting out a DNS lookup; T11 shortened it (the probe now
ends at once when every nameserver is unreachable, ≤ 250 ms), so once the journey is re-run on a KVM box start → ready
should drop toward the ≤ 1 s target. `firecracker_boot_ms_p50` stays `null` until that evidence exists.
