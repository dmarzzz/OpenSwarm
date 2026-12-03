//! The `template-wait` phase (`docs/RUST_SNAPSHOTS.md` §1–§2.5, `docs/RUST_GUEST.md` §10).
//!
//! Entered only with `openswarm.template=1` (no `openswarm.agent`), after the facts listener, the
//! `facts`/`launches`/boot facts and the manifest descriptor check, and before the hostname, the
//! forwarder, `/run/control`, the runner, the probes and `ready`. Init seals itself, then dials the
//! host on vsock [`VSOCK_RESTORE_PORT`] every `bind_retry_ms` until a dial succeeds or
//! `bind_wait_s` (counted from entry, since guest `CLOCK_MONOTONIC` continues from the seal in
//! every clone) ends the guest with `done: no bind`. At build nothing listens, so the template is
//! paused and snapshotted mid-wait; after a restore the clone's helper answers the first dial with
//! exactly one `RestoreBind` frame and closes. Init then waits for the VMGenID fork notification,
//! emits `restored`, reseeds the crng from the host seed and zeroes it, mints a fresh `boot_id`,
//! sets the wall clock, emits `bound`, re-verifies the launch manifest on a fresh descriptor and
//! emits `launches` again. The caller then adopts the agent and runs the ordinary guest path.
//!
//! This is the only host→guest message: one frame, one dial, only in this phase; a malformed,
//! oversize or second message ends the run. Syscalls are behind [`TemplateHost`] so the protocol is
//! testable portably; the Linux implementation is `sys::TemplateSys`.
#![allow(dead_code)] // `WaitFact::Sealed` and test-only helpers; the phase runs from main.rs

use std::{
    collections::BTreeMap,
    fmt,
    io::{self, Read},
};

use serde::Deserialize;

/// Host→guest bind port (edge 4000, facts 4001, world stdio 4002).
pub const VSOCK_RESTORE_PORT: u32 = 4003;
/// A `RestoreBind` frame's JSON at most.
pub const BIND_MAX: usize = 4096;
/// Recipe setting defaults (`bind_wait_s`, `bind_retry_ms`).
pub const BIND_WAIT_S: u64 = 60;
pub const BIND_RETRY_MS: u64 = 250;
/// How long init waits for the kernel's VMGenID reseed notification after the message.
pub const RESEED_WAIT_MS: u64 = 2000;
const RESEED_POLL_MS: u64 = 10;
const MAX_SETTINGS: usize = 32;
/// Settings the delta may never carry: identity and transport are init's or the provider's own.
const RESERVED: &[&str] = &["agent", "transport", "facts", "template"];
const BIND_FIELDS: &[&str] = &["v", "agent", "settings", "seed", "realtime_ns"];

/// The syscalls the phase needs. Every method is a single observation or mutation; the phase owns
/// ordering, bounds and refusal.
pub trait TemplateHost {
    type Conn: Read;
    /// Guest `CLOCK_MONOTONIC` in ms (continues from the seal in a clone).
    fn uptime_ms(&self) -> u64;
    fn sleep_ms(&mut self, ms: u64);
    /// One dial of CID 2 port 4003; the connection has a read timeout set.
    fn dial_restore(&mut self) -> io::Result<Self::Conn>;
    /// A `VMGENCTR:`/`VM_GEN_COUNTER:` device bound to the vmgenid driver
    /// (`guest_snapshot.h:23-35`).
    fn vmgenid_bound(&self) -> bool;
    /// Count of `crng reseeded due to virtual machine fork` in the kernel log.
    fn vmfork_notifications(&self) -> io::Result<u64>;
    /// The cohorts of uid 1000 and 1001 are empty (`cohort.rs` scan).
    fn cohort_empty(&self) -> io::Result<bool>;
    /// No `/work`, `/tmp`, `/run/runner` or `/run/prompt` entries exist.
    fn no_agent_state(&self) -> io::Result<bool>;
    /// `RNDADDENTROPY` with the seed (256 bits credited) then `RNDRESEEDCRNG`.
    fn reseed(&mut self, seed: &[u8; 32]) -> io::Result<()>;
    fn getrandom(&mut self, buf: &mut [u8]) -> io::Result<()>;
    /// Write the id, bind-mount it read-only over `/proc/sys/kernel/random/boot_id` and return what
    /// that path now reads.
    fn install_boot_id(&mut self, boot_id: &str) -> io::Result<String>;
    /// `clock_settime(CLOCK_REALTIME)` then return `CLOCK_REALTIME` seconds read back.
    fn set_realtime(&mut self, ns: u64) -> io::Result<i64>;
}

