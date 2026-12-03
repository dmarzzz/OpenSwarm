//! `ReceiptDir` over receipt chains generated from the real `openswarm_lifecycle::store::Receipt`.
//! Every refusal is `WitnessError::Evidence`; the good chain proves both guests.

mod fixtures;

use std::{fs, os::unix::fs::PermissionsExt as _};

use fixtures::{
    agent, agent_recipe, live, open_dir, registration, registration_with_agents, replay, rewrite,
    Chain, GuestId, TempDir,
};
use openswarm_lifecycle::protocol::{FactsState, Role, RootFact, State};
use openswarm_witness::{
    evidence::{receipt_name, verify_chain, Owners, ReceiptDir, RELAY_REJECTED_LINE},
    Evidence, WitnessError,
};
use serde_json::{json, Value};

fn verify(chain: &Chain, tmp: &TempDir) -> Result<openswarm_witness::EvidenceFacts, WitnessError> {
    let evidence = tmp.path().join("evidence");
    chain.publish(&evidence);
    ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration)
}

fn refused(r: Result<openswarm_witness::EvidenceFacts, WitnessError>, needle: &str) {
    match r {
        Err(WitnessError::Evidence { why }) => {
            assert!(why.contains(needle), "refusal {why:?} does not mention {needle:?}")
        }
        other => panic!("expected an evidence refusal mentioning {needle:?}, got {other:?}"),
    }
}

#[test]
fn a_good_chain_proves_both_guests() {
    let tmp = TempDir::new("ev-good");
    let mut chain = Chain::new(registration());
    chain.good();
    let facts = verify(&chain, &tmp).unwrap();
    assert_eq!(facts.receipts, chain.receipts.len() as u64);
    assert_eq!(facts.host_faults, 0);
    assert!(facts.live_and_replay_handles_distinct());
    assert!(facts.survivors_zero());
    assert!(facts.stop_complete());
    assert!(facts.startup_verified());
    assert!(facts.no_host_fault());
    assert!(facts.ready(Role::LiveWorld) && facts.ready(Role::ReplayWorld));
    let l = facts.live.as_ref().unwrap();
    assert_eq!(l.handle, live().handle);
    assert_eq!(l.recipe, live().recipe);
    assert_eq!(l.launches_digest.as_deref(), Some("d".repeat(64).as_str()));
    assert!(l.done);
    let w = l.world.as_ref().unwrap();
    assert_eq!(w.bundle_sha256, "");
    assert_eq!(w.sdk_sha256, chain.registration.sdk_sha256);
    // the stop receipt digest is over the published bytes of the stop receipt
    let stop = chain.receipts.len() - 1;
    assert_eq!(
        facts.replay.as_ref().unwrap().stop_receipt_sha256.as_deref(),
        Some(openswarm_witness::sha256_prefixed(&chain.bytes(stop)).as_str())
    );
    // the same bytes through the pure verifier agree
    let bytes: Vec<Vec<u8>> = (0..chain.receipts.len()).map(|i| chain.bytes(i)).collect();
    let again = verify_chain(
        bytes.iter().enumerate().map(|(i, b)| (i as u64, b.as_slice())),
        &chain.registration,
    )
    .unwrap();
    assert_eq!(again, facts);
}

#[test]
fn a_partial_chain_proves_only_what_it_holds() {
    let tmp = TempDir::new("ev-partial");
    let mut chain = Chain::new(registration());
    chain.good_guest(&live());
    let facts = verify(&chain, &tmp).unwrap();
    assert!(facts.replay.is_none());
    assert!(!facts.live_and_replay_handles_distinct());
    assert!(!facts.stop_complete());
    assert!(facts.ready(Role::LiveWorld) && !facts.ready(Role::ReplayWorld));
}

#[test]
fn wrong_file_mode_is_refused() {
    let tmp = TempDir::new("ev-mode");
    let mut chain = Chain::new(registration());
    chain.good();
    let evidence = tmp.path().join("evidence");
    let receipts = chain.publish(&evidence);
    fs::set_permissions(receipts.join(receipt_name(3)), fs::Permissions::from_mode(0o444)).unwrap();
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "mode 0444");
}

