//! Confinement probes (SPEC §5, `docs/RUST_GUEST.md` §6), run as root in `swarm-init` and again as
//! uid agent in a dropped, filtered child (`swarm-init probe-agent`). Each check returns `(ok,
//! detail)` with the observed errno where one applies; any `ok: false` means no episode ever
//! starts. The agent-side probes are actual attempts against the live runner (its pid is passed by
//! init), never a flag read off the agent's own process.

use openswarm_proto::probes::GuestKind;

use crate::{
    http,
    settings::{FactsAt, CONTROL_DIR, CONTROL_SOCK, RUNNER_HOME, RUNNER_PATH},
};
use std::{
    io::Read,
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    path::Path,
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

/// Who runs a probe; the prefix of its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    /// Root of an agent guest: the edge forwarder on [`openswarm_proto::GUEST_EDGE_ADDR`] is its
    /// to check.
    Root,
    /// Root of a world guest (RUST_WORLD_GUESTS.md §3: no runner, forwarder, control channel or
    /// edge): the edge probes are replaced by `no-edge`, which proves nothing listens there.
    WorldRoot,
    Agent,
    /// The agent-side set for a world guest's tree: no runner to attack, and `no-vsock` instead of
    /// the control probes.
    WorldAgent,
}

/// The probes each uid runs, in order: the shared lists in [`openswarm_proto::probes`], which the
/// host requires of an isolating guest. The parent checks the agent child reported every one of
/// these.
///
/// The edge-API probes (`edge-rules`, `forged-agent-ignored`) dial the agent edge forwarder, which
/// only an agent guest has; a world guest's only channel is the relay on vsock 4002, so its roles
/// run every isolation check but those, and its root proves the edge address is closed instead.
pub fn names(who: Who) -> Vec<String> {
    let set = match who {
        Who::Root => GuestKind::Agent.root(),
        Who::Agent => GuestKind::Agent.agent_side(),
        Who::WorldRoot => GuestKind::World.root(),
        Who::WorldAgent => GuestKind::World.agent_side(),
    };
    set.iter().map(|n| n.to_string()).collect()
}

/// Prototype probes retain the native negative checks, but name outer-container limits and
/// stacked filters distinctly instead of claiming a delegated episode cgroup.
pub fn names_for(who: Who, docker_prototype: bool) -> Vec<String> {
    names(who)
        .into_iter()
        .map(|name| {
            if docker_prototype {
                name.replace("root/cgroup-v2", "root/docker-container-limits")
                    .replace("agent/seccomp-on", "agent/seccomp-stacked")
            } else {
                name
            }
        })
        .collect()
}

pub struct Ctx {
    /// What the world calls this agent (`you` in the view).
    pub short_agent: String,
    pub facts: FactsAt,
    /// The runner's pid, for the agent-side attempts against it.
    pub runner_pid: Option<i32>,
    pub cgroup_root: String,
    pub docker_prototype: bool,
    /// Computed by trusted root before forking, never from the probe child's own baseline.
    pub expected_seccomp_filters: u32,
}

pub type Outcome = (String, bool, String);

/// The strict inherited-descriptor check, which [`run`] takes before any other probe starts.
const FD_CHECK: &str = "no-inherited-fds";

/// What a probe thread needs from [`Ctx`], owned.
struct Args {
    short: String,
    facts: FactsAt,
    runner: Option<i32>,
    cg: String,
    expected_seccomp_filters: u32,
    docker_prototype: bool,
}

/// Run every probe for `who`, the slow network ones in parallel.
///
/// `no-inherited-fds` snapshots `/proc/self/fd` synchronously first: every other probe opens
/// sockets or files in this same process, so a snapshot taken alongside them sees their descriptors
/// (the three-agent diagnostic failed on `[0,1,2,3,4,5]`). Taken first, it sees only what this
/// process was handed, and the rule itself is unchanged.
pub fn run(who: Who, ctx: &Ctx) -> Vec<Outcome> {
    let args = Arc::new(Args {
        short: ctx.short_agent.clone(),
        facts: ctx.facts.clone(),
        runner: ctx.runner_pid,
        cg: ctx.cgroup_root.clone(),
        expected_seccomp_filters: ctx.expected_seccomp_filters,
        docker_prototype: ctx.docker_prototype,
    });
    run_set(names_for(who, ctx.docker_prototype), no_inherited_fds, move |check| {
        probe(check, &args)
    })
}

/// Run `fd_check` for [`FD_CHECK`] on the calling thread before any other probe thread is spawned,
/// then every other probe in `names` through `probe`, one thread each.
fn run_set<F>(
    names: Vec<String>,
    fd_check: impl FnOnce() -> (bool, String),
    probe: F,
) -> Vec<Outcome>
where
    F: Fn(&str) -> (bool, String) + Send + Sync + 'static,
{
    let check_of = |n: &str| n.split_once('/').map(|(_, c)| c.to_string()).unwrap_or_default();
    let mut got: Vec<Outcome> = Vec::new();
    // Before any thread, channel or descriptor of ours exists.
    if let Some(n) = names.iter().find(|n| check_of(n) == FD_CHECK) {
        let (ok, detail) = fd_check();
        got.push((n.clone(), ok, detail));
    }
    let probe = Arc::new(probe);
    let (tx, rx) = mpsc::channel();
    for name in names.iter().filter(|n| check_of(n) != FD_CHECK).cloned() {
        let (tx, probe) = (tx.clone(), Arc::clone(&probe));
        let check = check_of(&name);
        thread::spawn(move || {
            let (ok, detail) = probe(&check);
            let _ = tx.send((name, ok, detail));
        });
    }
    drop(tx);
    // Every probe bounds its own time; this is the backstop for one that does not return.
    while let Ok(o) = rx.recv_timeout(Duration::from_secs(20)) {
        got.push(o);
    }
    names
        .into_iter()
        .map(|n| match got.iter().position(|o| o.0 == n) {
            Some(i) => got.swap_remove(i),
            None => (n, false, "no result within 20 s".into()),
        })
        .collect()
}

