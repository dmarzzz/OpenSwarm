# Engine and world transport boundary

The deterministic reducer, native `EchoWorld`, `World` trait, world values and
replay comparison remain in `src/rust/crates/openswarm-engine`. The child-process
adapter is in `src/rust/crates/openswarm-world-transport`. Dependencies point
from the transport to the engine; the engine has no normal or development
dependency on the transport, world service, witness or CLI.

The transport owns `ProgramWorld`, `ProgramOptions`, protocol validation,
subprocess stdio, reader/writer threads, call deadlines and child termination.
Its implementation and error behavior are preserved by this extraction. The
world service, record replay and CLI select that adapter explicitly. Transport
tests and the Python market parity test live in the transport crate; the native
echo parity fixture and reducer tests remain with the engine. The market fixture
remains at `src/rust/tests/fixtures/lab-market-8/`.

The engine source owns no clock, filesystem, network, process or thread creation.
It receives logical time through its public methods. Its in-memory recorder uses
`Arc<Mutex<_>>`; its `World` implementation and ordered event sinks are supplied
by the caller. Rust's trait system does not make these callbacks pure: callers
must supply deterministic world behavior for replay and keep adapter I/O outside
the reducer. This extraction creates a dependency boundary, not a new sandbox or
a claim that host child processes isolate untrusted worlds.

The dependency audit still finds `openswarm_proto::tag::read_secret`, a
filesystem helper in the existing protocol crate. Engine code does not call it,
but the shared crate makes that capability available transitively. Separating
protocol values from host secret loading is a later boundary refinement; this
change does not claim a transitively I/O-free or `no_std` dependency graph.

The focused verification commands, run from `src/rust/` with build output outside
`src/` and `OPENSWARM_PYTHON` selecting Python 3.11 or newer, are:

```sh
cargo test --locked -p openswarm-engine -p openswarm-world-transport
cargo check --locked --workspace --all-targets
cargo tree --locked -p openswarm-engine --edges normal,build,dev
```

The engine graph must contain only the engine's existing protocol, serialization
and value-helper dependencies. Review dependency and source changes for new
ambient I/O; a name-search assertion is not a behavioral purity proof. M4 still
owns broader world compatibility and guest isolation. Independent lifecycle
cleanup, bounded owned tasks and typed trust-boundary errors remain separate
migration work; none is silently changed by this move.
