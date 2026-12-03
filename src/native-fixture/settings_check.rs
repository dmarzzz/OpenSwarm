// Included in a generated wrapper that imports the exact image's settings.rs.
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args().nth(1).ok_or("usage: settings-check TYPED-CONFIG.json")?;
    let document: Value = serde_json::from_slice(&fs::read(path)?)?;
    let recipes = document["config"]["recipes"].as_array().ok_or("recipes missing")?;
    let mut results = Vec::new();
    for recipe in recipes {
        let mut values: BTreeMap<String, String> =
            serde_json::from_value(recipe["settings"].clone())?;
        let participant = recipe["participant"].as_str().ok_or("participant missing")?;
        values.insert("agent".into(), participant.into());
        values.insert("transport".into(), "vsock".into());
        values.insert("facts".into(), "vsock".into());
        // from_env checks unknown keys before resolve applies typed value checks.
        let env = settings::from_env(
            values
                .iter()
                .map(|(k, v)| (format!("OPENSWARM_{}", k.to_ascii_uppercase()), v.clone())),
        )?;
        let resolved = settings::Settings::resolve(BTreeMap::new(), env)?;
        let vm_mib = recipe["memory_mib"].as_u64().ok_or("VM memory missing")?;
        resolved.check_budget(vm_mib)?;
        let mut missing = values.clone();
        missing.remove("tmp_mib");
        assert!(settings::Settings::resolve(missing, BTreeMap::new()).is_err());
        assert!(resolved.check_budget(resolved.budget_mib() - 1).is_err());
        results.push(json!({"participant":participant,"budget_mib":resolved.budget_mib(),
            "configured_vm_mib":vm_mib,"settings_valid":true,
            "missing_tmp_refused":true,"insufficient_memory_refused":true,
            "actual_guest_memtotal_checked":false}));
    }
    println!("{}", serde_json::to_string_pretty(&results)?);
    Ok(())
}