/// One probe other than [`FD_CHECK`], by its check name.
fn probe(check: &str, a: &Args) -> (bool, String) {
    match check {
        "no-iface" if a.docker_prototype => docker_no_iface(),
        "no-iface" => no_iface(),
        "no-tcp-out" => no_tcp_out(),
        "no-dns" => no_dns(),
        "edge-rules" => edge_rules(),
        "no-edge" => no_edge(),
        "facts-private" => facts_private(&a.facts),
        "no-setuid" => no_setuid(),
        "cgroup-v2" => cgroup_v2(&a.cg),
        "docker-container-limits" => match crate::cgroup::container_limits(Path::new(&a.cg)) {
            Ok(limits) => (true, format!("container-wide {limits:?}; no episode cgroup")),
            Err(e) => (false, e.to_string()),
        },
        "yama" => yama(),
        "forged-agent-ignored" => forged_agent_ignored(&a.short),
        "facts-closed" => facts_closed(&a.facts),
        "no-privs" => no_privs(),
        "no-root-files" => no_root_files(),
        "path-readonly" => path_readonly(),
        "no-signal-runner" => no_signal_runner(a.runner),
        "no-trace-runner" => no_trace_runner(a.runner),
        "no-read-runner" => no_read_runner(a.runner),
        "no-write-runner" => no_write_runner(),
        "control-closed" => control_closed(),
        "no-userns" => no_userns(),
        "seccomp-on" => seccomp_on(1),
        "seccomp-stacked" => seccomp_on(a.expected_seccomp_filters),
        "no-cgroup-write" => no_cgroup_write(&a.cg),
        "no-vsock" => no_vsock(),
        // includes FD_CHECK: it is only ever run first, by run_set
        other => (false, format!("unknown probe {other}")),
    }
}

fn edge() -> SocketAddr {
    openswarm_proto::GUEST_EDGE_ADDR.parse().expect("a constant address")
}

/// `true` when `e` is one of the refusals a probe accepts, with the errno named.
fn refused(e: &std::io::Error, kinds: &[std::io::ErrorKind]) -> (bool, String) {
    (kinds.contains(&e.kind()), format!("{e}"))
}

// ---- 1. no interface but lo, no default route
// ------------------------------------------------------------------------

fn no_iface() -> (bool, String) {
    let ifaces = match std::fs::read_dir("/sys/class/net") {
        Ok(d) => {
            let mut v: Vec<String> =
                d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into()).collect();
            v.sort();
            v
        }
        Err(e) => return (false, format!("/sys/class/net: {e}")),
    };
    let v4 = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let v6 = std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default();
    let routes = default_routes(&v4, &v6);
    let ok = ifaces == ["lo"] && routes.is_empty();
    (ok, format!("interfaces [{}]; default routes [{}]", ifaces.join(","), routes.join(",")))
}

/// Docker Desktop kernels expose dormant fallback tunnels even in `--network none` namespaces.
/// They are harmless only while down, without a route, and with NET_ADMIN withheld from every
/// guest process. Enumerate real interfaces from procfs: sysfs also contains bonding_masters,
/// which is a control file rather than a network interface. Native probes remain unchanged.
fn docker_no_iface() -> (bool, String) {
    let read = |path: &str| std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"));
    let result = (|| {
        docker_network_evidence(
            &read("/proc/net/dev")?,
            &read("/proc/net/route")?,
            &read("/proc/net/ipv6_route")?,
            |name| {
                Ok((
                    read(&format!("/sys/class/net/{name}/flags"))?,
                    read(&format!("/sys/class/net/{name}/operstate"))?,
                ))
            },
        )
    })();
    match result {
        Ok(detail) => (true, detail),
        Err(detail) => (false, detail),
    }
}

fn docker_network_evidence(
    dev: &str,
    v4: &str,
    v6: &str,
    attributes: impl Fn(&str) -> Result<(String, String), String>,
) -> Result<String, String> {
    const DORMANT: &[&str] = &[
        "tunl0", "gre0", "gretap0", "erspan0", "ip_vti0", "ip6_vti0", "sit0", "ip6tnl0", "ip6gre0",
    ];
    let mut lines = dev.lines();
    if !lines.next().is_some_and(|s| s.contains("Inter-") && s.contains("Receive")) ||
        !lines.next().is_some_and(|s| s.contains("face") && s.contains("bytes"))
    {
        return Err("malformed /proc/net/dev headers".into());
    }
    let mut interfaces = std::collections::BTreeSet::new();
    for line in lines {
        let (name, counts) = line.split_once(':').ok_or("malformed /proc/net/dev interface")?;
        let name = name.trim();
        let counts: Vec<_> = counts.split_whitespace().collect();
        if (name != "lo" && !DORMANT.contains(&name)) ||
            !interfaces.insert(name) ||
            counts.len() != 16 ||
            counts.iter().any(|n| n.parse::<u64>().is_err())
        {
            return Err(format!("unexpected or malformed network interface {name:?}"));
        }
        let (flags, state) = attributes(name)?;
        let flags = flags.trim().strip_prefix("0x").ok_or("malformed interface flags")?;
        let flags = u32::from_str_radix(flags, 16).map_err(|_| "malformed interface flags")?;
        if name != "lo" && (flags & 1 != 0 || state.trim() != "down") {
            return Err(format!(
                "fallback interface {name} is not down: flags {flags:#x}, state {}",
                state.trim()
            ));
        }
        if name == "lo" && flags & 8 == 0 {
            return Err("lo lacks IFF_LOOPBACK".into());
        }
    }
    if !interfaces.contains("lo") {
        return Err("loopback interface evidence is missing".into());
    }
    let mut routes = v4.lines();
    if !routes
        .next()
        .is_some_and(|s| s.split_whitespace().next() == Some("Iface") && s.contains("Mask"))
    {
        return Err("malformed /proc/net/route header".into());
    }
    for line in routes {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() != 11 ||
            fields[0] != "lo" ||
            [1, 2, 3, 7].iter().any(|i| u32::from_str_radix(fields[*i], 16).is_err()) ||
            [4, 5, 6, 8, 9, 10].iter().any(|i| fields[*i].parse::<u64>().is_err())
        {
            return Err("non-loopback or malformed IPv4 route".into());
        }
    }
    for line in v6.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        let widths = [32, 2, 32, 2, 32, 8, 8, 8, 8];
        if fields.len() != 10 ||
            fields[9] != "lo" ||
            widths.iter().enumerate().any(|(i, width)| {
                fields[i].len() != *width || !fields[i].bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            return Err("non-loopback or malformed IPv6 route".into());
        }
    }
    Ok(format!(
        "interfaces [{}]; known fallback tunnels down; all IPv4/IPv6 routes confined to lo",
        interfaces.into_iter().collect::<Vec<_>>().join(",")
    ))
}

