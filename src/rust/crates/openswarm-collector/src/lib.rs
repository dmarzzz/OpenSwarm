//! openswarm-collector: the collector of the live API `openswarm.events/1`
//! (`src/docs/specs/LIVE_API.md`), the one reader of a run's raw records.
//!
//! `openswarm collector` follows one run directory while the run plays and builds the stream the
//! provider (`openswarm-provider`) serves. It reads the record files the host processes write and
//! writes only under `<run>/live/`; the producers never wait on it. The crate depends on
//! `openswarm-json` for strict parsing and on nothing else in the workspace.
//!
//! ```text
//!   inputs, events, facts, access, spend, stats, timings, manifest ──source::Tail (poll 20 ms)──►
//!     merge (one stream by source time) ──► normalize, plan ──► clock checks ──► phase
//!     ──► fold (the hot kinds) ──► pipeline (numbered seq) ──► live/stream.jsonl, cursor.json
//!     ──reduce──► live/snapshot.json, row.json          calls/ and perf/ projected beside them
//! ```
//!
//! [`run`] drives a [`Collector`] to its [`End`] and reports what [`Ran`]. The stages: [`merge`]
//! orders every record line by source time, [`normalize`] and [`plan`] turn lines into events,
//! [`clock`] checks guest clocks, [`phase`] derives `run.phase`, [`fold`] collapses the kinds that
//! run hot, [`pipeline`] numbers the stream and serializes its whole state so a restart continues
//! with the same `seq` and tail offsets, [`reduce`] is the snapshot as a pure function of the
//! events, and [`collector`] writes the outputs. [`calls`] and [`perf`] project the call bodies and
//! the performance samples the provider serves without reading them itself, and [`world_state`]
//! the world state record (`/state?at=n`).
//!
//! Boundaries. The collector opens only the record files named in [`source`] (the world state
//! record among them, which [`world_state`] also projects), `bodies.jsonl` ([`calls`]), the files
//! [`perf::READS`] names and the `matrix-*.json` beside the run, plus its
//! own `live/` directory; every record is opened read-only with `O_NOFOLLOW`, so a planted symlink
//! is refused. It never opens the world's observer socket, never writes a producer's file, and
//! holds no lock or channel a producer could wait on. Files are followed by polling every
//! [`collector::POLL`] ([`source::Tail`]): the `notify` crate is not in the workspace, and at 20 ms
//! the cost is one `read` per file per tick. A line is at most [`source::MAX_LINE`] bytes. The
//! `rid` is the plan's, a ULID the orchestrator minted when it planned the run; a run recorded
//! before that gets `imp-<digest>` once its manifest exists, else keeps its directory's name
//! ([`plan::rid_of`]). The run directory's name is the row's `name` either way. The sealed bundle
//! (the run as one file with a manifest of digests) is a later lane that builds on
//! `live/stream.jsonl` and the raw records ([`bundle`]); its `provenance.json`, what the run ran
//! on, is [`provenance`].

pub mod bundle;
pub mod calls;
pub mod clock;
pub mod collector;
pub mod event;
pub mod fold;
pub mod follow;
pub mod merge;
pub mod normalize;
pub mod perf;
pub mod phase;
pub mod pipeline;
pub mod plan;
pub mod provenance;
pub mod reduce;
pub mod screen;
pub mod source;
pub mod tar;
pub mod world_state;

pub use collector::{finish, run, Archive, Collector, End, Error, Ran};
