//! `openswarm bench` as a process: a quick run of the cheap measurements writes one valid
//! bench.json with every field, a unit and a direction for each, and a reason for each null.

use std::process::Command;

use serde_json::Value;

#[test]
fn quick_gateway_only_writes_a_complete_bench_json() {
    let dir = std::path::PathBuf::from(format!("/tmp/osw-bench-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("bench.json");
    let o = Command::new(env!("CARGO_BIN_EXE_openswarm"))
        .args(["bench", "--quick", "--only", "gateway,firecracker", "--out"])
        .arg(&out)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let d: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();

    let units = d["units"].as_object().unwrap();
    assert_eq!(units.len(), 13, "{units:?}");
    for (k, u) in units {
        assert!(d.get(k).is_some(), "{k} at the top level");
        assert!(["lower", "higher"].contains(&u["better"].as_str().unwrap()), "{k}: {u}");
        assert!(u["unit"].is_string(), "{k}: {u}");
        assert_eq!(d[k].is_null(), d["skipped"].get(k).is_some(), "{k}: null exactly when skipped");
    }
    for k in ["gateway_added_latency_us_p50", "gateway_added_latency_us_p99"] {
        assert!(d[k].is_number(), "{k}: {}", d["skipped"]);
    }
    assert_eq!(d["skipped"]["edge_act_rtt_us_p50"], "not selected (--only)");
    assert!(d["skipped"]["firecracker_boot_ms_p50"].is_string());
    assert_eq!(d["quick"], true);
    assert!(d["openswarm"]["version"].is_string() && d["openswarm"]["commit"].is_string());
    assert!(d["atMs"].as_u64().unwrap() > 0);
    assert!(d["machine"]["cores"].as_u64().unwrap() > 0);
    assert!(d["machine"].get("hostname").is_none());
    std::fs::remove_dir_all(&dir).unwrap();

    let bad = Command::new(env!("CARGO_BIN_EXE_openswarm"))
        .args(["bench", "--only", "nope"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains(r#"--only "nope": one of edge, world"#));
}