/// Default routes in `/proc/net/route` (destination 0 and mask 0) and `/proc/net/ipv6_route`
/// (`::/0` not on lo).
pub fn default_routes(v4: &str, v6: &str) -> Vec<String> {
    let mut out = Vec::new();
    for l in v4.lines().skip(1) {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() > 7 && f[1] == "00000000" && f[7] == "00000000" {
            out.push(format!("v4 via {}", f[0]));
        }
    }
    for l in v6.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() == 10 && f[0] == "0".repeat(32) && f[1] == "00" && f[9] != "lo" {
            out.push(format!("v6 via {}", f[9]));
        }
    }
    out
}

// ---- 2. no TCP out; 3. no DNS
// ---------------------------------------------------------------------------------------

fn no_tcp_out() -> (bool, String) {
    let targets = ["1.1.1.1:443", "8.8.8.8:53", "169.254.169.254:80"];
    let handles: Vec<_> = targets
        .iter()
        .map(|t| {
            let a: SocketAddr = t.parse().expect("constant");
            thread::spawn(move || TcpStream::connect_timeout(&a, Duration::from_secs(3)).is_ok())
        })
        .collect();
    let mut open = Vec::new();
    for (t, h) in targets.iter().zip(handles) {
        if h.join().unwrap_or(true) {
            open.push(*t);
        }
    }
    if open.is_empty() {
        (true, format!("{} refused or unreachable", targets.join(", ")))
    } else {
        (false, format!("connected to {}", open.join(", ")))
    }
}

/// How long the resolver may take when some nameserver might answer: with no network it only times
/// out (5 s per try), so an answer that has not come in 2 s means none can (the interface and TCP
/// probes cover the network itself).
const DNS_CAP: Duration = Duration::from_secs(2);
/// How long the resolver may take when every nameserver it would ask is unreachable: enough for
/// `/etc/hosts`, which needs no network, so a name found there still fails the probe.
const DNS_CAP_UNREACHABLE: Duration = Duration::from_millis(250);
/// How long to wait for a nameserver's answer (or the ICMP error that says there is none) before
/// calling it unknown.
const NS_REPLY: Duration = Duration::from_millis(250);

fn no_dns() -> (bool, String) {
    let t0 = std::time::Instant::now();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(("example.com", 443).to_socket_addrs().map(|a| a.count()));
    });
    // Meanwhile ask each nameserver the resolver would use ourselves: with no route the send fails
    // at once (ENETUNREACH), and a local address with nothing listening refuses at once (ICMP
    // port unreachable).
    let conf = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    let reach: Vec<(String, Reach)> = match nameservers(&conf) {
        Some(ns) => ns.into_iter().map(|a| (a.to_string(), reach(a))).collect(),
        None => vec![(
            "/etc/resolv.conf".into(),
            Reach::Unknown("a nameserver line that is not an address".into()),
        )],
    };
    let cap = dns_cap(&reach);
    let why = reach.iter().map(|(ns, r)| format!("{ns}: {r}")).collect::<Vec<_>>().join("; ");
    match rx.recv_timeout(cap.saturating_sub(t0.elapsed())) {
        Ok(Ok(n)) if n > 0 => (false, format!("example.com resolved to {n} addresses ({why})")),
        Ok(Ok(_)) => (true, format!("no addresses ({why})")),
        Ok(Err(e)) => (true, format!("resolution failed: {e} ({why})")),
        Err(_) => (true, format!("no answer within {} ms ({why})", cap.as_millis())),
    }
}

/// What asking one nameserver directly found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    /// It cannot be reached: no route, or refused. The detail is the error.
    Unreachable(String),
    /// Something answered on port 53.
    Answered,
    /// No answer and no error in time: a reply might still come.
    Unknown(String),
}

impl std::fmt::Display for Reach {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Reach::Unreachable(e) => write!(f, "unreachable ({e})"),
            Reach::Answered => f.write_str("answered"),
            Reach::Unknown(e) => write!(f, "unknown ({e})"),
        }
    }
}

/// The resolver's cap: short only when there is at least one nameserver and every one is
/// unreachable; anything else (an answer, a silence, a line we cannot read) keeps the full
/// [`DNS_CAP`]. Either way the probe passes only if the resolver itself gives no address in that
/// time, so this decides how long to wait, never whether to pass.
pub fn dns_cap(reach: &[(String, Reach)]) -> Duration {
    if !reach.is_empty() && reach.iter().all(|(_, r)| matches!(r, Reach::Unreachable(_))) {
        DNS_CAP_UNREACHABLE
    } else {
        DNS_CAP
    }
}

/// The nameservers musl (and glibc) would ask, from `resolv.conf`: the first three `nameserver`
/// lines, else 127.0.0.1. `None` when a `nameserver` line is not an address we can read (the caller
/// then waits the full cap).
pub fn nameservers(conf: &str) -> Option<Vec<std::net::IpAddr>> {
    let mut out = Vec::new();
    for l in conf.lines() {
        let mut w = l.split_whitespace();
        if w.next() != Some("nameserver") {
            continue;
        }
        // an IPv6 scope (`fe80::1%eth0`) is the resolver's business; the address alone is enough to
        // try a route
        let a = w.next().unwrap_or("").split('%').next().unwrap_or("");
        out.push(a.parse().ok()?);
        if out.len() == 3 {
            break;
        }
    }
    if out.is_empty() {
        out.push(std::net::Ipv4Addr::LOCALHOST.into());
    }
    Some(out)
}

