//! Diagnostic-only real guest journey. This is not a world/Witness acceptance runner.
use anyhow::{bail, Context, Result};
use openswarm_lifecycle::{client::Client, config::Config, protocol::*};
use openswarm_proto::EpisodeState;
use serde_json::{json, Value};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

struct Journal {
    file: File,
    bytes: usize,
}
impl Journal {
    fn append(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        self.bytes = self.bytes.checked_add(bytes.len()).context("diagnostic journal overflow")?;
        if self.bytes > 64 * 1024 * 1024 {
            bail!("diagnostic journal cap exceeded");
        }
        self.file.write_all(&bytes)?;
        self.file.sync_all()?;
        Ok(())
    }
}
fn record(journal: &Arc<Mutex<Journal>>, value: Value) -> Result<()> {
    journal.lock().map_err(|_| anyhow::anyhow!("journal poisoned"))?.append(value)
}

async fn journey(
    client: Client,
    recipe: PublicRecipe,
    request: RequestId,
    journal: Arc<Mutex<Journal>>,
    starts: Arc<tokio::sync::Semaphore>,
    stops: Arc<tokio::sync::Semaphore>,
    cohort: bool,
) -> Result<()> {
    // Every attempt is retained before a START byte; STOP also runs after a lost START reply.
    let outcome: Result<()> = async {
        let start_permit = starts.acquire().await?;
        if client.describe(&recipe.recipe).await? != recipe {
            bail!("DESCRIBE mismatch");
        }
        let status = client.start(&recipe.recipe, &request).await?;
        record(
            &journal,
            json!({"kind":"start", "participant":recipe.participant, "status":status}),
        )?;
        if status.state != State::Running {
            bail!("guest START did not reach Running");
        }
        drop(start_permit);
        let mut cursor = 0;
        let (mut ready, mut launched, mut exited, mut survivors, mut probes) =
            (false, false, false, false, 0usize);
        tokio::time::timeout(Duration::from_secs(if cohort { 600 } else { 120 }), async {
            loop {
                let page = client.facts(&status.handle, Role::Agent, cursor).await?;
                cursor = page.next_cursor;
                record(
                    &journal,
                    json!({"kind":"facts", "participant":recipe.participant, "page":page}),
                )?;
                for fact in &page.facts {
                    match fact {
                        RootFact::Launches { digest } => {
                            if digest != recipe.launches_digest.as_str() {
                                bail!("launches pin mismatch");
                            }
                            launched = true;
                        }
                        RootFact::Ready {} => ready = true,
                        RootFact::Probe { ok, name, .. } => {
                            probes += 1;
                            if !ok {
                                bail!("guest probe refused: {name}");
                            }
                        }
                        RootFact::Episode {
                            n,
                            launch,
                            state,
                            exit_code,
                            escaped,
                            cgroup_empty,
                            agent_procs,
                            oom_kills,
                            ..
                        } if *state != EpisodeState::Running => {
                            if *n != 1 ||
                                launch != "scripted" ||
                                *state != EpisodeState::Exited ||
                                *exit_code != Some(0) ||
                                *escaped != 0 ||
                                !cgroup_empty ||
                                *agent_procs != 0 ||
                                *oom_kills != 0
                            {
                                bail!("episode did not complete with empty guest cgroup");
                            }
                            exited = true;
                        }
                        RootFact::Survivors { n } => {
                            if *n != 0 || survivors {
                                bail!("invalid terminal survivors");
                            }
                            survivors = true;
                        }
                        _ => {}
                    }
                }
                if page.facts.is_empty() {
                    match page.state {
                        FactsState::Complete => break,
                        FactsState::Failed | FactsState::Missing => {
                            bail!("guest evidence incomplete")
                        }
                        _ => {
                            tokio::time::sleep(Duration::from_millis(if cohort {
                                500
                            } else {
                                100
                            }))
                            .await
                        }
                    }
                }
            }
            if !(ready && launched && exited && survivors && probes > 0) {
                bail!("required diagnostic facts absent");
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("diagnostic guest deadline")??;
        Ok(())
    }
    .await;
    let outcome_record = record(
        &journal,
        json!({"kind":"guest_outcome", "participant":recipe.participant, "ok":outcome.is_ok(), "error":outcome.as_ref().err().map(|e|format!("{e:#}"))}),
    );
    let _stop_permit = stops.acquire().await?;
    let stopped = client.stop(Selector::Request { request_id: request }).await;
    record(
        &journal,
        json!({"kind":"stop", "participant":recipe.participant, "status":stopped.as_ref().ok(), "error":stopped.as_ref().err().map(|e|format!("{e:#}"))}),
    )?;
    stopped.context("diagnostic cleanup incomplete")?;
    outcome_record?;
    outcome
}

fn verify_terminal(status: &Status, ready: bool, victim: bool) -> Result<()> {
    if status.state != State::Stopped ||
        status.startup.is_none() ||
        !status.readback.as_ref().is_some_and(HostReadback::complete)
    {
        bail!("root terminal cleanup receipt is incomplete");
    }
    if victim {
        if !ready ||
            status.failure != Some(Failure::EvidenceIncomplete) ||
            !matches!(status.facts, FactsState::Failed | FactsState::Missing)
        {
            bail!("fault victim must retain incomplete guest evidence");
        }
    } else if status.failure.is_some() || status.facts != FactsState::Complete {
        bail!("root terminal receipt is incomplete");
    }
    Ok(())
}

fn verify_receipts(config: &Config, live: bool, fault: bool) -> Result<()> {
    use openswarm_lifecycle::store::{startup_digest, Receipt};
    use std::{
        collections::BTreeMap,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };
    let directory = config.evidence_dir.join("receipts");
    let mut files = std::fs::read_dir(&directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    files.sort();
    let mut last = BTreeMap::new();
    let mut startups = BTreeMap::new();
    let mut ready = std::collections::BTreeSet::new();
    let digest = config.digest()?;
    let victim = if fault {
        if live || config.recipes.len() != 3 || config.recipes[0].participant != "agent-1" {
            bail!("fault diagnostic target/count differs");
        }
        Some(config.public(&config.recipes[0])?.recipe)
    } else {
        None
    };
    let mut terminal_survivors = std::collections::BTreeSet::new();
    for (sequence, path) in files.iter().enumerate() {
        let name = format!("event-{sequence:012}.json");
        if path.file_name().and_then(|s| s.to_str()) != Some(name.as_str()) {
            bail!("receipt sequence gap");
        }
        let input = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let meta = input.metadata()?;
        if !meta.is_file() ||
            meta.uid() != 0 ||
            meta.gid() != config.witness_gid ||
            meta.nlink() != 1 ||
            meta.mode() & 0o777 != 0o440 ||
            meta.len() > 128 * 1024
        {
            bail!("receipt metadata refused");
        }
        let mut bytes = Vec::new();
        input.take(128 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 128 * 1024 {
            bail!("receipt grew");
        }
        let receipt: Receipt = serde_json::from_slice(&bytes)?;
        if receipt.config != digest ||
            receipt.run != config.run ||
            receipt.sequence != sequence as u64 ||
            receipt.protocol != "openswarm.lifecycle.receipt.v1"
        {
            bail!("receipt binding differs");
        }
        if let Some(startup) = &receipt.startup {
            let hash = startup_digest(startup)?;
            if startups.insert(receipt.status.handle.clone(), hash.clone()).is_some() ||
                receipt.status.startup.as_ref() != Some(&hash)
            {
                bail!("startup digest differs/repeated");
            }
        }
        if receipt.status.startup.as_ref() != startups.get(&receipt.status.handle) {
            bail!("startup commitment missing/changed");
        }
        match receipt.fact {
            Some(RootFact::Ready {}) => {
                ready.insert(receipt.status.handle.clone());
            }
            Some(RootFact::Probe { ok: false, .. }) if live || fault => {
                bail!("guest probe refused before barrier")
            }
            Some(RootFact::Survivors { .. }) => {
                terminal_survivors.insert(receipt.status.handle.clone());
            }
            _ => {}
        }
        last.insert(receipt.status.handle.clone(), receipt.status);
    }
    if last.len() != config.recipes.len() {
        bail!("root history guest count differs");
    }
    let expected = config
        .recipes
        .iter()
        .map(|recipe| config.public(recipe).map(|public| public.recipe))
        .collect::<Result<std::collections::BTreeSet<_>>>()?;
    let actual = last
        .values()
        .map(|status| status.recipe.clone())
        .collect::<std::collections::BTreeSet<_>>();
    if actual != expected ||
        actual.len() != last.len() ||
        last.values().any(|status| status.role != Role::Agent)
    {
        bail!("root history recipe/role coverage differs");
    }
    for status in last.values() {
        if live {
            if status.state != State::Running ||
                status.failure.is_some() ||
                status.facts != FactsState::Streaming ||
                status.startup.is_none() ||
                !ready.contains(&status.handle)
            {
                bail!("root live receipt is incomplete");
            }
        } else {
            let is_victim = victim.as_ref() == Some(&status.recipe);
            verify_terminal(status, ready.contains(&status.handle), is_victim)?;
            if is_victim && terminal_survivors.contains(&status.handle) {
                bail!("fault victim unexpectedly has terminal Survivors evidence");
            }
        }
    }
    println!(
        "{}",
        json!({"diagnostic_only":true,"typed_root_receipts_valid":true,"live":live,"expected_fault":fault,"receipts":files.len(),"guests":last.len()})
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() < 3 {
        bail!("usage: native_diagnostic validate ENVELOPE | run ENVELOPE JOURNAL");
    }
    let input = File::open(&args[2])?;
    if input.metadata()?.len() > 1024 * 1024 {
        bail!("diagnostic envelope exceeds bound");
    }
    let mut bytes = Vec::new();
    input.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        bail!("diagnostic envelope grew past bound");
    }
    let envelope: Value = serde_json::from_slice(&bytes)?;
    if envelope.get("diagnostic_only") != Some(&Value::Bool(true)) {
        bail!("not a diagnostic envelope");
    }
    let config: Config = serde_json::from_value(envelope["config"].clone())?;
    config.validate()?;
    let recipes: Vec<PublicRecipe> = serde_json::from_value(envelope["public_recipes"].clone())?;
    let expected: Vec<_> =
        config.recipes.iter().map(|r| config.public(r)).collect::<Result<_>>()?;
    if recipes != expected || envelope["config_digest"] != config.digest()?.as_str() {
        bail!("typed public/config digest mismatch");
    }
    if ![1, 3, 50].contains(&recipes.len()) || recipes.iter().any(|r| r.role != Role::Agent) {
        bail!("diagnostic is limited to1/3/50 agents and0 worlds");
    }
    if args[1] == "validate" {
        println!(
            "{}",
            json!({"typed_config_valid":true,"config_digest":config.digest()?,"guests":recipes.len()})
        );
        return Ok(());
    }
    if args[1] == "verify" || args[1] == "verify-live" || args[1] == "verify-fault" {
        return verify_receipts(&config, args[1] == "verify-live", args[1] == "verify-fault");
    }
    if args[1] != "run" || args.len() != 4 {
        bail!("invalid diagnostic command");
    }
    let path = PathBuf::from(&args[3]);
    let file = OpenOptions::new().write(true).create_new(true).open(&path)?;
    File::open(path.parent().context("journal parent")?)?.sync_all()?;
    let journal = Arc::new(Mutex::new(Journal { file, bytes: 0 }));
    let starts = Arc::new(tokio::sync::Semaphore::new(config.limits.concurrent_starts));
    let stops = Arc::new(tokio::sync::Semaphore::new(4));
    let cohort = recipes.len() == 50;
    let client = Client::new(config.socket_dir)?;
    let mut tasks = tokio::task::JoinSet::new();
    let mut attempts = Vec::new();
    for recipe in recipes {
        let mut bytes = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let request = RequestId::from_bytes(bytes);
        record(
            &journal,
            json!({"kind":"attempt","participant":recipe.participant,"request_id":request,"recipe":recipe.recipe}),
        )?;
        attempts.push((recipe, request));
    }
    for (recipe, request) in attempts {
        tasks.spawn(journey(
            client.clone(),
            recipe,
            request,
            journal.clone(),
            starts.clone(),
            stops.clone(),
            cohort,
        ));
    }
    let mut failures = Vec::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => failures.push(format!("{e:#}")),
            Err(e) => failures.push(e.to_string()),
        }
    }
    record(
        &journal,
        json!({"kind":"final","diagnostic_only":true,"complete":failures.is_empty(),"failures":failures}),
    )?;
    if !failures.is_empty() {
        bail!("diagnostic failed: {}", failures.join("; "));
    }
    Ok(())
}

#[cfg(test)]
mod fault_verifier_tests {
    use super::*;
    fn victim() -> Status {
        Status {
            handle: Handle::from_bytes([1; 16]),
            request_id: RequestId::from_bytes([2; 16]),
            recipe: RecipeDigest::from_bytes([0xab; 32]),
            role: Role::Agent,
            state: State::Stopped,
            failure: Some(Failure::EvidenceIncomplete),
            facts: FactsState::Failed,
            readback: Some(HostReadback {
                vmm_gone: true,
                cgroup_removed: true,
                jail_removed: true,
                namespace_removed: true,
                uid_claim_released: true,
                uid_processes_gone: true,
                tasks_drained: true,
                transient_files_removed: true,
            }),
            startup: Some(RecipeDigest::from_bytes([0xcd; 32])),
        }
    }
    #[test]
    fn expected_fault_requires_clean_host_and_prior_ready() {
        let mut status = victim();
        assert!(verify_terminal(&status, true, true).is_ok());
        assert!(verify_terminal(&status, false, true).is_err());
        assert!(verify_terminal(&status, true, false).is_err());
        status.readback.as_mut().unwrap().tasks_drained = false;
        assert!(verify_terminal(&status, true, true).is_err());
    }
    #[test]
    fn complete_guest_facts_and_unrelated_failures_are_not_expected_faults() {
        let mut status = victim();
        status.facts = FactsState::Complete;
        assert!(verify_terminal(&status, true, true).is_err());
        status.facts = FactsState::Missing;
        status.failure = Some(Failure::StorageFailed);
        assert!(verify_terminal(&status, true, true).is_err());
        status.failure = None;
        assert!(verify_terminal(&status, true, true).is_err());
        status.facts = FactsState::Complete;
        assert!(verify_terminal(&status, true, false).is_ok());
    }
}