#[test]
fn wrong_directory_modes_are_refused() {
    let tmp = TempDir::new("ev-dirmode");
    let mut chain = Chain::new(registration());
    chain.good();
    let evidence = tmp.path().join("evidence");
    let receipts = chain.publish(&evidence);
    // The Witness reads receipts/ (O_RDONLY + readdir for strict foreign-entry and gap rejection),
    // so the helper creates it 0750 root:witness; group x-only (0710) and any wider mode are
    // refused.
    for mode in [0o710, 0o770, 0o755] {
        fs::set_permissions(&receipts, fs::Permissions::from_mode(mode)).unwrap();
        let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
            .verify_receipts(&chain.registration);
        refused(r, &format!("receipts/ has mode {mode:04o}"));
    }
    fs::set_permissions(&receipts, fs::Permissions::from_mode(0o750)).unwrap();
    // 0710 on the evidence directory itself is also accepted
    fs::set_permissions(&evidence, fs::Permissions::from_mode(0o710)).unwrap();
    ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration)
        .unwrap();
    fs::set_permissions(&evidence, fs::Permissions::from_mode(0o755)).unwrap();
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "not 0750 or 0710");
}

#[test]
fn wrong_owner_is_refused() {
    let tmp = TempDir::new("ev-owner");
    let mut chain = Chain::new(registration());
    chain.good();
    let evidence = tmp.path().join("evidence");
    chain.publish(&evidence);
    // the native contract: root-owned; nothing here is root's
    let r = ReceiptDir::new(open_dir(&evidence)).verify_receipts(&chain.registration);
    refused(r, "not owned by root");
}

#[test]
fn a_hard_link_is_refused() {
    let tmp = TempDir::new("ev-nlink");
    let mut chain = Chain::new(registration());
    chain.good();
    let evidence = tmp.path().join("evidence");
    let receipts = chain.publish(&evidence);
    fs::hard_link(receipts.join(receipt_name(2)), tmp.path().join("elsewhere")).unwrap();
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "2 names");
}

#[test]
fn a_symlink_in_place_of_a_receipt_is_refused() {
    let tmp = TempDir::new("ev-symlink");
    let mut chain = Chain::new(registration());
    chain.good();
    let evidence = tmp.path().join("evidence");
    let receipts = chain.publish(&evidence);
    let target = tmp.path().join("real.json");
    fs::write(&target, chain.bytes(4)).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o440)).unwrap();
    let p = receipts.join(receipt_name(4));
    fs::set_permissions(&receipts, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&p).unwrap();
    std::os::unix::fs::symlink(&target, &p).unwrap();
    fs::set_permissions(&receipts, fs::Permissions::from_mode(0o750)).unwrap();
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "symlink");
}

#[test]
fn a_symlinked_receipts_directory_is_refused() {
    let tmp = TempDir::new("ev-symdir");
    let mut chain = Chain::new(registration());
    chain.good();
    let real = tmp.path().join("real-evidence");
    chain.publish(&real);
    let evidence = tmp.path().join("evidence");
    fs::create_dir(&evidence).unwrap();
    std::os::unix::fs::symlink(real.join("receipts"), evidence.join("receipts")).unwrap();
    fs::set_permissions(&evidence, fs::Permissions::from_mode(0o750)).unwrap();
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "opening receipts/");
}

#[test]
fn a_foreign_entry_is_refused() {
    let tmp = TempDir::new("ev-foreign");
    let mut chain = Chain::new(registration());
    chain.good();
    let evidence = tmp.path().join("evidence");
    let receipts = chain.publish(&evidence);
    fs::write(receipts.join(".tmp-abc"), b"{").unwrap();
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "not a receipt name");
}

#[test]
fn another_run_is_refused() {
    let tmp = TempDir::new("ev-run");
    let mut chain = Chain::new(registration());
    chain.good();
    chain.receipts[5]["run"] = json!("another-run");
    refused(verify(&chain, &tmp), "another run");
    let mut chain = Chain::new(registration());
    chain.good();
    chain.receipts[0]["config"] = json!("f".repeat(64));
    refused(verify(&chain, &tmp), "another helper config");
    let mut chain = Chain::new(registration());
    chain.good();
    chain.receipts[0]["protocol"] = json!("openswarm.lifecycle.receipt.v2");
    refused(verify(&chain, &tmp), "not the receipt protocol");
}

#[test]
fn a_gap_in_the_sequence_is_refused() {
    let tmp = TempDir::new("ev-gap");
    let mut chain = Chain::new(registration());
    chain.good();
    let evidence = tmp.path().join("evidence");
    let receipts = chain.publish(&evidence);
    fs::set_permissions(&receipts, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(receipts.join(receipt_name(6))).unwrap();
    fs::set_permissions(&receipts, fs::Permissions::from_mode(0o750)).unwrap();
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "gap");
}