/// Facts this phase emits, in order; the wiring maps them onto `openswarm_proto::Fact`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitFact {
    Sealed(Sealed),
    Restored { generation: u64 },
    Bound { boot_id: String, random_sample: String, realtime_s: i64 },
    Launches { digest: String },
}

/// `Fact::Sealed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sealed {
    pub cohort_empty: bool,
    pub no_workload_started: bool,
    pub vmgenid_bound: bool,
    pub vmfork_notifications: u64,
    pub facts_reset: bool,
}

/// How the phase ended without an identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitEnd {
    /// `bind_wait_s` passed with no message: `done: no bind`, power off.
    NoBind,
    /// Any refusal: a `log` fact with the reason, then the run ends.
    Refused(String),
}

impl fmt::Display for WaitEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBind => f.write_str("no bind"),
            Self::Refused(why) => write!(f, "restore bind: {why}"),
        }
    }
}

/// Recipe-bound timers, from the template's command-line settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timers {
    pub bind_wait_s: u64,
    pub bind_retry_ms: u64,
}

impl Default for Timers {
    fn default() -> Self {
        Self { bind_wait_s: BIND_WAIT_S, bind_retry_ms: BIND_RETRY_MS }
    }
}

/// The parsed message. The seed is never printed and is zeroed on drop and after use.
pub struct RestoreBind {
    pub agent: String,
    pub settings: BTreeMap<String, String>,
    seed: [u8; 32],
    pub realtime_ns: u64,
}

impl fmt::Debug for RestoreBind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RestoreBind")
            .field("agent", &self.agent)
            .field("settings", &self.settings)
            .field("seed", &"<redacted>")
            .field("realtime_ns", &self.realtime_ns)
            .finish()
    }
}

impl Drop for RestoreBind {
    fn drop(&mut self) {
        self.seed.fill(0);
        std::hint::black_box(&self.seed);
    }
}

/// What the caller adopts after a successful bind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub agent: String,
    pub settings: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    v: u32,
    agent: String,
    settings: BTreeMap<String, String>,
    seed: String,
    realtime_ns: u64,
}

/// Seal on entry: refuse unless no agent-uid or runner-uid process exists, no agent state exists,
/// no workload ever started and the VMGenID driver is bound; record the fork notification count the
/// clone must exceed. `facts_reset_armed` says the facts buffer is reset once the build reader has
/// consumed this fact (earlier facts are the build's evidence, never replayed by a clone).
pub fn seal<H: TemplateHost>(
    host: &H,
    no_workload_started: bool,
    facts_reset_armed: bool,
) -> Result<Sealed, WaitEnd> {
    let r = |what: &str, e: io::Error| WaitEnd::Refused(format!("seal: {what}: {e}"));
    let s = Sealed {
        cohort_empty: host.cohort_empty().map_err(|e| r("cohort", e))?,
        no_workload_started: no_workload_started &&
            host.no_agent_state().map_err(|e| r("state", e))?,
        vmgenid_bound: host.vmgenid_bound(),
        vmfork_notifications: host.vmfork_notifications().map_err(|e| r("kmsg", e))?,
        facts_reset: facts_reset_armed,
    };
    if !s.vmgenid_bound {
        return Err(WaitEnd::Refused("seal: VMGenID not bound".into()));
    }
    if !(s.cohort_empty && s.no_workload_started && s.facts_reset) {
        return Err(WaitEnd::Refused(format!("seal: not pristine: {s:?}")));
    }
    Ok(s)
}

