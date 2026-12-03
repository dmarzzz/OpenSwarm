//! Confinement probe counts: one [`ProbeSummary`] for the terminal (`openswarm run`) and
//! `report.md`, computed by one function from the same `probes.jsonl` records. The native
//! controller has no `probes.jsonl`: it counts root's probe facts per guest in a [`ProbeLedger`]
//! and merges each guest's [`ProbeLedger::summary`] into the one summary its lines and
//! `controller.json` both show.
//!
//! A probe record is passed, skipped or failed ([`ProbeOutcome::of`]). A skipped probe ran no
//! check: the process provider reports every guest probe skipped, and the host's gateway probe is
//! skipped in a run with no gateway. Neither is a pass, and no text built here calls a run whose
//! probes were skipped "passed".
//!
//! The wire fact (`Fact::Probe { ok, detail }`) carries no typed skip: a skip is `ok: true` with a
//! detail that starts with `skipped`. That detail is reported by whoever sent the probe, so a
//! guest can call a probe skipped. A skip therefore never admits anything: under an isolating
//! provider (`firecracker`, `apple`) a guest's [`ProbeLedger`] must hold every probe of its
//! required set ([`openswarm_proto::probes`]) passed, and a skipped one is refused like a missing
//! one ([`ProbeLedger::check`]). A typed skip on the wire is follow-up work.
//!
//! The required-set check is fail closed: a required probe missing, skipped or failed, a probe
//! reported twice with different outcomes, and a probe name outside the required set all refuse
//! the guest. An unknown name is refused rather than ignored because the guest and the host take
//! their lists from the same constant: a name the host does not know means the guest image and
//! the host binary disagree, and neither side's claim about confinement can then be read.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::Path,
};

use anyhow::Result;
use openswarm_proto::probes::{required_for, GuestKind};
use serde_json::Value;

/// The detail prefix that marks a probe skipped (with `ok: true`).
pub const SKIP_PREFIX: &str = "skipped";
/// The most distinct skip reasons kept; the rest are counted under [`ProbeSummary::other_reasons`].
const MAX_REASONS: usize = 8;
/// The most distinct skip reasons shown in the one-line form.
const SHOWN_REASONS: usize = 3;
/// The longest skip reason kept, in characters.
const REASON_CHARS: usize = 60;
/// The most distinct probe names one [`ProbeLedger`] keeps; a guest reports 20 or 26.
const MAX_LEDGER: usize = 64;
/// The longest probe name a [`ProbeLedger`] keeps, in bytes; every required name is shorter.
const MAX_NAME: usize = 64;
/// The most names of each kind a [`RequiredProbesError`] lists.
const LISTED: usize = 8;

/// What one probe record shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// The check ran and held.
    Passed,
    /// No check ran (`ok: true`, detail starting with [`SKIP_PREFIX`]).
    Skipped,
    /// The check ran and failed, or the record has no `ok: true`.
    Failed,
}

impl ProbeOutcome {
    /// Classify one probe: anything but `ok: true` failed; `ok: true` with a detail starting
    /// with [`SKIP_PREFIX`] was skipped; otherwise it passed.
    pub fn of(ok: Option<bool>, detail: &str) -> Self {
        match ok {
            Some(true) if detail.starts_with(SKIP_PREFIX) => Self::Skipped,
            Some(true) => Self::Passed,
            _ => Self::Failed,
        }
    }

    /// Classify one `probes.jsonl` record (its `ok` and `detail`).
    pub fn of_record(record: &Value) -> Self {
        Self::of(record["ok"].as_bool(), record["detail"].as_str().unwrap_or(""))
    }
}

/// Passed, skipped and failed probe counts, with why probes were skipped. Serialized as evidence
/// (the native controller's `controller.json`) with these field names.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ProbeSummary {
    /// Probes whose check ran and held.
    pub passed: u64,
    /// Probes that ran no check.
    pub skipped: u64,
    /// Probes that failed.
    pub failed: u64,
    /// Skip reasons (the detail after `skipped: `, cut to 60 characters, control characters as
    /// spaces) and how many probes gave each; at most 8 distinct reasons.
    pub skip_reasons: BTreeMap<String, u64>,
    /// Skipped probes whose reason did not fit in `skip_reasons`.
    pub other_reasons: u64,
    /// Required probes (an isolating provider's, per guest) that no record reported.
    pub missing: u64,
    /// Whether a required set applied ([`ProbeSummary::for_run`] under `firecracker` or
    /// `apple`): only then is `missing` meaningful and shown.
    pub required: bool,
}