#[test]
fn a_gap_that_fills_while_the_chain_is_read_is_no_gap() {
    // the helper still publishing: receipt 6 lands after the first listing saw 7 and 8
    let tmp = TempDir::new("ev-late");
    let mut chain = Chain::new(registration());
    chain.good();
    let evidence = tmp.path().join("evidence");
    let receipts = chain.publish(&evidence);
    let late = receipts.join(receipt_name(6));
    let parked = tmp.path().join("parked");
    fs::rename(&late, &parked).unwrap();
    let back = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(250));
        fs::rename(&parked, &late).unwrap();
    });
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    back.join().unwrap();
    r.unwrap();
}

#[test]
fn a_duplicate_sequence_inside_a_receipt_is_refused() {
    let tmp = TempDir::new("ev-dup");
    let mut chain = Chain::new(registration());
    chain.good();
    chain.receipts[7]["sequence"] = json!(6);
    refused(verify(&chain, &tmp), "sequence inside");
}

#[test]
fn torn_json_is_refused() {
    let tmp = TempDir::new("ev-torn");
    let mut chain = Chain::new(registration());
    chain.good();
    let evidence = tmp.path().join("evidence");
    let receipts = chain.publish(&evidence);
    let mut b = chain.bytes(3);
    b.truncate(b.len() / 2);
    rewrite(&receipts, 3, &b);
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "not strict JSON");
    // strict JSON that is not a receipt (an unknown field) is refused too
    let mut v: Value = serde_json::from_slice(&chain.bytes(3)).unwrap();
    v["uid"] = json!(0);
    rewrite(&receipts, 3, &serde_json::to_vec(&v).unwrap());
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "not a lifecycle receipt");
}

#[test]
fn an_oversize_receipt_is_refused() {
    let tmp = TempDir::new("ev-big");
    let mut chain = Chain::new(registration());
    chain.good();
    let evidence = tmp.path().join("evidence");
    let receipts = chain.publish(&evidence);
    let mut v: Value = serde_json::from_slice(&chain.bytes(2)).unwrap();
    v["fact"] = json!({"k": "log", "line": "x".repeat((128 << 10) + 10)});
    rewrite(&receipts, 2, &serde_json::to_vec(&v).unwrap());
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "over the");
}

#[test]
fn a_startup_digest_mismatch_is_refused() {
    let tmp = TempDir::new("ev-startup");
    let mut chain = Chain::new(registration());
    let (s, _, _) = chain.good_guest(&live());
    chain.receipts[s]["startup"]["root_inode"] = json!(99);
    refused(verify(&chain, &tmp), "startup digest does not match");
}

#[test]
fn a_startup_on_a_non_first_receipt_is_refused() {
    let tmp = TempDir::new("ev-startup2");
    let mut chain = Chain::new(registration());
    let (s, ready, _) = chain.good_guest(&live());
    let startup = chain.receipts[s]["startup"].clone();
    chain.receipts[ready]["startup"] = startup;
    refused(verify(&chain, &tmp), "second startup");
    // and a running guest without any startup is refused
    let mut chain = Chain::new(registration());
    let (s, _, _) = chain.good_guest(&live());
    chain.receipts[s]["startup"] = Value::Null;
    chain.receipts[s]["status"]["startup"] = Value::Null;
    refused(verify(&chain, &tmp), "startup");
}

#[test]
fn a_missing_stop_proves_no_stop() {
    let tmp = TempDir::new("ev-nostop");
    let mut chain = Chain::new(registration());
    chain.good_guest(&live());
    let (_, _, stop) = chain.good_guest(&replay());
    chain.receipts.truncate(stop);
    let facts = verify(&chain, &tmp).unwrap();
    assert!(!facts.stop_complete());
    assert!(facts.live.as_ref().unwrap().stop_complete);
    assert!(!facts.replay.as_ref().unwrap().stop_complete);
    // a stop whose readback leaves a UID process is not complete either
    let mut chain = Chain::new(registration());
    let (_, _, stop) = chain.good_guest(&live());
    chain.receipts[stop]["status"]["readback"]["uid_processes_gone"] = json!(false);
    let facts = verify(&chain, &tmp).unwrap();
    assert!(!facts.live.as_ref().unwrap().stop_complete);
    // or whose facts stream never joined (missing)
    let mut chain = Chain::new(registration());
    let (_, _, stop) = chain.good_guest(&live());
    chain.receipts[stop]["status"]["facts"] = json!("missing");
    let facts = verify(&chain, &tmp).unwrap();
    assert!(!facts.live.as_ref().unwrap().stop_complete);
}