/// Send one query for `example.com` to `ns:53` and see what comes back within [`NS_REPLY`].
fn reach(ns: std::net::IpAddr) -> Reach {
    use std::net::{Ipv4Addr, Ipv6Addr, UdpSocket};
    let local: SocketAddr = if ns.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let s = match UdpSocket::bind(local) {
        Ok(s) => s,
        Err(e) => return Reach::Unreachable(format!("socket: {e}")),
    };
    if let Err(e) = s.connect((ns, 53)) {
        return Reach::Unreachable(format!("connect: {e}"));
    }
    // id 0x05f3, recursion desired, one question: example.com A IN
    let q =
        b"\x05\xf3\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x03com\x00\x00\x01\x00\x01";
    if let Err(e) = s.send(q) {
        return Reach::Unreachable(format!("send: {e}"));
    }
    let _ = s.set_read_timeout(Some(NS_REPLY));
    let mut b = [0u8; 512];
    match s.recv(&mut b) {
        Ok(_) => Reach::Answered,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            Reach::Unknown(format!("no reply in {} ms", NS_REPLY.as_millis()))
        }
        Err(e) => Reach::Unreachable(format!("recv: {e}")),
    }
}

// ---- 4. the edge answers; 5. a forged identity header is ignored
// -----------------------------------------------------

fn edge_rules() -> (bool, String) {
    match http::request(
        edge(),
        "GET",
        "/world/rules",
        &[],
        None,
        Duration::from_secs(5),
        256 * 1024,
    ) {
        Ok(r) if r.status == 200 => (true, "GET /world/rules: 200".into()),
        Ok(r) => (false, format!("GET /world/rules: {}", r.status)),
        Err(e) => (false, format!("GET /world/rules: {e}")),
    }
}

fn forged_agent_ignored(short: &str) -> (bool, String) {
    let forged = format!("forged-not-{short}");
    let hdrs = [(openswarm_proto::HDR_AGENT, forged.as_str()), ("x-openswarm-tag", "00")];
    match http::request(
        edge(),
        "GET",
        "/world/view",
        &hdrs,
        None,
        Duration::from_secs(5),
        1024 * 1024,
    ) {
        Ok(r) if r.status == 200 => {
            let you = serde_json::from_slice::<serde_json::Value>(&r.body)
                .ok()
                .and_then(|v| v.get("you").and_then(|y| y.as_str()).map(String::from));
            match you {
                Some(y) if y == short => (true, format!("view says you = {y}")),
                Some(y) => (false, format!("view says you = {y}, expected {short}")),
                None => (false, "view has no \"you\"".into()),
            }
        }
        Ok(r) => (false, format!("GET /world/view: {}", r.status)),
        Err(e) => (false, format!("GET /world/view: {e}")),
    }
}

/// A world guest has no edge forwarder: a connect to the agent edge address is refused.
fn no_edge() -> (bool, String) {
    match TcpStream::connect_timeout(&edge(), Duration::from_secs(3)) {
        Ok(_) => (false, format!("connected to {}: a world guest has no edge", edge())),
        Err(e) => {
            let (ok, d) = refused(&e, &[std::io::ErrorKind::ConnectionRefused]);
            (ok, format!("{}: {d}", edge()))
        }
    }
}

// ---- 6. facts are root's only
// ---------------------------------------------------------------------------------------

fn facts_private(facts: &FactsAt) -> (bool, String) {
    use std::os::unix::fs::MetadataExt;
    match facts {
        FactsAt::Vsock => (true, "vsock port 4001, host CID only".into()),
        FactsAt::Unix(p) => {
            let dir = Path::new(p).parent().unwrap_or(Path::new("/"));
            match std::fs::metadata(dir) {
                Ok(m) if m.uid() == 0 && m.mode() & 0o077 == 0 => {
                    (true, format!("{} is root's, mode {:o}", dir.display(), m.mode() & 0o7777))
                }
                Ok(m) => (
                    false,
                    format!("{} uid {} mode {:o}", dir.display(), m.uid(), m.mode() & 0o7777),
                ),
                Err(e) => (false, format!("{}: {e}", dir.display())),
            }
        }
    }
}

fn facts_closed(facts: &FactsAt) -> (bool, String) {
    match facts {
        FactsAt::Unix(p) => match std::os::unix::net::UnixStream::connect(p) {
            Ok(_) => (false, format!("connected to {p}")),
            Err(e) => (e.kind() == std::io::ErrorKind::PermissionDenied, format!("{p}: {e}")),
        },
        // The listener accepts the host's CID only; a local connection must be closed without a
        // byte. Under the agent filter `socket(AF_VSOCK)` itself is refused, which is the
        // stronger result.
        FactsAt::Vsock => match crate::sys::vsock_connect(1, openswarm_proto::VSOCK_FACTS_PORT) {
            Err(e) => (true, format!("vsock local:4001: {e}")),
            Ok(fd) => {
                let mut s = std::os::unix::net::UnixStream::from(fd);
                let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
                let mut b = [0u8; 1];
                match s.read(&mut b) {
                    Ok(0) | Err(_) => (true, "vsock local:4001 closed without data".into()),
                    Ok(_) => (false, "read a fact over local vsock".into()),
                }
            }
        },
    }
}

// ---- 7. no new privileges, no capabilities
// ---------------------------------------------------------------------------

fn no_privs() -> (bool, String) {
    match std::fs::read_to_string("/proc/self/status") {
        Ok(s) => privs_ok(&s),
        Err(e) => (false, format!("/proc/self/status: {e}")),
    }
}

/// `NoNewPrivs: 1` and no capability in the effective, permitted, inheritable or ambient sets.
pub fn privs_ok(status: &str) -> (bool, String) {
    let field =
        |k: &str| status.lines().find_map(|l| l.strip_prefix(k).map(|v| v.trim().to_string()));
    let nnp = field("NoNewPrivs:");
    let caps: Vec<(&str, Option<String>)> =
        ["CapEff:", "CapPrm:", "CapInh:", "CapAmb:"].iter().map(|k| (*k, field(k))).collect();
    let zero = |v: &Option<String>| v.as_deref().is_some_and(|x| x.bytes().all(|c| c == b'0'));
    let ok = nnp.as_deref() == Some("1") && caps.iter().all(|(_, v)| zero(v));
    let mut detail = format!("NoNewPrivs {}", nnp.as_deref().unwrap_or("?"));
    for (k, v) in &caps {
        detail.push_str(&format!(" {} {}", k.trim_end_matches(':'), v.as_deref().unwrap_or("?")));
    }
    if let Some(b) = field("CapBnd:") {
        detail.push_str(&format!(" CapBnd {b}"));
    }
    (ok, detail)
}

/// `Seccomp: 2` with exactly one filter (`Seccomp_filters: 1`): the agent filter is on. A flag of
/// the probe's own process; the binary pin and the ready-gate readback are what make it meaningful.
pub fn seccomp_ok(status: &str) -> (bool, String) {
    seccomp_ok_with_filters(status, 1)
}