/// The whole wait after the seal: dial until bound or `bind_wait_s` from `entered_ms`, then the
/// reseed and identity, then the launch manifest re-verified (`reverify` opens a fresh descriptor
/// and returns its digest). Facts go to `emit` in the order `restored`, `bound`, `launches`.
pub fn run<H: TemplateHost>(
    host: &mut H,
    timers: Timers,
    entered_ms: u64,
    sealed: &Sealed,
    reverify: impl FnOnce() -> Result<String, String>,
    emit: &mut dyn FnMut(WaitFact),
) -> Result<Identity, WaitEnd> {
    let bind = wait_bind(host, timers, entered_ms)?;
    let id = after_bind(host, sealed, bind, emit)?;
    let digest = reverify().map_err(|e| WaitEnd::Refused(format!("launch manifest: {e}")))?;
    emit(WaitFact::Launches { digest });
    Ok(id)
}

/// Dial 4003 every `bind_retry_ms` until one dial connects; that connection carries the one
/// message. A connected dial with a bad message never retries.
pub fn wait_bind<H: TemplateHost>(
    host: &mut H,
    timers: Timers,
    entered_ms: u64,
) -> Result<RestoreBind, WaitEnd> {
    let deadline = entered_ms.saturating_add(timers.bind_wait_s.saturating_mul(1000));
    loop {
        let now = host.uptime_ms();
        if now >= deadline {
            return Err(WaitEnd::NoBind);
        }
        match host.dial_restore() {
            Ok(conn) => return read_bind(conn).map_err(WaitEnd::Refused),
            Err(_) => host.sleep_ms(timers.bind_retry_ms.max(1).min(deadline - now)),
        }
    }
}

/// One frame (4-byte big-endian length, then the JSON), then end of stream: any further byte is a
/// second message and refused.
pub fn read_bind(mut conn: impl Read) -> Result<RestoreBind, String> {
    let mut len = [0u8; 4];
    conn.read_exact(&mut len).map_err(|e| format!("frame length: {e}"))?;
    let n = u32::from_be_bytes(len) as usize;
    if n == 0 || n > BIND_MAX {
        return Err(format!("frame of {n} bytes"));
    }
    let mut body = vec![0u8; n];
    conn.read_exact(&mut body).map_err(|e| format!("frame body: {e}"))?;
    let mut extra = [0u8; 1];
    let more = conn.read(&mut extra);
    let parsed = parse_bind(&body);
    body.fill(0);
    match more {
        Ok(0) => parsed,
        Ok(_) => Err("a second message".into()),
        Err(e) => Err(format!("end of stream: {e}")),
    }
}

/// Strict on raw bytes (one object, no duplicate key anywhere, no trailing data, exactly the five
/// fields), then typed and bounded field by field.
pub fn parse_bind(body: &[u8]) -> Result<RestoreBind, String> {
    let keys = openswarm_proto::strict::object_keys(body).map_err(|e| e.to_string())?;
    if keys.len() != BIND_FIELDS.len() || !keys.iter().all(|k| BIND_FIELDS.contains(&k.as_str())) {
        return Err(format!("fields {keys:?}"));
    }
    let w: Wire = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    if w.v != 1 {
        return Err(format!("version {}", w.v));
    }
    if w.agent.is_empty() ||
        w.agent.len() > 128 ||
        !w.agent.bytes().all(|b| b.is_ascii_alphanumeric() || b"/-_.:".contains(&b))
    {
        return Err("agent id".into());
    }
    if w.settings.len() > MAX_SETTINGS {
        return Err("too many settings".into());
    }
    for (k, v) in &w.settings {
        let key_ok = !k.is_empty() &&
            k.len() <= 32 &&
            k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !key_ok || RESERVED.contains(&k.as_str()) {
            return Err(format!("setting {k:?}"));
        }
        if v.len() > 256 || !v.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(format!("setting {k:?} value"));
        }
    }
    if w.realtime_ns == 0 {
        return Err("realtime_ns".into());
    }
    let mut seed = [0u8; 32];
    let sb = w.seed.as_bytes();
    if sb.len() != 64 || !sb.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err("seed shape".into());
    }
    for (i, pair) in sb.chunks(2).enumerate() {
        let nib = |c: u8| if c.is_ascii_digit() { c - b'0' } else { c - b'a' + 10 };
        seed[i] = nib(pair[0]) << 4 | nib(pair[1]);
    }
    let mut wire_seed = w.seed;
    // Overwrite the hex copy in place before it is freed.
    wire_seed.replace_range(.., &"0".repeat(64));
    Ok(RestoreBind { agent: w.agent, settings: w.settings, seed, realtime_ns: w.realtime_ns })
}