#[test]
fn survivors_one_is_not_zero() {
    let tmp = TempDir::new("ev-surv");
    let mut chain = Chain::new(registration());
    chain.good();
    let i = chain.receipts.iter().position(|r| r["fact"]["k"] == "survivors").unwrap();
    chain.receipts[i]["fact"]["n"] = json!(1);
    let facts = verify(&chain, &tmp).unwrap();
    assert!(!facts.survivors_zero());
    assert_eq!(facts.live.as_ref().unwrap().survivors, Some(1));
}

#[test]
fn facts_after_survivors_are_refused() {
    let tmp = TempDir::new("ev-aftersurv");
    let mut chain = Chain::new(registration());
    chain.good_guest(&live());
    // the stopped guest's status again, with one more fact: refused as a fact after survivors
    let mut st: openswarm_lifecycle::protocol::Status =
        serde_json::from_value(chain.receipts[9]["status"].clone()).unwrap();
    st.state = State::Stopped;
    st.facts = FactsState::Complete;
    chain.push(st, Some(RootFact::Log { line: "late".into() }), None);
    refused(verify(&chain, &tmp), "after survivors");
}

#[test]
fn the_same_handle_for_live_and_replay_is_refused() {
    let tmp = TempDir::new("ev-samehandle");
    let mut chain = Chain::new(registration());
    chain.good_guest(&live());
    let mut r = replay();
    r.handle = live().handle;
    chain.good_guest(&r);
    refused(verify(&chain, &tmp), "request, recipe or role changed");
    // a third guest is refused too
    let mut chain = Chain::new(registration());
    chain.good();
    let mut third = live();
    third.handle = fixtures::handle(0x33);
    third.request = fixtures::request(0x33);
    chain.good_guest(&third);
    refused(verify(&chain, &tmp), "more guest handles than registered");
    // with room for agents, a second handle on a world recipe is still refused
    let mut chain = Chain::new(registration_with_agents(3));
    chain.good();
    chain.good_guest(&third);
    refused(verify(&chain, &tmp), "second handle for one recipe");
}

#[test]
fn a_role_that_does_not_match_the_recipe_is_refused() {
    let tmp = TempDir::new("ev-role");
    let mut chain = Chain::new(registration());
    let mut g = live();
    g.role = Role::ReplayWorld; // the live recipe with the replay role
    chain.good_guest(&g);
    refused(verify(&chain, &tmp), "role does not match");
    let mut chain = Chain::new(registration());
    let mut g = live();
    g.role = Role::Agent;
    chain.good_guest(&g);
    refused(verify(&chain, &tmp), "role does not match");
    let mut chain = Chain::new(registration());
    let mut g = live();
    g.recipe = fixtures::digest(9);
    chain.good_guest(&g);
    refused(verify(&chain, &tmp), "a recipe that is not registered");
}