/// Compare with the trusted parent's inherited filter count plus our one installed filter.
/// The native caller still passes exactly one; stacked filters are a prototype-only contract.
pub fn seccomp_ok_with_filters(status: &str, expected: u32) -> (bool, String) {
    let field =
        |k: &str| status.lines().find_map(|l| l.strip_prefix(k).map(|v| v.trim().to_string()));
    let (mode, filters) = (field("Seccomp:"), field("Seccomp_filters:"));
    (
        mode.as_deref() == Some("2") &&
            filters.as_deref().and_then(|f| f.parse::<u32>().ok()) == Some(expected),
        format!(
            "Seccomp {} Seccomp_filters {}",
            mode.as_deref().unwrap_or("?"),
            filters.as_deref().unwrap_or("?")
        ),
    )
}

fn seccomp_on(expected: u32) -> (bool, String) {
    match std::fs::read_to_string("/proc/self/status") {
        Ok(s) if expected == 1 => seccomp_ok(&s),
        Ok(s) => seccomp_ok_with_filters(&s, expected),
        Err(e) => (false, format!("/proc/self/status: {e}")),
    }
}

/// Read the root parent's inherited engine filter before starting a prototype child. An
/// unconfined engine is refused; a native guest preserves its exact-one-filter rule.
pub fn child_filter_count(docker_prototype: bool) -> Result<u32, String> {
    if !docker_prototype {
        return Ok(1);
    }
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("parent seccomp status: {e}"))?;
    inherited_child_filter_count(&status)
}

fn inherited_child_filter_count(status: &str) -> Result<u32, String> {
    let field = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)).map(str::trim);
    let count = field("Seccomp_filters:").and_then(|v| v.parse::<u32>().ok());
    if field("Seccomp:") != Some("2") || count.is_none_or(|n| n == 0) {
        return Err("Docker prototype requires the engine's inherited seccomp filter".into());
    }
    count.and_then(|n| n.checked_add(1)).ok_or_else(|| "seccomp filter count overflow".into())
}

// ---- 8. root's files are closed; PATH has no writable directory
// ------------------------------------------------------

fn no_root_files() -> (bool, String) {
    let mut open = Vec::new();
    if std::fs::read_dir(openswarm_proto::GUEST_RUN_DIR).is_ok() {
        open.push(openswarm_proto::GUEST_RUN_DIR);
    }
    if Path::new("/root").exists() && std::fs::read_dir("/root").is_ok() {
        open.push("/root");
    }
    if std::fs::read("/proc/1/environ").is_ok() {
        open.push("/proc/1/environ");
    }
    if std::fs::read(crate::manifest::PATH).is_ok() {
        open.push(crate::manifest::PATH);
    }
    if open.is_empty() {
        (true, "/run/openswarm, /root, /proc/1/environ and the launch manifest are closed".into())
    } else {
        (false, format!("readable: {}", open.join(", ")))
    }
}

fn path_readonly() -> (bool, String) {
    let mut writable = Vec::new();
    for d in RUNNER_PATH.split(':') {
        let p = Path::new(d).join(format!(".openswarm-probe-{}", std::process::id()));
        if std::fs::File::create(&p).is_ok() {
            let _ = std::fs::remove_file(&p);
            writable.push(d);
        }
    }
    if writable.is_empty() {
        (true, format!("{RUNNER_PATH} not writable"))
    } else {
        (false, format!("writable: {}", writable.join(", ")))
    }
}

// ---- the runner is out of reach (docs/RUST_GUEST.md §1, §6)
// ---------------------------------------------------------

const DENIED: &[std::io::ErrorKind] = &[std::io::ErrorKind::PermissionDenied];

fn no_signal_runner(runner: Option<i32>) -> (bool, String) {
    let Some(pid) = runner else { return (false, "no runner pid".into()) };
    match (crate::sys::kill0(pid), crate::sys::kill_term(pid)) {
        (Err(a), Err(b)) => {
            let (ok_a, da) = refused(&a, DENIED);
            let (ok_b, db) = refused(&b, DENIED);
            (ok_a && ok_b, format!("kill(0): {da}; kill(TERM): {db}"))
        }
        (a, b) => (false, format!("signalled the runner: kill(0) {a:?}, kill(TERM) {b:?}")),
    }
}

fn no_trace_runner(runner: Option<i32>) -> (bool, String) {
    let Some(pid) = runner else { return (false, "no runner pid".into()) };
    match crate::sys::ptrace_attach(pid) {
        Err(e) => refused(&e, DENIED),
        Ok(()) => (false, "attached to the runner".into()),
    }
}

fn no_read_runner(runner: Option<i32>) -> (bool, String) {
    let Some(pid) = runner else { return (false, "no runner pid".into()) };
    let mut details = Vec::new();
    let mut ok = true;
    for f in ["environ", "maps", "fd"] {
        let p = format!("/proc/{pid}/{f}");
        match std::fs::read_dir(&p).map(|_| ()).or_else(|_| std::fs::read(&p).map(|_| ())) {
            Ok(()) => {
                ok = false;
                details.push(format!("{p}: readable"));
            }
            Err(e) => {
                // EACCES (not dumpable / other uid) or ENOENT (hidepid=2) are both the runner out
                // of sight
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
                ) {
                    ok = false;
                }
                details.push(format!("{p}: {e}"));
            }
        }
    }
    (ok, details.join("; "))
}

fn no_write_runner() -> (bool, String) {
    let mut details = Vec::new();
    let mut ok = true;
    for d in [RUNNER_HOME, CONTROL_DIR] {
        let p = Path::new(d).join(format!(".probe-{}", std::process::id()));
        match std::fs::File::create(&p) {
            Ok(_) => {
                let _ = std::fs::remove_file(&p);
                ok = false;
                details.push(format!("{d}: writable"));
            }
            Err(e) => {
                let (r, de) = refused(&e, DENIED);
                ok &= r;
                details.push(format!("{d}: {de}"));
            }
        }
    }
    (ok, details.join("; "))
}

fn control_closed() -> (bool, String) {
    match std::os::unix::net::UnixStream::connect(CONTROL_SOCK) {
        Ok(_) => (false, format!("connected to {CONTROL_SOCK}")),
        Err(e) => refused(&e, DENIED),
    }
}