/// After the message: the fork notification (a failed restore if absent, never skipped), then
/// `restored`; the reseed and seed zeroing; a 32-byte sample and a fresh v4 `boot_id` from the
/// reseeded crng, mounted and read back; the clock set and read back within 1 s; then `bound`.
pub fn after_bind<H: TemplateHost>(
    host: &mut H,
    sealed: &Sealed,
    mut bind: RestoreBind,
    emit: &mut dyn FnMut(WaitFact),
) -> Result<Identity, WaitEnd> {
    let r = |what: &str, e: io::Error| WaitEnd::Refused(format!("{what}: {e}"));
    let until = host.uptime_ms().saturating_add(RESEED_WAIT_MS);
    let count = loop {
        let c = host.vmfork_notifications().map_err(|e| r("kmsg", e))?;
        if c > sealed.vmfork_notifications || host.uptime_ms() >= until {
            break c;
        }
        host.sleep_ms(RESEED_POLL_MS);
    };
    if count <= sealed.vmfork_notifications {
        return Err(WaitEnd::Refused("no VMGenID fork notification".into()));
    }
    emit(WaitFact::Restored { generation: count - sealed.vmfork_notifications });
    let reseeded = host.reseed(&bind.seed);
    bind.seed.fill(0);
    reseeded.map_err(|e| r("reseed", e))?;
    let mut random = [0u8; 48];
    host.getrandom(&mut random).map_err(|e| r("getrandom", e))?;
    let sample = hex(&random[..32]);
    random[38] = (random[38] & 0x0f) | 0x40;
    random[40] = (random[40] & 0x3f) | 0x80;
    let u = hex(&random[32..48]);
    random.fill(0);
    let boot_id = format!("{}-{}-{}-{}-{}", &u[..8], &u[8..12], &u[12..16], &u[16..20], &u[20..]);
    let seen = host.install_boot_id(&boot_id).map_err(|e| r("boot_id", e))?;
    if seen.trim_end() != boot_id {
        return Err(WaitEnd::Refused("boot_id readback".into()));
    }
    let sent_s = (bind.realtime_ns / 1_000_000_000) as i64;
    let realtime_s = host.set_realtime(bind.realtime_ns).map_err(|e| r("clock", e))?;
    if (realtime_s - sent_s).abs() > 1 {
        return Err(WaitEnd::Refused("clock readback".into()));
    }
    emit(WaitFact::Bound { boot_id, random_sample: sample, realtime_s });
    Ok(Identity {
        agent: std::mem::take(&mut bind.agent),
        settings: std::mem::take(&mut bind.settings),
    })
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::VecDeque, io::Cursor};

    /// A scripted guest: a virtual clock, dial results in order and fork counts by time.
    struct Fake {
        now: u64,
        dials: VecDeque<io::Result<Vec<u8>>>,
        dial_count: u32,
        forks_at_seal: u64,
        /// Fork count rises to `forks_at_seal + 1` at this time (None: never).
        fork_at: Option<u64>,
        reseeded: Option<[u8; 32]>,
        boot_id: Option<String>,
        clock_skew_s: i64,
        vmgenid: bool,
        cohort: bool,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                now: 1_000,
                dials: VecDeque::new(),
                dial_count: 0,
                forks_at_seal: 0,
                fork_at: Some(1_001), // the clone's fork notification lands after the seal
                reseeded: None,
                boot_id: None,
                clock_skew_s: 0,
                vmgenid: true,
                cohort: true,
            }
        }
    }

    impl TemplateHost for Fake {
        type Conn = Cursor<Vec<u8>>;
        fn uptime_ms(&self) -> u64 {
            self.now
        }
        fn sleep_ms(&mut self, ms: u64) {
            self.now += ms;
        }
        fn dial_restore(&mut self) -> io::Result<Self::Conn> {
            self.dial_count += 1;
            self.dials
                .pop_front()
                .unwrap_or_else(|| Err(io::Error::from(io::ErrorKind::ConnectionReset)))
                .map(Cursor::new)
        }
        fn vmgenid_bound(&self) -> bool {
            self.vmgenid
        }
        fn vmfork_notifications(&self) -> io::Result<u64> {
            Ok(self.forks_at_seal + u64::from(self.fork_at.is_some_and(|t| self.now >= t)))
        }
        fn cohort_empty(&self) -> io::Result<bool> {
            Ok(self.cohort)
        }
        fn no_agent_state(&self) -> io::Result<bool> {
            Ok(true)
        }
        fn reseed(&mut self, seed: &[u8; 32]) -> io::Result<()> {
            self.reseeded = Some(*seed);
            Ok(())
        }
        fn getrandom(&mut self, buf: &mut [u8]) -> io::Result<()> {
            for (i, b) in buf.iter_mut().enumerate() {
                *b = i as u8 ^ 0x5a;
            }
            Ok(())
        }
        fn install_boot_id(&mut self, id: &str) -> io::Result<String> {
            self.boot_id = Some(id.to_string());
            Ok(format!("{id}\n"))
        }
        fn set_realtime(&mut self, ns: u64) -> io::Result<i64> {
            Ok((ns / 1_000_000_000) as i64 + self.clock_skew_s)
        }
    }

    const SEED: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";

    fn body(extra: &str) -> String {
        format!(
            r#"{{"v":1,"agent":"local/agent-7","settings":{{"episodes":"3"}},"seed":"{SEED}","realtime_ns":1700000000123456789{extra}}}"#
        )
    }

    fn frame(json: &str) -> Vec<u8> {
        let mut f = (json.len() as u32).to_be_bytes().to_vec();
        f.extend_from_slice(json.as_bytes());
        f
    }

    fn sealed(f: &Fake) -> Sealed {
        seal(f, true, true).unwrap()
    }

    #[test]
    fn bound_after_retries_emits_restored_bound_launches_in_order() {
        let mut f = Fake::new();
        f.dials.push_back(Err(io::ErrorKind::ConnectionRefused.into()));
        f.dials.push_back(Err(io::ErrorKind::ConnectionRefused.into()));
        f.dials.push_back(Ok(frame(&body(""))));
        let s = sealed(&f);
        let mut facts = Vec::new();
        let id = run(&mut f, Timers::default(), 1_000, &s, || Ok("d".repeat(64)), &mut |x| {
            facts.push(x)
        })
        .unwrap();
        assert_eq!(f.dial_count, 3);
        assert_eq!(f.now, 1_000 + 2 * BIND_RETRY_MS);
        assert_eq!(id.agent, "local/agent-7");
        assert_eq!(id.settings["episodes"], "3");
        assert_eq!(f.reseeded, Some([0x0au8; 32]));
        assert_eq!(facts[0], WaitFact::Restored { generation: 1 });
        let WaitFact::Bound { boot_id, random_sample, realtime_s } = &facts[1] else {
            panic!("{facts:?}")
        };
        assert_eq!(boot_id.len(), 36);
        assert_eq!(&boot_id[14..15], "4");
        assert_eq!(Some(boot_id), f.boot_id.as_ref());
        assert_eq!(random_sample.len(), 64);
        assert_eq!(*realtime_s, 1_700_000_000);
        assert_eq!(facts[2], WaitFact::Launches { digest: "d".repeat(64) });
        assert_eq!(facts.len(), 3);
    }

    #[test]
    fn bind_wait_runs_from_entry_not_resume() {
        let mut f = Fake::new();
        f.now = 61_000; // resumed after the template sat in template-wait since 1 s
        let r = wait_bind(&mut f, Timers::default(), 1_000);
        assert!(matches!(r, Err(WaitEnd::NoBind)));
        assert_eq!(f.dial_count, 0);
        assert_eq!(WaitEnd::NoBind.to_string(), "no bind");
    }

    #[test]
    fn no_dial_succeeds_ends_with_no_bind_at_the_deadline() {
        let mut f = Fake::new();
        let t = Timers { bind_wait_s: 1, bind_retry_ms: 250 };
        assert!(matches!(wait_bind(&mut f, t, 1_000), Err(WaitEnd::NoBind)));
        assert_eq!(f.now, 2_000);
        assert_eq!(f.dial_count, 4);
    }

    #[test]
    fn no_fork_notification_is_a_failed_restore() {
        let mut f = Fake::new();
        f.fork_at = None;
        f.dials.push_back(Ok(frame(&body(""))));
        let s = sealed(&f);
        let mut facts = Vec::new();
        let r =
            run(&mut f, Timers::default(), 1_000, &s, || Ok(String::new()), &mut |x| facts.push(x));
        assert_eq!(r, Err(WaitEnd::Refused("no VMGenID fork notification".into())));
        assert!(facts.is_empty());
        assert!(f.reseeded.is_none(), "no reseed without the notification");
    }

    #[test]
    fn late_notification_within_two_seconds_is_accepted() {
        let mut f = Fake::new();
        f.fork_at = Some(f.now + 1_500);
        f.dials.push_back(Ok(frame(&body(""))));
        let s = sealed(&f);
        assert!(
            run(&mut f, Timers::default(), 1_000, &s, || Ok(String::new()), &mut |_| {}).is_ok()
        );
    }

    #[test]
    fn clock_and_manifest_readback_refuse() {
        let mut f = Fake::new();
        f.clock_skew_s = 2;
        f.dials.push_back(Ok(frame(&body(""))));
        let s = sealed(&f);
        let r = run(&mut f, Timers::default(), 1_000, &s, || Ok(String::new()), &mut |_| {});
        assert_eq!(r, Err(WaitEnd::Refused("clock readback".into())));
        let mut f = Fake::new();
        f.dials.push_back(Ok(frame(&body(""))));
        let s = sealed(&f);
        let r = run(&mut f, Timers::default(), 1_000, &s, || Err("digest".into()), &mut |_| {});
        assert_eq!(r, Err(WaitEnd::Refused("launch manifest: digest".into())));
    }

    #[test]
    fn a_connected_bad_message_never_retries() {
        for bad in [
            frame(&body(r#","extra":1"#)),
            frame(&body("").replace(r#""v":1"#, r#""v":2"#)),
            frame(&body("").replace("episodes", "agent")),
            frame(&body("").replace(SEED, &SEED[..62])),
            frame(&body("").replace(SEED, &SEED.to_uppercase())),
            frame(&body("").replace("local/agent-7", "a b")),
            frame(&body("").replace(r#""episodes":"3""#, r#""episodes":"3","episodes":"4""#)),
            frame(&format!("{} ", body(""))[..]).into_iter().chain(*b"x").collect(),
            [frame(&body("")), frame(&body(""))].concat(),
            (5000u32).to_be_bytes().to_vec(),
            0u32.to_be_bytes().to_vec(),
            vec![0, 0],
        ] {
            let mut f = Fake::new();
            f.dials.push_back(Ok(bad.clone()));
            f.dials.push_back(Ok(frame(&body(""))));
            let r = wait_bind(&mut f, Timers::default(), 1_000);
            assert!(matches!(r, Err(WaitEnd::Refused(_))), "{:?}", String::from_utf8_lossy(&bad));
            assert_eq!(f.dial_count, 1);
        }
    }

    #[test]
    fn seal_refuses_without_vmgenid_or_with_a_cohort() {
        let mut f = Fake::new();
        f.vmgenid = false;
        assert!(seal(&f, true, true).is_err());
        let mut f = Fake::new();
        f.cohort = false;
        assert!(seal(&f, true, true).is_err());
        let f = Fake::new();
        assert!(seal(&f, false, true).is_err());
        assert!(seal(&f, true, false).is_err());
        assert!(seal(&f, true, true).unwrap().vmgenid_bound);
    }

    #[test]
    fn seed_is_redacted() {
        let b = parse_bind(body("").as_bytes()).unwrap();
        let d = format!("{b:?}");
        assert!(!d.contains(SEED) && d.contains("<redacted>"));
    }
}