#[test]
fn the_world_fact_is_bound_and_ordered() {
    let tmp = TempDir::new("ev-world");
    let find =
        |chain: &Chain, k: &str| chain.receipts.iter().position(|r| r["fact"]["k"] == k).unwrap();
    // a built-in world's fact naming a bundle
    let mut chain = Chain::new(registration());
    chain.good_guest(&live());
    let w = find(&chain, "world");
    chain.receipts[w]["fact"]["bundle_sha256"] = json!("e".repeat(64));
    refused(verify(&chain, &tmp), "names a bundle");
    // a custom world: the fact must equal the registered bundle digest
    let mut reg = registration();
    reg.bundle_sha256 = Some("e".repeat(64));
    let mut chain = Chain::new(reg);
    chain.good_guest(&live());
    verify(&chain, &tmp).unwrap();
    let w = find(&chain, "world");
    chain.receipts[w]["fact"]["bundle_sha256"] = json!("f".repeat(64));
    refused(verify(&chain, &tmp), "not the registered bundle");
    // interpreter and SDK
    let mut chain = Chain::new(registration());
    chain.good_guest(&live());
    let w = find(&chain, "world");
    chain.receipts[w]["fact"]["python"] = json!("0".repeat(64));
    refused(verify(&chain, &tmp), "interpreter");
    let mut chain = Chain::new(registration());
    chain.good_guest(&live());
    let w = find(&chain, "world");
    chain.receipts[w]["fact"]["sdk_sha256"] = json!("0".repeat(64));
    refused(verify(&chain, &tmp), "SDK");
    // ordering: world before launches, ready before world, a second world
    let mut chain = Chain::new(registration());
    chain.good_guest(&live());
    let (l, w) = (find(&chain, "launches"), find(&chain, "world"));
    chain.receipts.swap(l, w);
    chain.receipts[l]["sequence"] = json!(l);
    chain.receipts[w]["sequence"] = json!(w);
    refused(verify(&chain, &tmp), "precedes launches");
    let mut chain = Chain::new(registration());
    chain.good_guest(&live());
    let (w, r) = (find(&chain, "world"), find(&chain, "ready"));
    chain.receipts.swap(w, r);
    chain.receipts[w]["sequence"] = json!(w);
    chain.receipts[r]["sequence"] = json!(r);
    refused(verify(&chain, &tmp), "ready before the world");
    let mut chain = Chain::new(registration());
    chain.good_guest(&live());
    let (w, d) = (find(&chain, "world"), find(&chain, "done"));
    chain.receipts[d]["fact"] = chain.receipts[w]["fact"].clone();
    refused(verify(&chain, &tmp), "second world");
    // a fact before the facts version
    let mut chain = Chain::new(registration());
    chain.good_guest(&live());
    let v = find(&chain, "facts");
    chain.receipts[v]["fact"] = json!({"k": "log", "line": "early"});
    refused(verify(&chain, &tmp), "before the facts version");
}

#[test]
fn host_faults_are_derived_from_status_and_the_relay_line() {
    let tmp = TempDir::new("ev-fault");
    let mut chain = Chain::new(registration());
    chain.good();
    let i = chain.receipts.iter().position(|r| r["fact"]["k"] == "done").unwrap();
    chain.receipts[i]["fact"] = json!({"k": "log", "line": RELAY_REJECTED_LINE});
    let facts = verify(&chain, &tmp).unwrap();
    assert!(!facts.no_host_fault());
    assert_eq!(facts.host_faults, 1);
    assert!(facts.live.as_ref().unwrap().host_fault);
    assert!(!facts.replay.as_ref().unwrap().host_fault);
    let mut chain = Chain::new(registration());
    chain.good();
    let last = chain.receipts.len() - 1;
    chain.receipts[last]["status"]["failure"] = json!("evidence_incomplete");
    let facts = verify(&chain, &tmp).unwrap();
    assert!(facts.replay.as_ref().unwrap().host_fault && !facts.no_host_fault());
    let mut chain = Chain::new(registration());
    chain.good();
    chain.receipts[2]["status"]["facts"] = json!("failed");
    let facts = verify(&chain, &tmp).unwrap();
    assert!(facts.live.as_ref().unwrap().host_fault);
}

#[test]
fn an_empty_receipts_directory_proves_nothing() {
    let tmp = TempDir::new("ev-empty");
    let chain = Chain::new(registration());
    let facts = verify(&chain, &tmp).unwrap();
    assert_eq!(facts, openswarm_witness::EvidenceFacts::default());
}

// ---- the shared chain: live, replay and every registered agent
// --------------------------------------------------------

fn mixed(agents: u16) -> Chain {
    let mut chain = Chain::new(registration_with_agents(agents));
    let mut guests: Vec<GuestId> = vec![live()];
    guests.extend((0..agents).map(agent));
    guests.push(replay());
    chain.interleaved(&guests);
    chain
}

fn assert_world_verdict(facts: &openswarm_witness::EvidenceFacts) {
    assert!(facts.live_and_replay_handles_distinct());
    assert!(facts.survivors_zero(), "agent survivors (1 each) must not gate the world verdict");
    assert_eq!(facts.host_faults, 0);
    assert!(facts.stop_complete() && facts.startup_verified() && facts.no_host_fault());
    assert!(facts.ready(Role::LiveWorld) && facts.ready(Role::ReplayWorld));
    assert_eq!(facts.live.as_ref().unwrap().handle, live().handle);
    assert_eq!(facts.replay.as_ref().unwrap().handle, replay().handle);
    assert_eq!(facts.live.as_ref().unwrap().role, Role::LiveWorld);
    assert_eq!(facts.replay.as_ref().unwrap().role, Role::ReplayWorld);
}