impl ProbeSummary {
    /// The summary of `probes.jsonl` records (each with `ok` and `detail`).
    pub fn from_records<'a>(records: impl IntoIterator<Item = &'a Value>) -> Self {
        let mut s = Self::default();
        for r in records {
            s.add(r["ok"].as_bool(), r["detail"].as_str().unwrap_or(""));
        }
        s
    }

    /// The summary of a run's `probes.jsonl` (a missing file: no probes), through the report's
    /// lenient reader ([`crate::read_jsonl`]).
    pub fn read(path: &Path) -> Result<Self> {
        let records: Vec<Value> = crate::read_jsonl(path)?;
        Ok(Self::from_records(&records))
    }

    /// The summary of a run's `probes.jsonl` with the required probes of its sandbox kind
    /// counted as missing per agent guest ([`ProbeSummary::for_run`]). `spec.toml` is read from
    /// the same run directory; an unreadable spec applies no required set.
    pub fn read_run(run: &Path) -> Result<Self> {
        let records: Vec<Value> = crate::read_jsonl(&run.join(crate::files::PROBES))?;
        let spec = std::fs::read_to_string(run.join(crate::files::SPEC))
            .ok()
            .and_then(|t| openswarm_proto::spec::SwarmSpec::from_toml(&t).ok())
            .and_then(|s| serde_json::to_value(s).ok())
            .unwrap_or(Value::Null);
        Ok(Self::for_run(&records, &spec))
    }

    /// The summary of a local run's `probes.jsonl` records under its spec (as JSON). Under an
    /// isolating sandbox kind every agent guest (`agent-1` to `agent-N`) owes the agent guest's
    /// required set: each required name with no record from that agent counts as missing. A
    /// host-origin record (`origin` set) never satisfies a guest's probe.
    pub fn for_run(records: &[Value], spec: &Value) -> Self {
        let mut s = Self::from_records(records);
        let kind = spec["sandbox"]["kind"].as_str().unwrap_or("");
        let Some(required) = required_for(kind, GuestKind::Agent) else { return s };
        s.required = true;
        let count = spec["agents"]["count"].as_u64().unwrap_or(0);
        for i in 1..=count {
            let agent = format!("agent-{i}");
            let reported: BTreeSet<&str> = records
                .iter()
                .filter(|r| r.get("origin").is_none())
                .filter(|r| r["agent"].as_str().map(short) == Some(agent.as_str()))
                .filter_map(|r| r["name"].as_str())
                .collect();
            s.missing += required.clone().filter(|n| !reported.contains(n)).count() as u64;
        }
        s
    }

    /// Count one probe; returns how it was classified.
    pub fn add(&mut self, ok: Option<bool>, detail: &str) -> ProbeOutcome {
        let outcome = ProbeOutcome::of(ok, detail);
        match outcome {
            ProbeOutcome::Passed => self.passed += 1,
            ProbeOutcome::Failed => self.failed += 1,
            ProbeOutcome::Skipped => {
                self.skipped += 1;
                self.count_reason(reason(detail), 1);
            }
        }
        outcome
    }

    /// Add `other`'s counts to these (one guest's to a run's): skip reasons merge under the same
    /// bound, and a required set applies when it applied to either.
    pub fn merge(&mut self, other: &Self) {
        self.passed += other.passed;
        self.skipped += other.skipped;
        self.failed += other.failed;
        self.missing += other.missing;
        self.required |= other.required;
        self.other_reasons += other.other_reasons;
        for (reason, n) in &other.skip_reasons {
            self.count_reason(reason.clone(), *n);
        }
    }

    /// Count `n` skips under `reason`, or under `other_reasons` once 8 reasons are kept.
    fn count_reason(&mut self, reason: String, n: u64) {
        if let Some(c) = self.skip_reasons.get_mut(&reason) {
            *c += n;
        } else if self.skip_reasons.len() < MAX_REASONS {
            self.skip_reasons.insert(reason, n);
        } else {
            self.other_reasons += n;
        }
    }

    /// Every probe counted.
    pub fn total(&self) -> u64 {
        self.passed + self.skipped + self.failed
    }
}

