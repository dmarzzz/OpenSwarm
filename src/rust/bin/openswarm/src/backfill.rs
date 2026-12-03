//! `openswarm archive backfill`: archive runs recorded before the archive existed (RM-0006 AR-11,
//! ADR-0006), as normal archived runs under the archive contract
//! (`src/docs/specs/ARCHIVE_CONTRACT.md`).
//!
//! Per run directory, in order:
//!
//! 1. **Find the record.** A target run's directory (`<project>/runs/<id>/`, with `run.json`) holds
//!    the host's export, and the record is `export/tree/var/lib/openswarm/<id>/`; its host key is
//!    `run.json`'s `target` and `lease`. Any other directory is the record itself (a development
//!    run, or a native record copied off its host), on this machine's `dev` host key.
//! 2. **Refuse a run in flight**: a target run whose `run.json` `state` is not an end state
//!    ([`END_STATES`]), or whose lease is the project's current `up` lease in its target state
//!    (`<state>/projects/<name>-<hash>/targets/<target>/target.json`, the host workflow's
//!    `state_dir`).
//! 3. **Skip without asking anyone** a run that opted out (`run.json` `archive.state` is
//!    `opted-out`, or the plan's `archive.enabled` is false), and, unless `--recheck`, one whose
//!    own push or an earlier backfill was accepted (a `push.json` or `backfill.json` with notice
//!    202 or 409).
//! 4. **Build the bundle** in a staging copy of the record (the original is never written): the
//!    copy leaves out `live/` and `archive/`, then the collector's `--once` pass rebuilds `live/`
//!    and writes `archive/bundle.tar.zst` ([`openswarm_collector::run`] with archiving on). A
//!    record the collector cannot seal (no manifest, no `public/seal.json`) has no bundle and is
//!    reported, never packed partial.
//! 5. **The rid** is the bundle's: the plan's ULID, or `imp-<digest>` for a run recorded before
//!    rids were minted (`openswarm_record::rid`), the contract's identity for such a run. It is a
//!    pure function of the record, so a second backfill of the same record names the same run; no
//!    new ULID is minted, which would need a rewritten plan and break the record's digests. A
//!    bundle whose rid differs from the one the run's own state names is refused.
//! 6. **Ask the gate** (§5.4) once per host key. A rid it knows in any state but `dead` (its
//!    `states`, else its `secured` list) is skipped: a rebuilt bundle is not byte-identical, so a
//!    re-push would overwrite a run the service is still verifying.
//! 7. **Register** the host (§5.1, no `address`: nothing can pull from a backfilled host), **ask a
//!    grant** (§5.2), **push** and send the sealed notice (§5.3) with `backfill: {source, host}`:
//!    `source` is `<project>/runs/<id>`, never an absolute path, and `host` the machine name the
//!    controller registers. After a 202 or 409, a target host is **retired** (`PATCH ... gone`)
//!    only when OpenSwarm's own teardown readback for that lease is on file (a `history` entry with
//!    `reprobe.gone` and `plugin_claim.verified`); otherwise it stays `up`, and the line says so.
//! 8. **Record** `archive/backfill.json` in the run directory: the rid, the host key, the source,
//!    this machine, whether the host was retired and the push receipt. It is the one file the
//!    backfill writes outside its staging directory.
//!
//! `--plan` does steps 1 to 5 and makes no network call. One line per run: `rid  state  bytes
//! source`.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{anyhow, Context as _, Result};
use openswarm_collector::bundle;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::archive::{self, Archive, HostKey};

/// The backfill receipt, `<run dir>/archive/backfill.json`.
pub const RECEIPT: &str = "backfill.json";
/// Its schema.
pub const SCHEMA: &str = "openswarm.archive-backfill/1";
/// Where a target run's export holds the run's record, under `export/tree/`.
const EXPORT_RUNS: &str = "export/tree/var/lib/openswarm";
/// The record directories the staging copy leaves out: the collector rebuilds both.
const REBUILT: [&str; 2] = [openswarm_collector::collector::LIVE_DIR, bundle::DIR];
/// The `run.json` states a target run ends in (the host workflow's `deploy.py`); any other is a
/// run still in flight.
pub const END_STATES: [&str; 7] =
    ["completed", "failed", "stopped", "interrupted", "inert", "recovered", "gone-with-host"];

