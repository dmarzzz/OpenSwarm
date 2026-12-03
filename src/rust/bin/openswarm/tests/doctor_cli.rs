//! `openswarm doctor <spec>` as a user runs it: a spec whose key file is readable by others cannot
//! run, the line says how to fix it, and the key itself is never printed.

use std::{os::unix::fs::PermissionsExt, process::Command};

#[test]
fn a_shared_key_file_fails_with_the_fix_and_the_key_stays_secret() {
    let dir = std::env::temp_dir().join(format!("osw-doctor-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let key = dir.join("openai.key");
    std::fs::write(&key, "sk-do-not-print-me").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    let spec = dir.join("s.toml");
    std::fs::write(
        &spec,
        format!(
            "name = \"d\"\n[world]\nname = \"market\"\n[agents]\ncount = 2\nclient = \"nanocodex\"\nmodel = \"m\"\n\
             [sandbox]\nkind = \"process\"\nreason = \"test\"\n[gateway]\nmode = \"openai\"\nkey_file = \"{}\"\n",
            key.display()
        ),
    )
    .unwrap();
    let doctor = |spec: &std::path::Path| {
        let o =
            Command::new(env!("CARGO_BIN_EXE_openswarm")).arg("doctor").arg(spec).output().unwrap();
        (o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let (code, out) = doctor(&spec);
    assert_eq!(code, Some(1), "{out}");
    let want = format!(
        "FAIL gateway/key-file: gateway.key_file {k} is readable by group or others: chmod 600 {k}",
        k = key.display()
    );
    assert!(out.lines().any(|l| l == want), "{out}");
    assert!(!out.contains("sk-do-not-print-me"), "{out}");

    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (_, out) = doctor(&spec);
    assert!(out.lines().any(|l| l.starts_with("ok   gateway/key-file: ")), "{out}");
    assert!(!out.contains("sk-do-not-print-me"), "{out}");

    std::fs::write(&spec, "name = \"d\"\n[world]\nname = \"market\"\n").unwrap();
    let (code, out) = doctor(&spec);
    assert_eq!(code, Some(1));
    assert!(out.lines().any(|l| l.starts_with("FAIL spec/parse: ")), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}