/// `probes: P passed, S skipped (n reason, ...), F failed`.
impl fmt::Display for ProbeSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "probes: {} passed, {} skipped", self.passed, self.skipped)?;
        if self.skipped > 0 {
            let mut by_count: Vec<(&String, &u64)> = self.skip_reasons.iter().collect();
            by_count.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
            let mut parts: Vec<String> =
                by_count.iter().take(SHOWN_REASONS).map(|(r, n)| format!("{n} {r}")).collect();
            let rest =
                self.skipped - by_count.iter().take(SHOWN_REASONS).map(|(_, n)| **n).sum::<u64>();
            if rest > 0 {
                parts.push(format!("{rest} other"));
            }
            write!(f, " ({})", parts.join(", "))?;
        }
        write!(f, ", {} failed", self.failed)?;
        if self.required {
            write!(f, ", {} missing", self.missing)?;
        }
        Ok(())
    }
}

/// The last segment of a record's agent (`local/agent-1` is `agent-1`).
fn short(agent: &str) -> &str {
    agent.rsplit('/').next().unwrap_or(agent)
}

/// One guest's probe records by name, kept for the required-set check ([`ProbeLedger::check`]),
/// and every record counted ([`ProbeLedger::summary`]). Bounded: at most 64 distinct names of at
/// most 64 bytes; anything past that is counted, and counts as an unknown probe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeLedger {
    seen: BTreeMap<String, ProbeOutcome>,
    /// Every record, counted as [`ProbeSummary::add`] counts a `probes.jsonl` line.
    counts: ProbeSummary,
    /// Names reported more than once with different outcomes.
    conflicting: BTreeSet<String>,
    /// Records not kept: past [`MAX_LEDGER`] names, or a name over [`MAX_NAME`] bytes.
    dropped: u64,
}

impl ProbeLedger {
    /// Record one probe; returns how it was classified. The same name with the same outcome
    /// again is one record; with a different outcome it is a conflict.
    pub fn record(&mut self, name: &str, ok: Option<bool>, detail: &str) -> ProbeOutcome {
        let outcome = self.counts.add(ok, detail);
        if let Some(prior) = self.seen.get(name) {
            if *prior != outcome {
                self.conflicting.insert(name.to_string());
            }
        } else if name.len() > MAX_NAME || self.seen.len() >= MAX_LEDGER {
            self.dropped += 1;
        } else {
            self.seen.insert(name.to_string(), outcome);
        }
        outcome
    }

    /// Every distinct name recorded (at most 64).
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// Whether nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty() && self.dropped == 0
    }

    /// This guest's [`ProbeSummary`] against the set it owes: every record counted (a repeat
    /// too, as a `probes.jsonl` line would be), and each `required` name it holds no record of
    /// counted as missing. A required name the ledger's bound dropped counts as missing.
    pub fn summary<'a>(&self, required: impl IntoIterator<Item = &'a str>) -> ProbeSummary {
        let mut s = self.counts.clone();
        s.required = true;
        s.missing = required.into_iter().filter(|n| !self.seen.contains_key(*n)).count() as u64;
        s
    }

    /// `Ok` only when every `required` probe was reported exactly once (or repeated with the same
    /// outcome) and passed, and nothing else was reported. Otherwise the typed refusal names the
    /// probes that were missing, skipped, failed, conflicting or unknown (boxed: it carries five
    /// lists).
    pub fn check<'a>(
        &self,
        required: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), Box<RequiredProbesError>> {
        let mut e = RequiredProbesError::default();
        let required: BTreeSet<&str> = required.into_iter().collect();
        for name in &required {
            match self.seen.get(*name) {
                None => e.missing.push(name.to_string()),
                Some(ProbeOutcome::Skipped) => e.skipped.push(name.to_string()),
                Some(ProbeOutcome::Failed) => e.failed.push(name.to_string()),
                Some(ProbeOutcome::Passed) => {}
            }
        }
        e.conflicting = self.conflicting.iter().cloned().collect();
        e.unknown =
            self.seen.keys().filter(|n| !required.contains(n.as_str())).map(|n| shown(n)).collect();
        e.unknown_dropped = self.dropped;
        if e.is_empty() {
            Ok(())
        } else {
            Err(Box::new(e))
        }
    }
}

/// A guest became ready without its required probe set passed: the refusal names each probe.
/// Every list is sorted; a guest-supplied name is shown bounded and on one line.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct RequiredProbesError {
    /// Required probes with no record.
    pub missing: Vec<String>,
    /// Required probes reported skipped (no check ran).
    pub skipped: Vec<String>,
    /// Required probes reported failed.
    pub failed: Vec<String>,
    /// Probes reported more than once with different outcomes.
    pub conflicting: Vec<String>,
    /// Probes outside the required set.
    pub unknown: Vec<String>,
    /// Records past the ledger's bound, counted as unknown.
    pub unknown_dropped: u64,
}

