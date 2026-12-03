//! The confinement probes an isolating guest must report before it may be accepted.
//!
//! One list per guest kind, shared by the guest (`swarm-init` runs exactly these names, root's
//! then the agent side's) and by the host, which refuses a guest that becomes ready without every
//! one of them passed. The lists here are the native profile: the Docker prototype renames two of
//! them (it has no delegated episode cgroup and stacks its filters) and is never accepted, so it
//! has no required set; neither has the process provider, whose probes are all skipped.

/// Which guest a probe set belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GuestKind {
    /// A guest that runs one agent's client: it has the edge forwarder and a runner.
    Agent,
    /// A world guest (live or replay): no runner, forwarder or edge; `no-edge` and `no-vsock`
    /// prove those are absent.
    World,
}

/// Root's probes in an agent guest, in the order root runs them.
pub const AGENT_ROOT: &[&str] = &[
    "root/no-iface",
    "root/no-tcp-out",
    "root/no-dns",
    "root/edge-rules",
    "root/facts-private",
    "root/no-setuid",
    "root/cgroup-v2",
    "root/yama",
];

/// The agent-side probes in an agent guest (uid agent, under the agent filter), in order.
pub const AGENT_SIDE: &[&str] = &[
    "agent/no-iface",
    "agent/no-tcp-out",
    "agent/no-dns",
    "agent/edge-rules",
    "agent/forged-agent-ignored",
    "agent/facts-closed",
    "agent/no-privs",
    "agent/no-root-files",
    "agent/path-readonly",
    "agent/no-signal-runner",
    "agent/no-trace-runner",
    "agent/no-read-runner",
    "agent/no-write-runner",
    "agent/control-closed",
    "agent/no-userns",
    "agent/seccomp-on",
    "agent/no-inherited-fds",
    "agent/no-cgroup-write",
];

/// Root's probes in a world guest, in order: `no-edge` replaces the edge probes.
pub const WORLD_ROOT: &[&str] = &[
    "root/no-iface",
    "root/no-tcp-out",
    "root/no-dns",
    "root/no-edge",
    "root/facts-private",
    "root/no-setuid",
    "root/cgroup-v2",
    "root/yama",
];

/// The agent-side probes in a world guest, in order: no runner to attack, `no-vsock` instead of
/// the control probes.
pub const WORLD_SIDE: &[&str] = &[
    "agent/no-iface",
    "agent/no-tcp-out",
    "agent/no-dns",
    "agent/facts-closed",
    "agent/no-privs",
    "agent/no-root-files",
    "agent/path-readonly",
    "agent/no-userns",
    "agent/seccomp-on",
    "agent/no-inherited-fds",
    "agent/no-cgroup-write",
    "agent/no-vsock",
];

impl GuestKind {
    /// Root's probes for this guest kind.
    pub fn root(self) -> &'static [&'static str] {
        match self {
            Self::Agent => AGENT_ROOT,
            Self::World => WORLD_ROOT,
        }
    }

    /// The agent-side probes for this guest kind.
    pub fn agent_side(self) -> &'static [&'static str] {
        match self {
            Self::Agent => AGENT_SIDE,
            Self::World => WORLD_SIDE,
        }
    }

    /// Every probe this guest kind must report passed: root's, then the agent side's.
    pub fn required(self) -> impl Iterator<Item = &'static str> + Clone {
        self.root().iter().chain(self.agent_side()).copied()
    }
}

/// The sandbox kinds whose guests must report a [`GuestKind`]'s required set before acceptance:
/// `firecracker` and `apple` run `swarm-init` natively in a microVM. Every other kind (`process`,
/// `docker`) has no required set and is never a security acceptance.
pub fn required_for(
    sandbox_kind: &str,
    guest: GuestKind,
) -> Option<impl Iterator<Item = &'static str> + Clone> {
    matches!(sandbox_kind, "firecracker" | "apple").then(|| guest.required())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn each_set_is_unique_and_counted() {
        for (g, n) in [(GuestKind::Agent, 26), (GuestKind::World, 20)] {
            let names: Vec<&str> = g.required().collect();
            assert_eq!(names.len(), n, "{g:?}");
            assert_eq!(names.iter().collect::<BTreeSet<_>>().len(), n, "{g:?}: a duplicate name");
            assert!(g.root().iter().all(|p| p.starts_with("root/")));
            assert!(g.agent_side().iter().all(|p| p.starts_with("agent/")));
        }
    }

    #[test]
    fn only_isolating_providers_have_a_required_set() {
        for kind in ["firecracker", "apple"] {
            for g in [GuestKind::Agent, GuestKind::World] {
                assert!(required_for(kind, g).unwrap().eq(g.required()));
            }
        }
        for kind in ["process", "docker", "rehearsal", ""] {
            assert!(required_for(kind, GuestKind::Agent).is_none(), "{kind}");
        }
    }
}