#[test]
fn an_interleaved_chain_with_three_agents_projects_only_the_worlds() {
    let tmp = TempDir::new("ev-mixed3");
    let chain = mixed(3);
    // interleaved: an agent receipt sits between two world receipts
    assert_eq!(chain.receipts[1]["status"]["role"], json!("agent"));
    let facts = verify(&chain, &tmp).unwrap();
    assert_eq!(facts.receipts, chain.receipts.len() as u64);
    assert_world_verdict(&facts);
}

#[test]
fn fifty_agents_on_distinct_recipes_verify() {
    let tmp = TempDir::new("ev-mixed50");
    let chain = mixed(50);
    let facts = verify(&chain, &tmp).unwrap();
    assert_eq!(facts.receipts, chain.receipts.len() as u64);
    assert_world_verdict(&facts);
}

#[test]
fn an_agent_with_no_world_fact_verifies_and_a_world_fact_on_an_agent_is_refused() {
    let tmp = TempDir::new("ev-agentfacts");
    let mut chain = Chain::new(registration_with_agents(1));
    chain.good();
    chain.good_guest(&agent(0)); // facts, launches, ready, runner, done, survivors 1: no world fact
    let facts = verify(&chain, &tmp).unwrap();
    assert_world_verdict(&facts);
    // an agent row is never treated as a world
    let mut chain = Chain::new(registration_with_agents(1));
    let g = agent(0);
    let rows = chain.guest_rows(&g);
    let wf = fixtures::world_fact(&chain.registration);
    for (i, (st, fact, startup)) in rows.into_iter().enumerate() {
        let fact = if i == 4 { Some(wf.clone()) } else { fact };
        chain.push(st, fact, startup);
    }
    refused(verify(&chain, &tmp), "a world launch fact on an agent guest");
}

#[test]
fn agent_snapshot_facts_are_refused_and_ready_needs_launches() {
    let tmp = TempDir::new("ev-agentwarm");
    // agent 0's rows with `edit` applied to its fact list (index 3 is launches)
    let build = |edit: &dyn Fn(&mut Vec<Option<RootFact>>)| {
        let mut chain = Chain::new(registration_with_agents(1));
        chain.good();
        let rows = chain.guest_rows(&agent(0));
        let mut facts: Vec<_> = rows.iter().map(|r| r.1.clone()).collect();
        edit(&mut facts);
        for ((st, _, startup), fact) in rows.into_iter().zip(facts) {
            chain.push(st, fact, startup);
        }
        chain
    };
    verify(&build(&|_| {}), &tmp).unwrap();
    let warm = [
        RootFact::Restored { generation: 1 },
        RootFact::Bound { boot_id: "b".into(), random_sample: "r".into(), realtime_s: 1 },
        RootFact::Sealed {
            cohort_empty: true,
            no_workload_started: true,
            vmgenid_bound: true,
            vmfork_notifications: 0,
            facts_reset: true,
        },
    ];
    for f in warm {
        refused(
            verify(&build(&|v| v[3] = Some(f.clone())), &tmp),
            "a snapshot fact on a cold agent guest",
        );
    }
    // no launches: ready (index 4) is out of order
    refused(verify(&build(&|v| v[3] = None), &tmp), "ready before launches");
}

#[test]
fn an_unknown_recipe_in_the_shared_chain_is_refused() {
    let tmp = TempDir::new("ev-unknown");
    let mut chain = mixed(2);
    let stranger = agent(7); // agent 7's recipe is not among the 2 registered
    chain.good_guest(&stranger);
    refused(verify(&chain, &tmp), "a recipe that is not registered");
}

#[test]
fn role_masquerade_is_refused_both_ways() {
    let tmp = TempDir::new("ev-masq");
    // an agent label on the live recipe
    let mut chain = Chain::new(registration_with_agents(1));
    let mut g = agent(0);
    g.recipe = live().recipe;
    chain.good_guest(&g);
    refused(verify(&chain, &tmp), "role does not match the registered recipe");
    // a world label on an agent recipe
    for role in [Role::LiveWorld, Role::ReplayWorld, Role::Template] {
        let mut chain = Chain::new(registration_with_agents(1));
        let mut g = live();
        g.recipe = agent_recipe(0);
        g.role = role;
        chain.good_guest(&g);
        refused(verify(&chain, &tmp), "role does not match the registered recipe");
    }
}