impl RequiredProbesError {
    fn is_empty(&self) -> bool {
        self.missing.is_empty() &&
            self.skipped.is_empty() &&
            self.failed.is_empty() &&
            self.conflicting.is_empty() &&
            self.unknown.is_empty() &&
            self.unknown_dropped == 0
    }
}

impl std::error::Error for RequiredProbesError {}

/// `required probes not passed: N missing (a, b), N skipped (c), ...`.
impl fmt::Display for RequiredProbesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "required probes not passed:")?;
        let mut first = true;
        for (what, names, more) in [
            ("missing", &self.missing, 0),
            ("skipped", &self.skipped, 0),
            ("failed", &self.failed, 0),
            ("conflicting", &self.conflicting, 0),
            ("unknown", &self.unknown, self.unknown_dropped),
        ] {
            let n = names.len() as u64 + more;
            if n == 0 {
                continue;
            }
            let mut listed: Vec<String> = names.iter().take(LISTED).map(|s| shown(s)).collect();
            let rest = n - listed.len() as u64;
            if rest > 0 {
                listed.push(format!("{rest} more"));
            }
            let sep = if first { " " } else { "; " };
            first = false;
            write!(f, "{sep}{n} {what} ({})", listed.join(", "))?;
        }
        Ok(())
    }
}

/// A probe name as shown: at most [`REASON_CHARS`] characters, control, whitespace and `|`
/// characters as spaces, format characters dropped (the same treatment as a skip reason).
fn shown(name: &str) -> String {
    name.chars()
        .filter(|c| !is_format(*c))
        .map(|c| if c == '|' || c.is_control() || c.is_whitespace() { ' ' } else { c })
        .take(REASON_CHARS)
        .collect()
}

/// The reason in a skip detail, bounded and on one line. Control characters, whitespace (a
/// no-break space, line and paragraph separators) and `|` become plain spaces; format characters
/// (bidi overrides, zero-width, tags) are dropped, so a sender cannot reorder or hide text on the
/// terminal or in `report.md`, and the host's printable check accepts the line.
fn reason(detail: &str) -> String {
    let r = detail[SKIP_PREFIX.len()..].trim_start_matches([':', ' ']);
    let r: String = r
        .chars()
        .filter(|c| !is_format(*c))
        .map(|c| if c == '|' || c.is_control() || c.is_whitespace() { ' ' } else { c })
        .take(REASON_CHARS)
        .collect();
    let r = r.trim();
    if r.is_empty() {
        "no reason given".to_string()
    } else {
        r.to_string()
    }
}