/// What `openswarm archive backfill` was asked.
pub struct Opts {
    pub runs: Vec<PathBuf>,
    pub url: Option<String>,
    pub token_env: String,
    pub plan: bool,
    pub recheck: bool,
    pub work: Option<PathBuf>,
}

/// What one pass over the run directories shares.
struct Ctx<'a> {
    work: &'a Path,
    client: Option<&'a Archive>,
    /// The gate's answer per host key, asked once.
    gates: HashMap<String, Value>,
    /// The controller's state root (`OPENSWARM_STATE_DIR`, else `~/.local/state/openswarm`).
    state_root: PathBuf,
    /// Ignore local receipts; the gate decides.
    recheck: bool,
}

/// A run directory's record, as found.
#[derive(Debug)]
struct Found {
    /// The run directory as given, made absolute.
    dir: PathBuf,
    /// The record the collector reads.
    record: PathBuf,
    source_name: String,
    host: HostKey,
    kit: Option<String>,
    started_at: Option<String>,
    /// The rid the run's own state names.
    rid: Option<String>,
    /// For a target run: whether OpenSwarm's own teardown readback says its lease is gone.
    /// `None` for a run on this machine.
    gone: Option<bool>,
    /// Why the run is skipped before anything is built.
    skip: Option<&'static str>,
}

/// One run's outcome, printed as one line.
#[derive(Debug, PartialEq, Eq)]
pub struct Line {
    pub rid: String,
    pub state: String,
    pub bytes: Option<u64>,
    pub source: String,
}

impl std::fmt::Display for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = self.bytes.map_or_else(|| "-".to_string(), |b| b.to_string());
        write!(f, "{}  {}  {}  {}", self.rid, self.state, bytes, self.source)
    }
}

/// Whether a push receipt says the service took the run: notice 202, or 409 (already held).
fn accepted(receipt: &Value) -> bool {
    matches!(receipt["notice"].as_u64(), Some(202 | 409))
}

fn read(path: &Path) -> Option<Value> {
    openswarm_collector::source::read_json(path)
}

/// The run directory as `<project>/runs/<id>`: its last three path components, never an absolute
/// path, for the lines, the notice and the receipt.
fn source_of(dir: &Path) -> String {
    let mut parts: Vec<String> = dir
        .components()
        .rev()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .take(3)
        .collect();
    parts.reverse();
    parts.join("/")
}

/// The controller's state root, as the host workflow's `state_dir` finds it.
fn state_root() -> PathBuf {
    std::env::var_os("OPENSWARM_STATE_DIR").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state/openswarm")
    })
}

/// `<root>/projects/<name>-<hash>` for `project`: the host workflow's `state_dir` (`deploy.py`),
/// `name` the resolved directory's name with every byte outside `[A-Za-z0-9_-]` as `-`, at most
/// 40, and `hash` the first 16 hex of the sha256 of the resolved path. `None` when the project
/// cannot be resolved.
fn project_state(root: &Path, project: &Path) -> Option<PathBuf> {
    let real = fs::canonicalize(project).ok()?;
    let text = real.to_str()?;
    let name: String = real
        .file_name()?
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' })
        .take(40)
        .collect();
    let name = if name.is_empty() { "project".to_string() } else { name };
    let hash = hex::encode(Sha256::digest(text.as_bytes()));
    Some(root.join("projects").join(format!("{name}-{}", &hash[..16])))
}

