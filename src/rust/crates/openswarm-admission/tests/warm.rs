//! C11 warm charges: off by default (cold plans unchanged), per-clone snapshot files per agent,
//! one `template_store` per run, never hand-declared.

mod common;

use common::{file, host, kernel, manifest, policy, services};
use openswarm_admission::{
    plan, AdmissionError, RecipeFault, WorkloadManifest, SNAPSHOT_MEMORY, SNAPSHOT_STATE,
    SNAPSHOT_STATE_BYTES, TEMPLATE_STORE,
};

fn admit(m: &WorkloadManifest) -> Result<openswarm_admission::AdmittedPlan, AdmissionError> {
    plan(&host(), &policy(), m, &services(), &kernel())
}

#[test]
fn a_cold_manifest_serializes_and_plans_exactly_as_before() {
    let cold = manifest();
    assert!(!cold.agent_templated);
    let text = serde_json::to_string(&cold).unwrap();
    assert!(!text.contains("agent_templated"), "the cold manifest gains no key");
    // A manifest written before the field existed reads back as cold.
    let back: WorkloadManifest = serde_json::from_str(&text).unwrap();
    assert_eq!(back, cold);
    let p = admit(&cold).unwrap();
    // Nothing is added to the agent's disk: the limits carry the recipe's own files only.
    assert_eq!(p.agent_limits.disk, cold.agent_recipe.disk);
    let json = serde_json::to_string(&p).unwrap();
    for name in [TEMPLATE_STORE, SNAPSHOT_MEMORY, SNAPSHOT_STATE] {
        assert!(!json.contains(name), "{name} charged in a cold plan");
    }
    // Same plan, byte for byte, from the round-tripped manifest.
    assert_eq!(serde_json::to_string(&admit(&back).unwrap()).unwrap(), json);
}

#[test]
fn a_templated_agent_recipe_is_charged_per_clone_and_once_for_the_store() {
    let cold = manifest();
    let warm = WorkloadManifest { agent_templated: true, ..manifest() };
    assert!(serde_json::to_string(&warm).unwrap().contains("\"agent_templated\":true"));
    let (c, w) = (admit(&cold).unwrap(), admit(&warm).unwrap());
    let memory = cold.agent_recipe.guest_memory_bytes;
    let cap = |name: &str| {
        w.agent_limits.disk.host_files.iter().find(|f| f.name == name).map(|f| f.cap_bytes)
    };
    assert_eq!(cap(SNAPSHOT_MEMORY), Some(memory));
    assert_eq!(cap(SNAPSHOT_STATE), Some(SNAPSHOT_STATE_BYTES));
    assert_eq!(cap(TEMPLATE_STORE), Some(memory + SNAPSHOT_STATE_BYTES));
    assert_eq!(SNAPSHOT_STATE_BYTES, 16 << 20);
    // Per guest: memory + state; the store is not in any one jail.
    assert_eq!(
        w.agent_limits.host_disk_bytes,
        c.agent_limits.host_disk_bytes + memory + SNAPSHOT_STATE_BYTES
    );
    // Run total: per clone for every agent, plus one store.
    let agents = u64::from(cold.agents);
    assert_eq!(
        w.totals.disk_bytes,
        c.totals.disk_bytes +
            agents * (memory + SNAPSHOT_STATE_BYTES) +
            memory +
            SNAPSHOT_STATE_BYTES
    );
    // World guests are never templated.
    assert_eq!(w.world_limits, c.world_limits);
}

#[test]
fn warm_files_declared_by_hand_are_refused_cold_or_warm() {
    for templated in [false, true] {
        for name in [TEMPLATE_STORE, SNAPSHOT_MEMORY, SNAPSHOT_STATE] {
            let mut m = WorkloadManifest { agent_templated: templated, ..manifest() };
            m.agent_recipe.disk.host_files.push(file(name, 1024));
            assert!(matches!(
                admit(&m),
                Err(AdmissionError::InvalidRecipe { fault: RecipeFault::WarmFileDeclared, .. })
            ));
        }
    }
}