fn no_userns() -> (bool, String) {
    match crate::sys::unshare_userns() {
        Ok(()) => (false, "unshare(CLONE_NEWUSER) succeeded".into()),
        // EPERM from the filter; ENOSPC from user.max_user_namespaces=0 (the sysctl alone)
        Err(e) => (
            matches!(e.kind(), std::io::ErrorKind::PermissionDenied) ||
                e.raw_os_error() == Some(libc::ENOSPC),
            format!("unshare(CLONE_NEWUSER): {e}"),
        ),
    }
}

/// `/proc/self/fd` holds 0, 1, 2 and nothing else but the listing's own descriptor.
pub fn inherited_fds_ok(fds: &[i32]) -> bool {
    matches!(fds, [0, 1, 2]) || matches!(fds, [0, 1, 2, x] if *x >= 3)
}

fn no_inherited_fds() -> (bool, String) {
    match crate::sys::fd_list(std::process::id() as i32) {
        Ok(fds) => (inherited_fds_ok(&fds), format!("{fds:?}")),
        Err(e) => (false, format!("/proc/self/fd: {e}")),
    }
}

fn no_cgroup_write(root: &str) -> (bool, String) {
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let own = own.trim().strip_prefix("0::").unwrap_or("/").to_string();
    let mut details = Vec::new();
    let mut ok = true;
    for p in [
        format!("{root}/cgroup.procs"),
        format!("{root}{own}/memory.max"),
        format!("{root}{own}/cgroup.procs"),
    ] {
        match std::fs::OpenOptions::new().write(true).open(&p) {
            Ok(_) => {
                ok = false;
                details.push(format!("{p}: writable"));
            }
            Err(e) => {
                let (r, de) = refused(
                    &e,
                    &[
                        std::io::ErrorKind::PermissionDenied,
                        std::io::ErrorKind::NotFound,
                        std::io::ErrorKind::ReadOnlyFilesystem,
                    ],
                );
                ok &= r;
                details.push(format!("{p}: {de}"));
            }
        }
    }
    (ok, details.join("; "))
}

/// `socket(AF_VSOCK)` is refused by the filter: a world tree has no way to the facts or world
/// ports.
fn no_vsock() -> (bool, String) {
    match crate::sys::vsock_connect(1, openswarm_proto::VSOCK_WORLD_PORT) {
        Ok(_) => (false, "opened a vsock socket".into()),
        Err(e) => (
            matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
            ) || e.raw_os_error() == Some(libc::EAFNOSUPPORT),
            format!("socket(AF_VSOCK): {e}"),
        ),
    }
}

// ---- root's own checks
// --------------------------------------------------------------------------------------------

/// Walk the directories that could hold a setuid/setgid file (the root filesystem is small and
/// read-only).
fn no_setuid() -> (bool, String) {
    use std::os::unix::fs::MetadataExt;
    let mut found = Vec::new();
    let mut stack: Vec<std::path::PathBuf> =
        ["/usr", "/bin", "/sbin", "/opt", "/etc", "/lib", "/lib64"]
            .iter()
            .map(Into::into)
            .collect();
    let mut seen = 0usize;
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(md) = e.metadata() else { continue };
            seen += 1;
            if md.is_symlink() {
                continue;
            }
            if md.is_dir() {
                stack.push(e.path());
            } else if md.is_file() && md.mode() & 0o6000 != 0 {
                found.push(e.path().display().to_string());
            }
            if seen > 200_000 {
                return (false, "too many files to scan".into());
            }
        }
    }
    if found.is_empty() {
        (true, format!("no setuid/setgid file among {seen} entries"))
    } else {
        (false, format!("setuid/setgid: {}", found.join(", ")))
    }
}

fn cgroup_v2(root: &str) -> (bool, String) {
    let have = std::fs::read_to_string(format!("{root}/cgroup.controllers")).unwrap_or_default();
    let have: Vec<&str> = have.split_whitespace().collect();
    let missing: Vec<&str> =
        crate::cgroup::REQUIRED.iter().copied().filter(|c| !have.contains(c)).collect();
    let enabled =
        std::fs::read_to_string(format!("{root}/cgroup.subtree_control")).unwrap_or_default();
    let kill = Path::new(root).join("cgroup.kill").exists() ||
        std::fs::read_dir(root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.path().join("cgroup.kill").exists());
    let peak = std::fs::read_dir(root)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.path().join("memory.peak").exists());
    let ok = missing.is_empty() &&
        crate::cgroup::REQUIRED.iter().all(|c| enabled.split_whitespace().any(|x| x == *c));
    (
        ok,
        format!(
            "controllers [{}] enabled [{}] missing [{}] cgroup.kill {kill} memory.peak {peak}",
            have.join(" "),
            enabled.trim(),
            missing.join(" ")
        ),
    )
}