/// The record of `dir` and the host it ran on. An error, worded `impossible: ...` or `refused:
/// ...`, says why it is not backfilled.
fn find(dir: &Path, root: &Path, recheck: bool) -> Result<Found> {
    let dir = std::path::absolute(dir).with_context(|| format!("{}", dir.display()))?;
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut prior = read(&dir.join(bundle::DIR).join(RECEIPT))
        .filter(|r| !recheck && accepted(&r["push"]))
        .map(|_| "skip:backfilled");
    if let Some(state) = read(&dir.join("run.json")) {
        // a target run: the controller's state record beside the host's export
        let id = state["id"].as_str().unwrap_or(&name).to_string();
        let record = dir.join(EXPORT_RUNS).join(&id);
        if !record.is_dir() {
            anyhow::bail!(
                "impossible: no record: run.json without an export at {EXPORT_RUNS}/{id}"
            );
        }
        let run_state = state["state"].as_str().unwrap_or("");
        if !END_STATES.contains(&run_state) {
            anyhow::bail!("refused: in flight: run.json state is {run_state:?}, not an end state");
        }
        let lease = state["lease"]
            .as_str()
            .ok_or_else(|| anyhow!("impossible: run.json names no lease"))?
            .to_string();
        let target = state["target"].as_str().unwrap_or("do").to_string();
        // OpenSwarm's own teardown readback for the lease, from the project's target state
        let target_state = dir
            .parent()
            .filter(|p| p.file_name().is_some_and(|n| n == "runs"))
            .and_then(Path::parent)
            .and_then(|project| project_state(root, project))
            .and_then(|s| read(&s.join("targets").join(&target).join("target.json")));
        let target_state = target_state.unwrap_or(Value::Null);
        if target_state["state"] == "up" && target_state["lease"] == lease.as_str() {
            anyhow::bail!("refused: in flight: lease {lease} is the project's current up lease");
        }
        let gone = target_state["history"].as_array().into_iter().flatten().any(|h| {
            h["lease"] == lease.as_str() &&
                h["reprobe"]["gone"] == true &&
                h["plugin_claim"]["verified"] == true
        });
        let kit = state["kit"].as_str().map(|k| {
            if k.starts_with("sha256:") {
                k.to_string()
            } else {
                format!("sha256:{k}")
            }
        });
        let started_at = state["started_at"].as_f64().map(|s| archive::rfc3339(s.max(0.0) as u64));
        let a = &state["archive"];
        if a["state"] == "opted-out" {
            prior = Some("skip:opted-out");
        } else if prior.is_none() && !recheck && accepted(&a["push"]) {
            prior = Some("skip:pushed");
        }
        return Ok(Found {
            dir,
            record,
            source_name: id,
            host: HostKey { target, lease },
            kit,
            started_at,
            rid: state["rid"].as_str().map(String::from),
            gone: Some(gone),
            skip: prior,
        });
    }
    let plan = read(&dir.join("plan.json")).or_else(|| read(&dir.join("public/plan.json")));
    let sealed = dir.join("manifest.json").is_file() || dir.join("public/seal.json").is_file();
    if plan.is_none() && !sealed {
        anyhow::bail!(
            "impossible: no record: no run.json, plan.json, manifest.json or public/seal.json"
        );
    }
    let plan = plan.unwrap_or(Value::Null);
    if plan["archive"]["enabled"] == false {
        prior = Some("skip:opted-out");
    } else if prior.is_none() &&
        !recheck &&
        read(&dir.join(bundle::DIR).join(archive::PUSH_JSON)).is_some_and(|r| accepted(&r))
    {
        prior = Some("skip:pushed");
    }
    Ok(Found {
        record: dir.clone(),
        dir,
        source_name: name,
        host: HostKey::dev(),
        kit: None,
        started_at: None,
        rid: plan["rid"].as_str().map(String::from),
        gone: None,
        skip: prior,
    })
}

/// Copy `from` to `to`, regular files and directories only (a symlink is not followed and not
/// copied), leaving out [`REBUILT`] at the top.
fn stage(from: &Path, to: &Path) -> Result<()> {
    fn copy(from: &Path, to: &Path, top: bool) -> Result<()> {
        fs::create_dir_all(to).with_context(|| format!("create {}", to.display()))?;
        for e in fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
            let e = e?;
            let kind = e.file_type()?;
            let name = e.file_name();
            if top && REBUILT.iter().any(|r| name == *r) {
                continue;
            }
            if kind.is_dir() {
                copy(&e.path(), &to.join(&name), false)?;
            } else if kind.is_file() {
                fs::copy(e.path(), to.join(&name))
                    .with_context(|| format!("copy {}", e.path().display()))?;
            }
        }
        Ok(())
    }
    if to.exists() {
        fs::remove_dir_all(to).with_context(|| format!("clear {}", to.display()))?;
    }
    copy(from, to, true)
}

