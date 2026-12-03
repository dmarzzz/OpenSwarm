//! openswarm-lifecycle: the bounded local lifecycle protocol between a root-registered helper and
//! the unprivileged services that ask it to start and stop VMs (`src/docs/RUST_LIFECYCLE.md`,
//! `RUST_LIFECYCLE_IMPLEMENTATION.md`, `RUST_SNAPSHOTS.md`).
//!
//! On the native profile only root may launch a Firecracker guest. Root registers a run once (a
//! frozen [`config`] naming recipes, paths and role UIDs), then a root daemon ([`daemon`], the
//! `openswarm-lifecycle-helper` binary) serves [`protocol`] requests from the registered
//! unprivileged peers; the coordinator reaches it through [`client::Client`], and the orchestrator
//! sees it as [`provider::RemoteProvider`], an [`openswarm_sandbox::Provider`] whose sandboxes live
//! in the helper. The crate calls `openswarm-sandbox` for the Firecracker mechanism,
//! `openswarm-admission` for the plan and the readback checks, `openswarm-bundle` for a custom
//! world's drive and `openswarm-proto` for facts; the Witness (`openswarm-witness`) reads the
//! receipts [`store`] mirrors for it.
//!
//! ```text
//!   coordinator ──Request {DESCRIBE | START | STATUS | FACTS | STOP}──► frame (bounded, 2 s)
//!     ──► daemon: peer UID, registered identity, admission plan ──► jailer, cgroup, readback
//!     ──► Response (durable, bound to the request)        receipts ──► store (root-only, mirrored)
//! ```
//!
//! [`protocol::Request`] carries only registered identities ([`protocol::Command`]: a recipe
//! digest, a request id, a handle, a cursor); [`protocol::Response`] and [`protocol::Reply`] are
//! the answers. [`frame`] is the length-prefixed framing with [`frame::FRAME_DEADLINE`];
//! [`ownership`] the durable records that name every resource a VM holds, and the sweeper that
//! reclaims by record; [`templates`] the root-listed snapshot templates and the warm pool;
//! [`store`] the immutable root history mirrored to the Witness.
//!
//! Trust and invariants. The wire contract cannot carry a host path, a command or a mutable VM
//! setting: filesystem authority enters only from the root registration, and parsing a valid
//! request grants nothing by itself. Peer authentication happens before a frame is read; a request
//! is at most [`protocol::MAX_REQUEST`] bytes and a response [`protocol::MAX_RESPONSE`], validated
//! structurally (named objects only, duplicate keys refused) before typed decoding. An ownership
//! record is written (temp, fsync, rename, directory fsync) before a VM is dispatched and removed
//! only after its stop read back complete; nothing is found by globbing, pid or UID, and a resource
//! no record names is foreign and never touched. Templates exist only because the frozen
//! configuration lists them; no request creates, names or selects one. The helper is never
//! installed setuid.

pub mod config;
pub mod frame;
mod fs;
mod json;
pub mod protocol;

pub mod ownership;
mod server;
pub mod store;
pub mod templates;

pub mod daemon;
mod native;
pub mod sampling;
pub mod startup;

pub mod client;

pub mod provider;