#[test]
fn an_agent_whose_role_or_startup_changes_mid_chain_is_refused() {
    let tmp = TempDir::new("ev-agentchange");
    let chain = mixed(2);
    let evidence = tmp.path().join("evidence");
    let receipts = chain.publish(&evidence);
    // receipt 1 is agent 0's registration; receipt 5 is agent 0's starting receipt (round-robin of
    // 4)
    for (i, field, value, needle) in [
        (9usize, "role", json!("live_world"), "role does not match"),
        (
            9,
            "request_id",
            chain.receipts[2]["status"]["request_id"].clone(),
            "second handle for one request",
        ),
        (9, "startup", json!(fixtures::digest(8)), "not the verified one"),
    ] {
        let mut v = chain.receipts[i].clone();
        assert_eq!(v["status"]["role"], json!("agent"));
        v["status"][field] = value;
        rewrite(&receipts, i, &serde_json::to_vec(&v).unwrap());
        let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
            .verify_receipts(&chain.registration);
        refused(r, needle);
        rewrite(&receipts, i, &chain.bytes(i));
    }
}

#[test]
fn a_malformed_agent_receipt_or_a_gap_in_a_shared_chain_is_refused() {
    let tmp = TempDir::new("ev-agentbad");
    let chain = mixed(2);
    let evidence = tmp.path().join("evidence");
    let receipts = chain.publish(&evidence);
    let mut v = chain.receipts[1].clone();
    v["status"]["bogus"] = json!(1);
    rewrite(&receipts, 1, &serde_json::to_vec(&v).unwrap());
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "not a lifecycle receipt");
    rewrite(&receipts, 1, &chain.bytes(1));
    // another helper config on an agent row
    let mut v = chain.receipts[1].clone();
    v["config"] = json!(fixtures::digest(8));
    rewrite(&receipts, 1, &serde_json::to_vec(&v).unwrap());
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "another helper config");
    rewrite(&receipts, 1, &chain.bytes(1));
    // a startup digest mismatch on an agent's startup receipt
    let mut v = chain.receipts[5].clone();
    assert!(v["startup"].is_object(), "receipt 5 is agent 0's startup receipt");
    v["status"]["startup"] = json!(fixtures::digest(8));
    rewrite(&receipts, 5, &serde_json::to_vec(&v).unwrap());
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "the startup digest does not match the readback");
    rewrite(&receipts, 5, &chain.bytes(5));
    // a gap
    fs::remove_file(receipts.join(receipt_name(6))).unwrap();
    let r = ReceiptDir::with_owners(open_dir(&evidence), Owners::current())
        .verify_receipts(&chain.registration);
    refused(r, "gap");
}

#[test]
fn request_id_reuse_across_agent_handles_is_refused() {
    let tmp = TempDir::new("ev-agentreq");
    let mut chain = Chain::new(registration_with_agents(2));
    chain.good();
    chain.good_guest(&agent(0));
    let mut twin = agent(1);
    twin.request = agent(0).request;
    chain.good_guest(&twin);
    refused(verify(&chain, &tmp), "second handle for one request");
}

#[test]
fn more_than_agents_plus_two_handles_is_refused() {
    let tmp = TempDir::new("ev-bound");
    let agents = 3u16;
    let mut chain = Chain::new(registration_with_agents(agents));
    chain.good();
    for i in 0..agents {
        chain.good_guest(&agent(i));
    }
    verify(&chain, &tmp).unwrap();
    // agents + 3 distinct handles: a new handle and request on an already-registered recipe
    let mut extra = agent(0);
    extra.handle = fixtures::handle(0x77);
    extra.request = fixtures::request(0x77);
    chain.good_guest(&extra);
    refused(verify(&chain, &tmp), "more guest handles than registered");
}

#[test]
fn a_second_handle_on_an_agent_recipe_is_refused() {
    let tmp = TempDir::new("ev-agentrecipe");
    let mut chain = Chain::new(registration_with_agents(2));
    chain.good();
    chain.good_guest(&agent(0));
    let mut twin = agent(0);
    twin.handle = fixtures::handle(0x78);
    twin.request = fixtures::request(0x78);
    chain.good_guest(&twin);
    refused(verify(&chain, &tmp), "second handle for one recipe");
}