/// The bundle of the staged record: the collector's `--once` pass with archiving on (call bodies
/// as the plan's `archive.bodies` says, default true). `(path, rid, size)`.
fn build(staged: &Path) -> Result<(PathBuf, String, u64)> {
    let plan = read(&openswarm_collector::source::plan_path(
        staged,
        openswarm_collector::source::Layout::of(staged),
    ))
    .unwrap_or(Value::Null);
    let bodies = plan["archive"]["bodies"].as_bool().unwrap_or(true);
    let ran = openswarm_collector::run(
        staged,
        None,
        true,
        Duration::from_secs(1),
        openswarm_collector::Archive::On(bundle::Options { bodies }),
    )
    .map_err(|e| anyhow!("collector: {e}"))?;
    let path = ran.bundle.ok_or_else(|| {
        anyhow!("no bundle: the collector found no seal (no manifest.json or public/seal.json)")
    })?;
    let table = bundle::read_table(&path).context("read bundle.json")?;
    let rid = table["rid"].as_str().unwrap_or_default().to_string();
    if !openswarm_record::rid::is_rid(&rid) {
        return Err(anyhow!(
            "no rid: the bundle names {rid:?}, neither a ULID nor imp-<digest> (a record without a \
             plan rid or a manifest)"
        ));
    }
    let size = fs::metadata(&path)?.len();
    Ok((path, rid, size))
}

/// Write `value` to `path` through a temporary file beside it.
fn write_json(path: &Path, value: &Value) -> Result<()> {
    let dir = path.parent().ok_or_else(|| anyhow!("{} has no parent", path.display()))?;
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let tmp = dir.join(format!(".{RECEIPT}.{}.tmp", std::process::id()));
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    fs::write(&tmp, bytes)
        .and_then(|()| fs::rename(&tmp, path))
        .with_context(|| format!("write {}", path.display()))
}

/// Backfill one run directory: everything but the network, then (unless the plan, no client)
/// the gate, the registration, the grant, the push and the retirement.
async fn one(dir: &Path, ctx: &mut Ctx<'_>) -> Line {
    let source = source_of(&std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf()));
    let line = |rid: Option<&str>, state: String, bytes: Option<u64>| Line {
        rid: rid.unwrap_or("-").to_string(),
        state,
        bytes,
        source: source.clone(),
    };
    let found = match find(dir, &ctx.state_root, ctx.recheck) {
        Ok(f) => f,
        Err(e) => return line(None, format!("{e:#}"), None),
    };
    if let Some(skip) = found.skip {
        return line(found.rid.as_deref(), skip.to_string(), None);
    }
    let staged = ctx.work.join(&found.source_name);
    let built = stage(&found.record, &staged).and_then(|()| {
        // the collector is synchronous file work; it runs before any request
        build(&staged)
    });
    let out = match built {
        Err(e) => line(found.rid.as_deref(), format!("impossible: {e:#}"), None),
        Ok((_, rid, _)) if found.rid.as_deref().is_some_and(|r| r != rid) => line(
            found.rid.as_deref(),
            format!("impossible: rid mismatch: the run names {}, its bundle {rid}", {
                found.rid.as_deref().unwrap_or_default()
            }),
            None,
        ),
        Ok((_, rid, size)) => match ctx.client {
            None => line(Some(&rid), "plan".into(), Some(size)),
            Some(a) => {
                let state = push_one(a, &found, &staged, &rid, &source, &mut ctx.gates).await;
                line(Some(&rid), state, Some(size))
            }
        },
    };
    let _ = fs::remove_dir_all(&staged);
    out
}

/// The gate's word for `rid`: `Some(state)` when it knows the run in a state other than `dead`
/// (its `states`, else its `secured` list), so the run is left alone.
fn held(gate: &Value, rid: &str) -> Option<String> {
    match gate["states"].as_object() {
        Some(states) => {
            states.get(rid).and_then(Value::as_str).filter(|s| *s != "dead").map(String::from)
        }
        None => gate["secured"]
            .as_array()
            .is_some_and(|s| s.iter().any(|r| r.as_str() == Some(rid)))
            .then(|| "secured".to_string()),
    }
}

