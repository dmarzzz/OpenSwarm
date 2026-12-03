# Security policy (Rust workspace)

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616), edited to
> point at the canonical pages. The policy for this repository is the root [SECURITY.md](../../SECURITY.md);
> the threat model is [`src/docs/concepts/threat-model.md`](../docs/concepts/threat-model.md); what is proven
> and what is open is [`src/docs/STATUS.md`](../docs/STATUS.md).

## Status

OpenSwarm is a development build with no release and no audit. A control listed in `docs/SPEC.md` §5 is a
requirement until its probe or journey is recorded as evidence in [`STATUS.md`](../docs/STATUS.md). Do not run it
on a host whose compromise would matter, and do not give the gateway a provider key without a spending limit at
the provider.

## Scope

In scope: anything that lets code inside a guest do what [`docs/SECURITY.md`](docs/SECURITY.md) says it cannot.

- escape from a guest to the host, or from one guest into another;
- any network path out of a guest other than its one edge socket;
- acting, spending or reading as another agent (identity is the socket, SPEC §3.2);
- reading or using the provider key, or evading a per-agent request or token limit;
- getting a self-report accepted as a fact, or a score that does not match the replay of the input log;
- a process that survives the end of a run;
- a weaker sandbox running without a declared `sandbox.reason`.

Out of scope: denial of service by the operator against their own host, the `process` provider (it has no
isolation by design and is refused without a reason), and findings that require a malicious operator with host
access.

## Known limits

- The `docker` provider shares the host kernel. It is a declared prototyping path, not a security boundary.
- The `apple` provider depends on Apple's `container` runtime and Virtualization.framework; its isolation is
  theirs, its guest root filesystem is writable by the guest's root, and the Mac host has no jailer or seccomp
  equivalent.
- One host per run. Cross-host identity and transport are design work.
- There are no release binaries, so nothing is signed or attested yet.

## Reporting a vulnerability

Follow the root [SECURITY.md](../../SECURITY.md): no public issue; the repository's private advisory channel when
enabled, else the owner directly. Include the commit (`openswarm --version`), the provider and host OS, a swarm spec
and the steps that reproduce it, and what you expected the boundary to stop. Never include provider keys or tokens.
