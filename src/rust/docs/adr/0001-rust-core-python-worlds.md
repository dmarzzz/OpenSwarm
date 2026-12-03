# 0001. Rust for the trusted core, Python for world logic

Status: accepted (2026-10-13)

## Context
The lab harness is Python end to end. OpenSwarm must be faster and safer, ship as release binaries, and still let
researchers write worlds the way they write lab tasks.

## Decision
- Everything on the trust boundary is Rust: the edge, the gateway, the world server and engine, the providers, the
  guest init and tools. One `openswarm` binary for the host, static musl binaries for the guest.
- World logic is a separate **world program** speaking JSON lines on stdio (SPEC §4.3), with a Python SDK that keeps the
  lab's `Task` API. The engine checks everything it says.

## Consequences
- Untrusted input (agent requests, model streams) is parsed only by memory-safe code with explicit size limits.
- A world program can be moved into its own sandbox without changing the protocol.
- One extra IPC hop per action and view (~tens of µs); measured by `openswarm bench`.
- The engine must stay semantically identical to the lab's; a parity test replays a lab-recorded game.