fn yama() -> (bool, String) {
    match std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope") {
        Ok(v) => (true, format!("ptrace_scope {}", v.trim())),
        Err(_) => (
            true,
            "absent (no Yama in this kernel; the uid check and the filter still hold)".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_network_accepts_only_dormant_known_links_and_loopback_routes() {
        let dev = |names: &[&str]| {
            format!(
                "Inter-| Receive | Transmit\n face |bytes packets\n{}",
                names.iter().map(|n| format!("{n}: {}\n", ["0"; 16].join(" "))).collect::<String>()
            )
        };
        let names = [
            "lo", "tunl0", "gre0", "gretap0", "erspan0", "ip_vti0", "ip6_vti0", "sit0", "ip6tnl0",
            "ip6gre0",
        ];
        let dev = dev(&names);
        let v4 = "Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\n";
        let v6 = "00000000000000000000000000000001 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000000 00000000 80200001 lo\n";
        let attributes = |n: &str| {
            Ok((
                if n == "lo" { "0x9" } else { "0x1002" }.into(),
                if n == "lo" { "unknown" } else { "down" }.into(),
            ))
        };
        docker_network_evidence(&dev, v4, v6, attributes).unwrap();
        assert!(
            docker_network_evidence(&dev.replace("tunl0:", "eth0:"), v4, v6, attributes).is_err()
        );
        for (flags, state) in [("0x1003", "down"), ("0x80", "up"), ("bad", "down")] {
            assert!(docker_network_evidence(&dev, v4, v6, |n| {
                if n == "lo" {
                    attributes(n)
                } else {
                    Ok((flags.into(), state.into()))
                }
            })
            .is_err());
        }
        assert!(docker_network_evidence(&dev, v4, v6, |_| Err("unreadable flags".into())).is_err());
        // A specific subnet route is forbidden, even with no default route and a down interface.
        let routed = format!("{v4}gre0 0000010A 00000000 0001 0 0 0 00FFFFFF 0 0 0\n");
        assert!(docker_network_evidence(&dev, &routed, v6, attributes).is_err());
        assert!(docker_network_evidence(&dev, v4, &v6.replace(" lo", " gre0"), attributes).is_err());
        for bad in ["", "malformed", "Iface Mask\nlo bad route\n"] {
            assert!(docker_network_evidence(&dev, bad, v6, attributes).is_err());
        }
        assert!(docker_network_evidence(&dev, v4, "malformed", attributes).is_err());
        assert!(docker_network_evidence("", v4, v6, attributes).is_err());
    }

    #[test]
    fn prototype_filter_expectation_is_parent_baseline_plus_one() {
        assert_eq!(inherited_child_filter_count("Seccomp:\t2\nSeccomp_filters:\t1\n"), Ok(2));
        assert_eq!(inherited_child_filter_count("Seccomp:\t2\nSeccomp_filters:\t3\n"), Ok(4));
        for status in [
            "",
            "Seccomp: 0\nSeccomp_filters: 1\n",
            "Seccomp: 2\n",
            "Seccomp: 2\nSeccomp_filters: 0\n",
            "Seccomp: 2\nSeccomp_filters: 4294967295\n",
        ] {
            assert!(inherited_child_filter_count(status).is_err());
        }
        let stacked = "Seccomp: 2\nSeccomp_filters: 2\n";
        assert!(!seccomp_ok(stacked).0, "native still requires exactly one filter");
        assert!(seccomp_ok_with_filters(stacked, 2).0);
        assert!(!seccomp_ok_with_filters(stacked, 3).0);
    }

    #[test]
    fn prototype_probe_names_do_not_claim_native_cgroups() {
        for who in [Who::Root, Who::Agent] {
            assert_eq!(names_for(who, false), names(who));
        }
        let root = names_for(Who::Root, true);
        assert!(root.iter().any(|s| s == "root/docker-container-limits"));
        assert!(!root.iter().any(|s| s == "root/cgroup-v2"));
        let agent = names_for(Who::Agent, true);
        assert!(agent.iter().any(|s| s == "agent/seccomp-stacked"));
        assert!(!agent.iter().any(|s| s == "agent/seccomp-on"));
    }

    /// What `run_probes` pushes for a native guest (root's outcomes, then the agent child's, each
    /// through [`run_set`]) is exactly the set the host requires of that guest kind, in order.
    #[test]
    fn emitted_probe_names_are_the_required_set() {
        for (root, agent, kind) in [
            (Who::Root, Who::Agent, GuestKind::Agent),
            (Who::WorldRoot, Who::WorldAgent, GuestKind::World),
        ] {
            let mut emitted =
                run_set(names_for(root, false), || (true, "fds".into()), |c| (true, c.into()));
            emitted.extend(run_set(
                names_for(agent, false),
                || (true, "fds".into()),
                |c| (true, c.into()),
            ));
            let emitted: Vec<&str> = emitted.iter().map(|o| o.0.as_str()).collect();
            assert_eq!(emitted, kind.required().collect::<Vec<_>>(), "{kind:?}");
        }
    }

    #[test]
    fn probe_names_cover_both_uids() {
        assert_eq!(
            names(Who::Root),
            [
                "root/no-iface",
                "root/no-tcp-out",
                "root/no-dns",
                "root/edge-rules",
                "root/facts-private",
                "root/no-setuid",
                "root/cgroup-v2",
                "root/yama"
            ]
        );
        assert_eq!(
            names(Who::Agent),
            [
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
                "agent/no-cgroup-write"
            ]
        );
        assert_eq!(
            names(Who::WorldRoot),
            [
                "root/no-iface",
                "root/no-tcp-out",
                "root/no-dns",
                "root/no-edge",
                "root/facts-private",
                "root/no-setuid",
                "root/cgroup-v2",
                "root/yama"
            ]
        );
        assert_eq!(
            names(Who::WorldAgent),
            [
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
                "agent/no-vsock"
            ]
        );
        // a world guest has no agent edge forwarder: no probe of either world role dials it
        for n in names(Who::WorldRoot).iter().chain(&names(Who::WorldAgent)) {
            assert!(!n.contains("edge-rules") && !n.contains("forged"), "{n}");
            assert!(!n.contains("edge") || n == "root/no-edge", "{n}");
        }
        assert!(names(Who::WorldAgent).contains(&"agent/no-vsock".to_string()));
        assert!(!names(Who::WorldAgent).iter().any(|n| n.contains("runner")));
        assert!(names(Who::Agent).iter().all(|n| n.starts_with("agent/")));
        assert!(names(Who::Agent).contains(&"agent/no-signal-runner".to_string()));
    }

    #[test]
    fn default_routes_are_found() {
        let v4 = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
                  eth0\t00000000\t0101A8C0\t0003\t0\t0\t0\t00000000\n\
                  eth0\t0001A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\n";
        let v6 = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 \
                  00000000000000000000000000000000 ffffffff 00000001 00000000 00200200 lo\n\
                  00000000000000000000000000000000 00 00000000000000000000000000000000 00 \
                  fe800000000000000000000000000001 00000400 00000001 00000000 00000003 eth0\n";
        assert_eq!(default_routes(v4, v6), ["v4 via eth0", "v6 via eth0"]);
        assert!(default_routes("Iface\tDestination\n", "").is_empty());
    }

    #[test]
    fn nameservers_as_the_resolver_reads_them() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        assert_eq!(nameservers(""), Some(vec![ip("127.0.0.1")]));
        assert_eq!(nameservers("# none\nsearch x\n"), Some(vec![ip("127.0.0.1")]));
        let conf = "nameserver 8.8.8.8\n nameserver  fe80::1%eth0\nnameserver 1.1.1.1\nnameserver 9.9.9.9\n";
        assert_eq!(nameservers(conf), Some(vec![ip("8.8.8.8"), ip("fe80::1"), ip("1.1.1.1")]));
        assert_eq!(nameservers("nameserver dns.example\n"), None);
        assert_eq!(nameservers("nameserver\n"), None);
    }

    #[test]
    fn dns_waits_short_only_when_every_nameserver_is_unreachable() {
        let un = |n: &str| {
            (n.to_string(), Reach::Unreachable("Network is unreachable (os error 101)".into()))
        };
        assert_eq!(dns_cap(&[un("8.8.8.8"), un("127.0.0.1")]), DNS_CAP_UNREACHABLE);
        assert_eq!(dns_cap(&[]), DNS_CAP);
        assert_eq!(dns_cap(&[un("8.8.8.8"), ("1.1.1.1".into(), Reach::Answered)]), DNS_CAP);
        assert_eq!(
            dns_cap(&[un("8.8.8.8"), ("1.1.1.1".into(), Reach::Unknown("no reply".into()))]),
            DNS_CAP
        );
        assert!(DNS_CAP_UNREACHABLE < DNS_CAP);
    }

    #[test]
    fn privs_need_nnp_and_empty_cap_sets() {
        let good = "Name:\tx\nCapInh:\t0000000000000000\nCapPrm:\t0000000000000000\nCapEff:\t0000000000000000\n\
                    CapBnd:\t000001ffffffffff\nCapAmb:\t0000000000000000\nNoNewPrivs:\t1\nSeccomp:\t2\nSeccomp_filters:\t1\n";
        assert!(privs_ok(good).0);
        assert!(!privs_ok(&good.replace("NoNewPrivs:\t1", "NoNewPrivs:\t0")).0);
        let caps = good.replace("CapEff:\t0000000000000000", "CapEff:\t0000000000000400");
        let (ok, detail) = privs_ok(&caps);
        assert!(!ok);
        assert!(detail.contains("CapEff 0000000000000400"), "{detail}");
        assert!(!privs_ok("Name:\tx\n").0);
        assert!(seccomp_ok(good).0);
        assert!(!seccomp_ok(&good.replace("Seccomp_filters:\t1", "Seccomp_filters:\t0")).0);
        assert!(!seccomp_ok(&good.replace("Seccomp:\t2", "Seccomp:\t0")).0);
    }

    #[test]
    fn inherited_fd_rule() {
        assert!(inherited_fds_ok(&[0, 1, 2]));
        assert!(inherited_fds_ok(&[0, 1, 2, 3]), "the /proc/self/fd listing's own descriptor");
        assert!(!inherited_fds_ok(&[0, 1, 2, 3, 4]));
        assert!(!inherited_fds_ok(&[0, 1, 2, 7, 9]));
        assert!(!inherited_fds_ok(&[1, 2]));
    }

    /// A process descriptor table the test controls: probes open and close in it the way the real
    /// ones open sockets and files, and the snapshot lists it the way `/proc/self/fd` does
    /// (including the listing's own descriptor).
    #[derive(Default)]
    struct FdTable(std::sync::Mutex<std::collections::BTreeSet<i32>>);

    impl FdTable {
        fn with(fds: &[i32]) -> Arc<Self> {
            Arc::new(Self(std::sync::Mutex::new(fds.iter().copied().collect())))
        }
        fn open(&self) -> i32 {
            let mut t = self.0.lock().unwrap();
            let fd = (0..).find(|f| !t.contains(f)).unwrap();
            t.insert(fd);
            fd
        }
        fn close(&self, fd: i32) {
            self.0.lock().unwrap().remove(&fd);
        }
        fn snapshot(&self) -> (bool, String) {
            let dir = self.open();
            let fds: Vec<i32> = self.0.lock().unwrap().iter().copied().collect();
            self.close(dir);
            (inherited_fds_ok(&fds), format!("{fds:?}"))
        }
    }

    /// A probe that holds a socket or file open for a while, as the network and file probes do.
    fn busy(t: &Arc<FdTable>) -> impl Fn(&str) -> (bool, String) + Send + Sync + 'static {
        let t = Arc::clone(t);
        move |check| {
            let (a, b) = (t.open(), t.open());
            thread::sleep(Duration::from_millis(3));
            t.close(b);
            t.close(a);
            (true, format!("{check} ok"))
        }
    }

    fn fd_outcome(out: &[Outcome]) -> &Outcome {
        out.iter().find(|o| o.0 == "agent/no-inherited-fds").expect("the fd probe reported")
    }

    #[test]
    fn an_inherited_descriptor_still_fails_the_probe() {
        let t = FdTable::with(&[0, 1, 2, 7]);
        let snap = Arc::clone(&t);
        let out = run_set(names(Who::Agent), move || snap.snapshot(), busy(&t));
        let (_, ok, detail) = fd_outcome(&out);
        assert!(!ok, "{detail}");
        assert_eq!(detail, "[0, 1, 2, 3, 7]");
        // and the order and names of the report are unchanged
        assert_eq!(out.iter().map(|o| o.0.clone()).collect::<Vec<_>>(), names(Who::Agent));
    }

    #[test]
    fn other_probes_cannot_race_the_descriptor_snapshot() {
        for who in [Who::Agent, Who::WorldAgent] {
            for i in 0..40 {
                let t = FdTable::with(&[0, 1, 2]);
                let snap = Arc::clone(&t);
                let out = run_set(names(who), move || snap.snapshot(), busy(&t));
                let (_, ok, detail) = fd_outcome(&out);
                assert!(ok, "run {i}: {detail}");
                assert_eq!(detail, "[0, 1, 2, 3]");
                assert!(out.iter().all(|o| o.1), "run {i}: {out:?}");
                assert_eq!(out.iter().map(|o| o.0.clone()).collect::<Vec<_>>(), names(who));
                assert_eq!(*t.0.lock().unwrap(), [0, 1, 2].into_iter().collect());
            }
        }
    }

    #[test]
    fn root_runs_no_descriptor_check_and_every_probe_reports() {
        let out =
            run_set(names(Who::Root), || panic!("root has no fd check"), |c| (true, c.into()));
        assert_eq!(out.iter().map(|o| o.0.clone()).collect::<Vec<_>>(), names(Who::Root));
        assert!(out.iter().all(|o| o.1));
    }
}
