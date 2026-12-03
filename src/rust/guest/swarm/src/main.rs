//! `swarm`: the agent's tool inside the guest (SPEC §3.6, `docs/GUEST.md`), and the runner.
//!
//! `swarm rules | view | act '<json>' | say <to> <text> | messages [--since n] | wait <topics>
//! [--timeout s]` is how any command-line agent plays: one HTTP/1.1 request to the edge at
//! `127.0.0.1:4000` (the forwarder `swarm-init` runs; under the `process` provider the loopback
//! port in `OPENSWARM_EDGE`), one compact JSON object on stdout, or a JSON error on stderr with
//! exit status 1. It depends on `openswarm-proto` only and shares `frame.rs` and `seccomp.rs` with
//! `swarm-init` by path. The host runs it only through the `process` provider.
//!
//! ```text
//!   swarm <verb> ──cli::parse──► Edge::from_env ──http (one bounded request)──► 127.0.0.1:4000
//!     ──► Reply::Ok ──► stdout, exit 0  |  Reply::Refused ──► stderr with the status, exit 1
//!   swarm run ──control channel to init──► wait for the world to open ──► per episode: the prompt
//!     from rules and view ──► init starts the pinned client (scripted | nanocodex | command)
//!     ──► init reports the end ──► swarm wait (no model calls) ──► done
//! ```
//!
//! Beyond the tool verbs: `swarm run` (`runner`) is the episode loop as uid runner; it never
//! launches a client itself but asks init over the control channel (`control`), and its stdout is
//! advisory, since root's episode fact is the record. `swarm rehearse` (`rehearsal`) is the host
//! rehearsal loop that only the trusted, explicitly unsandboxed `process` provider invokes; it
//! launches the client itself. `swarm play` (`play`) is the scripted client that plays the view's
//! `stubMove`. `swarm attack` (`attack`) is the hostile client that tries every entry of the
//! attacker table as uid `agent` so the host records each refusal. `prompt` builds the client's
//! prompt from the lab's shape; `out` prints one object within its byte bound; `http` is the
//! bounded client the probes share.
//!
//! Trust and invariants. Everything `swarm` prints is the agent's output and is never parsed as a
//! fact on the host; the runner's stop reason reaches the host through its exit status. A reply is
//! read with bounded buffers, one request per connection, no TLS. Nothing here holds a key or an
//! identity: the edge socket is the identity. The hostile client harms nothing but its own
//! confinement; a fork or an allocation that could run away is done in a child it reaps itself.

mod attack;
mod benchmark;
mod cli;
mod control;
mod edge;
#[path = "../../swarm-init/src/frame.rs"]
mod frame;
mod http;
mod metrics_probe;
pub mod observe;
mod out;
mod play;
mod prompt;
mod rehearsal;
mod rehearsal_sys;
mod runner;
#[path = "../../swarm-init/src/seccomp.rs"]
mod seccomp;
mod sys;

use cli::Cmd;
use edge::{Edge, Reply};
use serde_json::{json, Value};

fn fail(v: &Value) -> i32 {
    out::emit(std::io::stderr().lock(), v);
    1
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match cli::parse(&args) {
        Ok(c) => c,
        Err(e) => std::process::exit(fail(&json!({"error": e}))),
    };
    let code = match cmd {
        Cmd::Help => {
            println!("{}", cli::USAGE);
            0
        }
        Cmd::Version => {
            println!("{}", json!({"swarm": env!("CARGO_PKG_VERSION")}));
            0
        }
        Cmd::Run => runner::run(),
        Cmd::Rehearse => rehearsal::run(),
        Cmd::Attack => attack::run(),
        Cmd::Play(a) => play::run(&a),
        Cmd::Benchmark(a) => benchmark::run(&a),
        cmd => match Edge::from_env() {
            Err(e) => fail(&json!({"error": e})),
            Ok(edge) => match edge.call(&cmd) {
                r @ (Reply::Ok(_) | Reply::Refused(..)) => {
                    // the world answered: this agent has made a world call (`swarm rehearse`
                    // judges a first episode without one)
                    edge.note_called();
                    answered(r)
                }
                Reply::Silent(e) => {
                    fail(&json!({"error": format!("no answer from the world: {e}")}))
                }
            },
        },
    };
    std::process::exit(code);
}

/// Print an answered tool call: the reply on stdout, or the refusal on stderr with exit 1.
fn answered(r: Reply) -> i32 {
    match r {
        Reply::Ok(v) => {
            out::emit(std::io::stdout().lock(), &v);
            0
        }
        Reply::Refused(status, mut v) => {
            if let Some(o) = v.as_object_mut() {
                o.entry("status").or_insert(json!(status));
            }
            fail(&v)
        }
        Reply::Silent(e) => fail(&json!({"error": format!("no answer from the world: {e}")})),
    }
}