/// Unicode general category Cf (format), as of Unicode 16: the standard library has no category
/// lookup and the workspace carries no Unicode tables.
fn is_format(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD |
            0x0600..=0x0605 |
            0x061C |
            0x06DD |
            0x070F |
            0x0890..=0x0891 |
            0x08E2 |
            0x180E |
            0x200B..=0x200F |
            0x202A..=0x202E |
            0x2060..=0x2064 |
            0x2066..=0x206F |
            0xFEFF |
            0xFFF9..=0xFFFB |
            0x110BD |
            0x110CD |
            0x13430..=0x1343F |
            0x1BCA0..=0x1BCA3 |
            0x1D173..=0x1D17A |
            0xE0001 |
            0xE0020..=0xE007F
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const PROCESS: &str = "skipped: process provider: no confinement";

    fn records(ok_detail: &[(bool, &str)]) -> Vec<Value> {
        ok_detail.iter().map(|(ok, d)| json!({"ok": ok, "detail": d, "name": "x"})).collect()
    }

    #[test]
    fn all_skipped_is_never_passed() {
        let mut r = records(&[(true, PROCESS); 14]);
        r.push(json!({"ok": true, "detail": "skipped: no gateway in this run"}));
        let s = ProbeSummary::from_records(&r);
        assert_eq!((s.passed, s.skipped, s.failed), (0, 15, 0));
        assert_eq!(
            s.to_string(),
            "probes: 0 passed, 15 skipped (14 process provider: no confinement, 1 no gateway in \
             this run), 0 failed"
        );
    }

    #[test]
    fn mixed_counts_each_kind() {
        let s = ProbeSummary::from_records(&records(&[
            (true, "edge refused: 403"),
            (true, "no route"),
            (true, PROCESS),
        ]));
        assert_eq!((s.passed, s.skipped, s.failed, s.total()), (2, 1, 0, 3));
        let all = ProbeSummary::from_records(&records(&[(true, "no route"); 3]));
        assert_eq!(all.to_string(), "probes: 3 passed, 0 skipped, 0 failed");
    }

    #[test]
    fn one_failed_and_missing_ok_fail() {
        let mut r =
            records(&[(true, "no route"), (false, "connected to 1.1.1.1"), (true, PROCESS)]);
        // a record with no `ok`, or `ok: false` that says skipped, is a failure, never a skip
        r.push(json!({"detail": "skipped: process provider"}));
        r.push(json!({"ok": false, "detail": "skipped: claims a skip"}));
        let s = ProbeSummary::from_records(&r);
        assert_eq!((s.passed, s.skipped, s.failed), (1, 1, 3));
        assert_eq!(
            s.to_string(),
            "probes: 1 passed, 1 skipped (1 process provider: no confinement), 3 failed"
        );
    }

    #[test]
    fn no_probes_counts_nothing() {
        let s = ProbeSummary::default();
        assert_eq!(s.to_string(), "probes: 0 passed, 0 skipped, 0 failed");
    }

    #[test]
    fn reasons_are_bounded_and_on_one_line() {
        let details: Vec<String> =
            (0..20).map(|i| format!("skipped: {i}|\n{}", "y".repeat(200))).collect();
        let mut s = ProbeSummary::default();
        for d in &details {
            assert_eq!(s.add(Some(true), d), ProbeOutcome::Skipped);
        }
        assert_eq!(s.skip_reasons.len(), MAX_REASONS);
        assert_eq!(s.other_reasons, 20 - MAX_REASONS as u64);
        assert!(s.skip_reasons.keys().all(|r| r.chars().count() <= REASON_CHARS));
        let line = s.to_string();
        assert!(!line.contains('\n') && !line.contains('|'));
        assert!(line.contains("17 other"), "{line}");
        assert_eq!(reason("skipped"), "no reason given");
        // bidi overrides, zero-width and tag characters are dropped, not shown
        assert_eq!(
            reason("skipped: a\u{202E}b\u{200B}c\u{2066}d\u{FEFF}\u{E0041}e\u{00AD}"),
            "abcde"
        );
        assert_eq!(reason("skipped: \u{202E}\u{200F}"), "no reason given");
        // a no-break space and a line separator become plain spaces
        assert_eq!(reason("skipped: no\u{00A0}kvm\u{2028}here"), "no kvm here");
        assert_eq!(shown("agent/x\u{00A0}y"), "agent/x y");
    }

    fn ledger(names: impl IntoIterator<Item = &'static str>, detail: &str) -> ProbeLedger {
        let mut l = ProbeLedger::default();
        for n in names {
            l.record(n, Some(true), detail);
        }
        l
    }

    #[test]
    fn a_complete_passed_set_is_accepted() {
        for g in [GuestKind::Agent, GuestKind::World] {
            let l = ledger(g.required(), "held");
            assert_eq!(l.len(), g.required().count());
            assert_eq!(l.check(g.required()), Ok(()));
        }
    }

    #[test]
    fn a_missing_required_probe_is_named() {
        let req = GuestKind::Agent.required();
        let l = ledger(req.clone().filter(|n| *n != "agent/seccomp-on"), "held");
        let e = l.check(req.clone()).unwrap_err();
        assert_eq!(e.missing, ["agent/seccomp-on"]);
        assert!(e.skipped.is_empty() && e.failed.is_empty() && e.unknown.is_empty());
        assert_eq!(e.to_string(), "required probes not passed: 1 missing (agent/seccomp-on)");
        // nothing at all: every one is missing, listed to 8 then counted
        let e = ProbeLedger::default().check(req).unwrap_err();
        assert_eq!(e.missing.len(), 26);
        assert!(e.to_string().ends_with(", 18 more)"), "{e}");
    }

    #[test]
    fn a_skipped_or_failed_required_probe_is_refused() {
        let req = GuestKind::World.required();
        let mut l = ledger(req.clone().filter(|n| *n != "root/yama"), "held");
        l.record("root/yama", Some(true), "skipped: not this kernel");
        let e = l.check(req.clone()).unwrap_err();
        assert_eq!((e.skipped.as_slice(), e.missing.len()), (&["root/yama".to_string()][..], 0));
        let mut l = ledger(req.clone().filter(|n| *n != "root/yama"), "held");
        l.record("root/yama", Some(false), "ptrace_scope 0");
        assert_eq!(l.check(req).unwrap_err().failed, ["root/yama"]);
    }

    #[test]
    fn a_repeat_is_one_record_and_a_conflicting_repeat_is_refused() {
        let req = GuestKind::Agent.required();
        let mut l = ledger(req.clone(), "held");
        l.record("root/no-dns", Some(true), "held again");
        assert_eq!(l.check(req.clone()), Ok(()));
        l.record("root/no-dns", Some(true), "skipped: second thoughts");
        let e = l.check(req).unwrap_err();
        assert_eq!(e.conflicting, ["root/no-dns"]);
        assert!(e.to_string().contains("1 conflicting (root/no-dns)"), "{e}");
    }

    #[test]
    fn an_unknown_probe_is_refused_and_bounded() {
        let req = GuestKind::Agent.required();
        let mut l = ledger(req.clone(), "held");
        l.record("agent/extra\u{202E}\n", Some(true), "held");
        let e = l.check(req.clone()).unwrap_err();
        assert_eq!(e.unknown, ["agent/extra "]);
        // a world guest's set is not an agent guest's
        let w = ledger(GuestKind::World.required(), "held");
        let e = w.check(req.clone()).unwrap_err();
        assert!(e.unknown.contains(&"root/no-edge".to_string()), "{e}");
        assert!(e.missing.contains(&"agent/no-signal-runner".to_string()), "{e}");
        // past the bound, names are counted, never kept
        let mut l = ledger(req.clone(), "held");
        let long = "x".repeat(MAX_NAME + 1);
        l.record(&long, Some(true), "held");
        for i in 0..100 {
            l.record(&format!("agent/x{i}"), Some(true), "held");
        }
        assert_eq!(l.len(), MAX_LEDGER);
        let e = l.check(req).unwrap_err();
        assert_eq!(e.unknown.len() as u64 + e.unknown_dropped, 101);
        assert!(e.to_string().contains("101 unknown"), "{e}");
    }

    #[test]
    fn a_ledger_counts_every_record_and_its_missing_required_names() {
        let req = GuestKind::World.required();
        let mut l = ledger(req.clone().skip(2), "held");
        l.record("root/yama", Some(true), "held again");
        l.record("agent/no-vsock", Some(false), "vsock open");
        let s = l.summary(req.clone());
        // the repeat is a second record, as a second `probes.jsonl` line would be
        assert_eq!((s.passed, s.skipped, s.failed, s.missing, s.required), (19, 0, 1, 2, true));
        assert_eq!(s.to_string(), "probes: 19 passed, 0 skipped, 1 failed, 2 missing");
        let mut run = ProbeSummary::default();
        run.merge(&s);
        let mut skips = ProbeLedger::default();
        skips.record("root/no-dns", Some(true), "skipped: not here");
        run.merge(&skips.summary(GuestKind::Agent.required()));
        assert_eq!((run.passed, run.skipped, run.failed, run.missing), (19, 1, 1, 27));
        assert_eq!(run.skip_reasons.get("not here"), Some(&1));
        let v = serde_json::to_value(&run).unwrap();
        assert_eq!((v["passed"].as_u64(), v["missing"].as_u64()), (Some(19), Some(27)));
    }

    #[test]
    fn missing_is_counted_per_agent_under_an_isolating_kind_only() {
        let spec = |kind: &str| json!({"sandbox": {"kind": kind}, "agents": {"count": 2}});
        let mut r: Vec<Value> = GuestKind::Agent
            .required()
            .map(|n| json!({"agent": "agent-1", "name": n, "ok": true, "detail": "held"}))
            .collect();
        r.extend(
            GuestKind::Agent
                .required()
                .skip(1)
                .map(|n| json!({"agent": "agent-2", "name": n, "ok": true, "detail": "held"})),
        );
        // a host-origin record never stands in for the guest's own
        r.push(json!({"agent": "agent-2", "name": "root/no-iface", "ok": true, "origin": "host"}));
        let s = ProbeSummary::for_run(&r, &spec("apple"));
        assert_eq!((s.passed, s.missing, s.required), (52, 1, true));
        assert_eq!(s.to_string(), "probes: 52 passed, 0 skipped, 0 failed, 1 missing");
        let s = ProbeSummary::for_run(&r, &spec("process"));
        assert_eq!((s.missing, s.required), (0, false));
        assert!(!s.to_string().contains("missing"));
    }
}
