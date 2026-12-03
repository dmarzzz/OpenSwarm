# Security

## Reporting a vulnerability

Do not open a public issue. Report it privately through GitHub's private vulnerability reporting: the repository's
**Security** tab, then **Report a vulnerability**. Include the commit (`openswarm --version`), the sandbox provider and host OS, a
swarm spec and the steps that reproduce it, the boundary you expected to hold and what you observed. Never include
provider keys, tokens or unrelated user data.

## Status

OpenSwarm is a development build. It has not passed a security audit, and the migration gates in
[`src/docs/RUST_MIGRATION.md`](src/docs/RUST_MIGRATION.md) that would turn the design's controls into accepted
evidence are open. [`src/docs/STATUS.md`](src/docs/STATUS.md) says which controls have end-to-end evidence on which
profile. Unit tests and replay parity do not prove microVM isolation; a passed probe shows a guest had no route out
when the probe ran, not that the sandbox is sound.

## The boundary

The intended boundary is one jailed Firecracker microVM per agent on an x86_64 Linux host with KVM, started through a
root registration with separate unix users per service, and a separate guest for untrusted world code. The `apple`
profile is a development sandbox with weaker, documented isolation. `docker` and `process` run only with a recorded
reason and supply no security result. The host assigns identity from the guest's socket; guest headers, model
responses, stdout and submitted files are untrusted; scores come from replay of host-owned input records; the
provider key stays in the gateway process.

The trust zones, what the attacker is assumed able to do, what stops each attempt and what OpenSwarm does not
protect against are in the [threat model](src/docs/concepts/threat-model.md). The fourteen principles and the
controls that implement them are in [`src/rust/docs/SECURITY.md`](src/rust/docs/SECURITY.md) and
[SPEC §5](src/rust/docs/SPEC.md#5-security-model). The legacy Python runtime's control audit is
[`src/docs/SECURITY_GATES.md`](src/docs/SECURITY_GATES.md).