/// The network half of [`one`]: the state word for its line.
async fn push_one(
    a: &Archive,
    found: &Found,
    staged: &Path,
    rid: &str,
    source: &str,
    gates: &mut HashMap<String, Value>,
) -> String {
    let key = found.host.key();
    if !gates.contains_key(&key) {
        match a.has(&found.host).await {
            Ok(v) => {
                gates.insert(key.clone(), v);
            }
            Err(e) => return format!("failed: gate: {e:#}"),
        }
    }
    if let Some(state) = held(&gates[&key], rid) {
        return format!("skip:{state}");
    }
    // the machine name the controller registers (§5.1 `controller`), never a path or address
    let host_name = HostKey::dev().lease;
    let details = json!({
        "region": null,
        "size": null,
        "kit": found.kit,
        "controller": host_name,
        "started_at": found.started_at.clone().unwrap_or_else(|| archive::rfc3339(archive::now_s())),
    });
    if let Err(e) = a.register(&found.host, &details).await {
        return format!("failed: {e:#}");
    }
    let grant = match a.grant(&found.host, rid, &archive::rfc3339(archive::now_s() + 3600)).await {
        Ok(g) => g,
        Err(e) => return format!("failed: {e:#}"),
    };
    let sealed_at = archive::bundle_time(staged);
    let marker = json!({"backfill": {"source": source, "host": host_name}});
    let pushed = archive::push_with(
        a,
        staged,
        &grant,
        rid,
        &found.source_name,
        &found.host,
        sealed_at.as_deref(),
        &marker,
    )
    .await;
    let receipt = match pushed {
        Ok(p) => p.receipt,
        Err(e) => return format!("failed: {e:#}"),
    };
    let mut state = match receipt["notice"].as_u64() {
        Some(202) => "pushed".to_string(),
        Some(409) => "held".to_string(),
        _ => format!("failed: {}", receipt["notice"].as_str().unwrap_or("no notice")),
    };
    // retire the host only on OpenSwarm's own readback (§5.1); never on a guess
    let mut retired = false;
    if accepted(&receipt) {
        match found.gone {
            Some(true) => match a.retire(&found.host).await {
                Ok(()) => {
                    retired = true;
                    state.push_str(" (host gone)");
                }
                Err(e) => state.push_str(&format!(" (host up, retire failed: {e:#})")),
            },
            Some(false) => state.push_str(" (host up, no readback)"),
            None => {}
        }
    }
    let record = json!({
        "schema": SCHEMA,
        "rid": rid,
        "hostKey": found.host.key(),
        "sourceName": found.source_name,
        "source": source,
        "host": host_name,
        "hostRetired": retired,
        "at": archive::rfc3339(archive::now_s()),
        "push": receipt,
    });
    let path = found.dir.join(bundle::DIR).join(RECEIPT);
    if let Err(e) = write_json(&path, &record) {
        eprintln!("openswarm archive backfill: {e:#}");
    }
    state
}

/// `openswarm archive backfill`. Exit 0 when no run failed (pushed, held, skipped, planned,
/// refused or impossible), 1 when a push failed.
pub async fn cli(o: Opts) -> Result<i32> {
    let client = if o.plan {
        None
    } else {
        let url = o.url.clone().ok_or_else(|| anyhow!("--url is required without --plan"))?;
        let token = std::env::var(&o.token_env)
            .ok()
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| anyhow!("{} is not set", o.token_env))?;
        Some(Archive::new(url, token.trim().to_string(), true)?)
    };
    let work = o.work.clone().unwrap_or_else(|| {
        std::env::temp_dir().join(format!("openswarm-backfill-{}", std::process::id()))
    });
    fs::create_dir_all(&work).with_context(|| format!("create {}", work.display()))?;
    let mut ctx = Ctx {
        work: &work,
        client: client.as_ref(),
        gates: HashMap::new(),
        state_root: state_root(),
        recheck: o.recheck,
    };
    let mut failed = false;
    for dir in &o.runs {
        let l = one(dir, &mut ctx).await;
        failed |= l.state.starts_with("failed") || l.state.contains("retire failed");
        println!("{l}");
    }
    if o.work.is_none() {
        let _ = fs::remove_dir_all(&work);
    }
    Ok(i32::from(failed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::tests::Stub;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/openswarm-collector/tests/fixtures")
            .join(name)
    }

    fn copy_tree(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for e in fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                copy_tree(&e.path(), &to.join(e.file_name()));
            } else {
                fs::copy(e.path(), to.join(e.file_name())).unwrap();
            }
        }
    }

    /// A target run `<root>/do/runs/<id>` with `run.json` (`extra` merged in, state `completed`
    /// unless `extra` says otherwise) and, when `record` is given, that fixture as its export.
    fn target(root: &Path, id: &str, extra: Value, record: Option<&str>) -> PathBuf {
        let dir = root.join("do/runs").join(id);
        let mut state = json!({"id": id, "state": "completed", "target": "do", "lease": format!("osw{id}"), "kit": "ab".repeat(32), "started_at": 1_792_161_000.5});
        for (k, v) in extra.as_object().unwrap() {
            state[k] = v.clone();
        }
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("run.json"), state.to_string()).unwrap();
        if let Some(f) = record {
            copy_tree(&fixture(f), &dir.join(EXPORT_RUNS).join(id));
        }
        dir
    }

    /// The `do` project's target state under `state`: `target_state` as its `target.json`.
    fn target_json(state: &Path, project: &Path, target_state: Value) {
        let dir = project_state(state, project).unwrap().join("targets/do");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("target.json"), target_state.to_string()).unwrap();
    }

    /// Six run directories: a development run recorded before rids (no plan, so `imp-<digest>`);
    /// a target run whose export holds a native record and whose lease has a readback on file;
    /// a second one with a plan rid and no readback; a target run that opted out; a target run
    /// whose export predates the native projections (no seal, no bundle); a target run still
    /// running.
    fn runs(root: &Path, state: &Path) -> [PathBuf; 6] {
        let dev = root.join("dev/runs/nanocodex-5-60s");
        copy_tree(&fixture("nanocodex-5-60s"), &dev);
        let native = target(root, "1", json!({}), Some("native-echo-1"));
        let rid = "01K7P8Q4F3ZV8X2J9NBW6T5RCE";
        let unread = target(root, "4", json!({"rid": rid}), Some("native-echo-1"));
        let plan = unread.join(EXPORT_RUNS).join("4/public/plan.json");
        let mut p: Value = serde_json::from_slice(&fs::read(&plan).unwrap()).unwrap();
        p["rid"] = rid.into();
        fs::write(&plan, p.to_string()).unwrap();
        let opted =
            target(root, "2", json!({"archive": {"state": "opted-out"}}), Some("native-echo-1"));
        let old = target(root, "3", json!({}), None);
        fs::create_dir_all(old.join(EXPORT_RUNS).join("3/witness")).unwrap();
        fs::write(old.join(EXPORT_RUNS).join("3/witness/final.json"), "{}").unwrap();
        let running = target(root, "5", json!({"state": "running"}), Some("native-echo-1"));
        target_json(
            state,
            &root.join("do"),
            json!({"state": "down", "lease": "osw4", "history": [
                {"lease": "osw1", "reprobe": {"gone": null}, "plugin_claim": null},
                {"lease": "osw1", "reprobe": {"gone": true}, "plugin_claim": {"verified": true}},
                {"lease": "osw4", "reprobe": {"gone": false}, "plugin_claim": {"verified": true}},
            ]}),
        );
        [dev, native, unread, opted, old, running]
    }

    /// The contract and store requests the stub served so far.
    async fn served(stub: &Stub) -> usize {
        stub.admin("/admin/requests", None).await["requests"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["path"].as_str().is_some_and(|p| !p.starts_with("/admin/")))
            .count()
    }

    fn tree_digest(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    out.push((e.path(), fs::read(e.path()).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    /// The plan: every run's line from the record alone, no request, and no file written in any
    /// run directory. Then the backfill against the stub: the three backfillable runs are pushed
    /// with `backfill: {source, host}` under their own host keys, registered without an
    /// address; the target host with a readback on file is retired, the one without stays up;
    /// the opted-out, the pre-seal and the running runs are not pushed; each pushed run gains
    /// `archive/backfill.json` and nothing else; a second backfill skips them from that receipt,
    /// and one with `--recheck` skips them by the gate's states.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn backfill_plans_pushes_retires_and_skips_what_is_held() {
        let stub = Stub::start("backfill");
        let root = stub.dir.join("src");
        let state_dir = stub.dir.join("state");
        let all = runs(&root, &state_dir);
        let [dev, native, unread, ..] = all.clone();
        let work = stub.dir.join("work");
        let before = tree_digest(&root);
        let ctx = |client, recheck| Ctx {
            work: &work,
            client,
            gates: HashMap::new(),
            state_root: state_dir.clone(),
            recheck,
        };

        let mut c = ctx(None, false);
        let mut plan = Vec::new();
        for d in &all {
            plan.push(one(d, &mut c).await);
        }
        assert_eq!(tree_digest(&root), before, "the plan writes nothing in a run directory");
        assert_eq!(served(&stub).await, 0, "the plan makes no request");
        let dev_rid = plan[0].rid.clone();
        assert!(dev_rid.starts_with("imp-") && openswarm_record::rid::is_rid(&dev_rid), "{plan:?}");
        assert_eq!((plan[0].state.as_str(), plan[1].state.as_str()), ("plan", "plan"));
        assert!(plan[0].bytes.unwrap() > 0);
        assert!(openswarm_record::rid::is_rid(&plan[1].rid), "{plan:?}");
        assert_eq!(
            (plan[2].rid.as_str(), plan[2].state.as_str()),
            ("01K7P8Q4F3ZV8X2J9NBW6T5RCE", "plan")
        );
        assert_eq!(
            (plan[3].rid.as_str(), plan[3].state.as_str(), plan[3].bytes),
            ("-", "skip:opted-out", None)
        );
        assert!(plan[4].state.starts_with("impossible: no bundle"), "{plan:?}");
        assert!(plan[5].state.starts_with("refused: in flight"), "{plan:?}");
        assert_eq!(plan[0].source, "dev/runs/nanocodex-5-60s");
        assert_eq!(plan[1].source, "do/runs/1");

        let a = stub.client();
        let mut c = ctx(Some(&a), false);
        let mut real = Vec::new();
        for d in &all {
            real.push(one(d, &mut c).await);
        }
        assert_eq!(
            real.iter().map(|l| l.state.as_str()).collect::<Vec<_>>(),
            [
                "pushed",
                "pushed (host gone)",
                "pushed (host up, no readback)",
                "skip:opted-out",
                plan[4].state.as_str(),
                plan[5].state.as_str()
            ]
        );
        // the same rid; the bytes are close but not promised equal (the collector's own
        // outputs carry the time of the pass), which is why idempotency goes by rid
        assert_eq!(&real[0].rid, &dev_rid);
        let state = stub.admin("/admin/state", None).await;
        let run = &state["runs"][&dev_rid];
        assert_eq!(run["state"], "secured", "{state}");
        assert_eq!(
            run["backfill"],
            json!({"source": "dev/runs/nanocodex-5-60s", "host": HostKey::dev().lease})
        );
        assert_eq!(
            format!("{}/{}", run["target"].as_str().unwrap(), run["lease"].as_str().unwrap()),
            HostKey::dev().key()
        );
        let native_run = &state["runs"][&real[1].rid];
        assert_eq!(
            (native_run["target"].as_str(), native_run["lease"].as_str()),
            (Some("do"), Some("osw1"))
        );
        assert_eq!(native_run["backfill"]["source"], "do/runs/1");
        let host = &state["hosts"]["do/osw1"];
        assert_eq!(host["kit"], format!("sha256:{}", "ab".repeat(32)), "{state}");
        assert!(host.get("address").is_none_or(Value::is_null), "no address: {host}");
        assert_eq!(host["state"], "gone", "the readback retires it: {host}");
        assert_eq!(state["hosts"]["do/osw4"]["state"], "up", "no readback, still up");
        for h in ["do/osw2", "do/osw3", "do/osw5"] {
            assert!(state["hosts"].get(h).is_none(), "{h} was never registered");
        }
        // nothing anywhere names this machine's paths
        let home = std::env::var("HOME").unwrap();
        let text = state.to_string();
        assert!(!text.contains(&home) && !text.contains(stub.dir.to_str().unwrap()), "{text}");

        // only archive/backfill.json was added, in each pushed run's directory
        let after = tree_digest(&root);
        let added: Vec<_> =
            after.iter().filter(|f| !before.contains(f)).map(|(p, _)| p.clone()).collect();
        let mut want: Vec<_> =
            [&dev, &native, &unread].iter().map(|d| d.join("archive").join(RECEIPT)).collect();
        want.sort();
        assert_eq!(added, want);
        let receipt: Value =
            serde_json::from_slice(&fs::read(native.join("archive").join(RECEIPT)).unwrap())
                .unwrap();
        assert_eq!(receipt["schema"], SCHEMA);
        assert_eq!(
            (receipt["push"]["notice"].as_u64(), receipt["hostRetired"].as_bool()),
            (Some(202), Some(true))
        );
        assert_eq!(receipt["source"], "do/runs/1");

        // again: skipped by the receipt, without a request
        let seen = served(&stub).await;
        let mut c = ctx(Some(&a), false);
        assert_eq!(one(&dev, &mut c).await.state, "skip:backfilled");
        assert_eq!(served(&stub).await, seen, "a receipt skips without a request");
        // --recheck: the receipts are ignored and the gate's states decide
        let mut c = ctx(Some(&a), true);
        for d in [&dev, &native, &unread] {
            assert_eq!(one(d, &mut c).await.state, "skip:secured");
        }
    }

    /// A target run is refused while its lease is the project's current `up` lease, and a
    /// bundle whose rid is not the one `run.json` names is refused; `gone-with-host` and
    /// `recovered` are end states.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_up_lease_and_a_rid_mismatch_are_refused() {
        let dir = std::env::temp_dir().join(format!("osw-backfill-refuse-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (root, state) = (dir.join("src"), dir.join("state"));
        let up = target(&root, "7", json!({}), Some("native-echo-1"));
        let wrong =
            target(&root, "8", json!({"rid": "01K7P8Q4F3ZV8X2J9NBW6T5RCD"}), Some("native-echo-1"));
        target_json(
            &state,
            &root.join("do"),
            json!({"state": "up", "lease": "osw7", "history": []}),
        );
        let work = dir.join("work");
        let mut c = Ctx {
            work: &work,
            client: None,
            gates: HashMap::new(),
            state_root: state,
            recheck: false,
        };
        let l = one(&up, &mut c).await;
        assert_eq!(l.state, "refused: in flight: lease osw7 is the project's current up lease");
        let l = one(&wrong, &mut c).await;
        assert!(
            l.state
                .starts_with("impossible: rid mismatch: the run names 01K7P8Q4F3ZV8X2J9NBW6T5RCD"),
            "{l}"
        );
        // the host workflow's later end states are not in flight: `down` destroyed the lease, or
        // `stop` recovered the run
        for (id, end) in [("9", "gone-with-host"), ("10", "recovered")] {
            let ended = target(&root, id, json!({"state": end}), Some("native-echo-1"));
            let l = one(&ended, &mut c).await;
            assert!(!l.state.starts_with("refused: in flight"), "{end}: {l}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The host workflow's `state_dir` naming, by its own rule: the resolved directory's name,
    /// sanitized, and 16 hex of the sha256 of the resolved path.
    #[test]
    fn the_project_state_directory_is_the_host_workflows() {
        let dir = std::env::temp_dir().join(format!("osw-backfill-state-{}", std::process::id()));
        let project = dir.join("my proj.v2");
        fs::create_dir_all(&project).unwrap();
        let real = fs::canonicalize(&project).unwrap();
        let hash = hex::encode(Sha256::digest(real.to_str().unwrap().as_bytes()));
        assert_eq!(
            project_state(Path::new("/s"), &project).unwrap(),
            Path::new("/s/projects").join(format!("my-proj-v2-{}", &hash[..16]))
        );
        assert_eq!(source_of(Path::new("/a/b/proj/runs/r1")), "proj/runs/r1");
        let _ = fs::remove_dir_all(&dir);
    }
}
