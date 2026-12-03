//! The recording format and its version (ADR `src/docs/RUST_RECORDING.md`). A run written by this
//! binary declares `recordFormat: {"name": "openswarm-run", "version": 1}` in `config.json`
//! (written before the world server starts, so the live replay has it) and again in `manifest.json`
//! (both must agree). Replay reads the declaration first and dispatches on it through [`READERS`]:
//! an undeclared, unknown or unsupported format is refused by name, and a legacy Python recording
//! (`arena-*.json`) is refused with the reader that does read it.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{error::RecordError, replay::Verified, world::Hosts};

/// The format this binary writes.
pub const NAME: &str = "openswarm-run";
/// Its version. Bump it when a record this binary writes would not verify under the previous
/// reader.
pub const VERSION: u64 = 1;
/// The largest `config.json`.
pub const MAX_CONFIG: u64 = 1 << 20;
/// The files that identify a legacy Python recording (`src/openswarm/journal.py`).
pub const LEGACY_MARKERS: &[&str] = &[
    "arena-config.json",
    "arena-inputs.jsonl",
    "arena-events.jsonl",
    "arena-final.json",
    "run.json",
];

/// `recordFormat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordFormat {
    /// The format's name.
    pub name: String,
    /// Its version, a whole number from 1.
    pub version: u64,
}

impl RecordFormat {
    /// What this binary writes.
    pub fn current() -> RecordFormat {
        RecordFormat { name: NAME.into(), version: VERSION }
    }

    /// `name/version`.
    pub fn id(&self) -> String {
        format!("{}/{}", self.name, self.version)
    }
}

impl std::fmt::Display for RecordFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.id())
    }
}

/// The declaration as `run` and the manifest write it.
pub fn declaration() -> Value {
    json!(RecordFormat::current())
}

/// Where the binary that wrote a record came from: the canonical commit, the donor commit it was
/// imported from and the sha256 over the workspace's source bytes, as the host binary's build
/// script sets them (`OPENSWARM_COMMIT`, `OPENSWARM_DONOR_COMMIT`, `OPENSWARM_SOURCE_SHA256`). A
/// build without one records `null` for it. Build it with [`crate::build_provenance!`] at the
/// binary's call site, where those variables are visible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Provenance {
    /// The recording format.
    pub record_format: RecordFormat,
    /// `OPENSWARM_COMMIT`.
    pub commit: Option<String>,
    /// `OPENSWARM_DONOR_COMMIT`.
    pub donor_commit: Option<String>,
    /// `OPENSWARM_SOURCE_SHA256`.
    pub source_sha256: Option<String>,
    /// Which SDK resolution ran the world: `dev` (a checkout) or `installed`; `None` before a
    /// world is resolved.
    #[serde(default)]
    pub world_via: Option<String>,
    /// `OPENSWARM_DEV_ROOT` in the environment at run time, when set (how `run` found the
    /// checkout).
    #[serde(default)]
    pub dev_root: Option<String>,
    /// The sealed-file profile in force (`native` or `dev`, [`crate::sealed::Profile`]).
    #[serde(default)]
    pub profile: Option<String>,
}

impl Provenance {
    /// The provenance block from what a build script set (`None` where it set nothing).
    pub fn new(
        commit: Option<&str>,
        donor_commit: Option<&str>,
        source_sha256: Option<&str>,
    ) -> Provenance {
        let some = |s: Option<&str>| s.filter(|s| !s.is_empty()).map(str::to_string);
        Provenance {
            record_format: RecordFormat::current(),
            commit: some(commit),
            donor_commit: some(donor_commit),
            source_sha256: some(source_sha256),
            world_via: None,
            dev_root: std::env::var("OPENSWARM_DEV_ROOT").ok().filter(|s| !s.is_empty()),
            profile: Some(crate::sealed::Profile::current().name().to_string()),
        }
    }

    /// With the SDK resolution the world used (`world.json`'s `via`).
    pub fn with_world_via(mut self, via: &str) -> Provenance {
        self.world_via = Some(via.to_string());
        self
    }
}

/// The [`Provenance`] of the crate this expands in: `option_env!` is read at the call site, so the
/// host binary's build-script variables are seen and a build without them records `null`.
#[macro_export]
macro_rules! build_provenance {
    () => {
        $crate::format::Provenance::new(
            option_env!("OPENSWARM_COMMIT"),
            option_env!("OPENSWARM_DONOR_COMMIT"),
            option_env!("OPENSWARM_SOURCE_SHA256"),
        )
    };
}

/// A reader: verifies the run directory and answers what it found, or refuses. The third argument
/// is where an SDK world program's stderr goes (a new file in a trusted directory), or `None` to
/// discard it.
pub type Reader = fn(&Path, &Hosts, Option<&Path>) -> Result<Verified, RecordError>;

/// The dispatch table: `(name, version) → reader`. One entry per format this binary can verify.
pub const READERS: &[(&str, u64, Reader)] = &[(NAME, VERSION, crate::replay::v1::verify)];

/// A reader that replays with a caller-supplied world ([`crate::replay::verify_with`]).
pub type SuppliedReader =
    fn(&Path, Box<dyn openswarm_engine::World>) -> Result<Verified, RecordError>;

/// The supplied-world dispatch table, one entry per format, as [`READERS`].
pub const SUPPLIED_READERS: &[(&str, u64, SuppliedReader)] =
    &[(NAME, VERSION, crate::replay::v1::verify_with)];

/// The supplied-world reader for `fmt`, or the same refusal as [`reader`].
pub fn supplied_reader(fmt: &RecordFormat) -> Result<SuppliedReader, RecordError> {
    reader(fmt)?;
    SUPPLIED_READERS
        .iter()
        .find(|(n, v, _)| *n == fmt.name && *v == fmt.version)
        .map(|(_, _, r)| *r)
        .ok_or_else(|| RecordError::Format {
            declared: Some(fmt.id()),
            why: "no supplied-world reader in this binary".into(),
        })
}

/// The reader for `fmt`, or a refusal naming the formats this binary has.
pub fn reader(fmt: &RecordFormat) -> Result<Reader, RecordError> {
    READERS
        .iter()
        .find(|(n, v, _)| *n == fmt.name && *v == fmt.version)
        .map(|(_, _, r)| *r)
        .ok_or_else(|| {
            let known: Vec<String> = READERS.iter().map(|(n, v, _)| format!("{n}/{v}")).collect();
            RecordError::Format {
                declared: Some(fmt.id()),
                why: format!("no reader in this binary (readers: {})", known.join(", ")),
            }
        })
}

/// The `recordFormat` field of a parsed document (`file` names it in the refusal).
pub fn of_document(
    file: &'static str,
    doc: &serde_json::Map<String, Value>,
) -> Result<RecordFormat, RecordError> {
    let Some(v) = doc.get("recordFormat") else {
        return Err(RecordError::Format {
            declared: None,
            why: format!("{file} declares no recordFormat"),
        });
    };
    let fmt: RecordFormat = serde_json::from_value(v.clone()).map_err(|e| RecordError::Format {
        declared: Some(crate::strict::cut(&v.to_string(), 80)),
        why: format!("{file}: recordFormat is {{name, version}}: {e}"),
    })?;
    if fmt.version == 0 || fmt.name.is_empty() || fmt.name.len() > 64 {
        return Err(RecordError::Format {
            declared: Some(fmt.id()),
            why: "name 1..=64 bytes, version from 1".into(),
        });
    }
    Ok(fmt)
}

/// What `run` declares: the format from `config.json`, agreeing with `manifest.json` when that
/// exists. Refuses a legacy Python recording by its marker file, and a run without a declaration.
pub fn declared(run: &Path) -> Result<RecordFormat, RecordError> {
    for m in LEGACY_MARKERS {
        if crate::safe::exists(&run.join(m)) {
            return Err(RecordError::Legacy { marker: (*m).to_string() });
        }
    }
    let config_path = run.join(crate::files::CONFIG);
    if !crate::safe::exists(&config_path) {
        return Err(RecordError::Format {
            declared: None,
            why: format!("{} is not a recording: no {}", run.display(), crate::files::CONFIG),
        });
    }
    let mut budget = crate::safe::Budget::new(MAX_CONFIG + crate::replay::MAX_MANIFEST);
    let raw = crate::safe::read(&config_path, MAX_CONFIG, &mut budget)?;
    let config = crate::strict::document(crate::files::CONFIG, &raw)?;
    let fmt = of_document(crate::files::CONFIG, &config)?;
    let manifest_path = run.join(crate::files::MANIFEST);
    if crate::safe::exists(&manifest_path) {
        let raw = crate::safe::read(&manifest_path, crate::replay::MAX_MANIFEST, &mut budget)?;
        let manifest = crate::strict::document(crate::files::MANIFEST, &raw)?;
        let m = of_document(crate::files::MANIFEST, &manifest)?;
        if m != fmt {
            return Err(RecordError::Format {
                declared: Some(fmt.id()),
                why: format!("manifest.json declares {m} instead"),
            });
        }
    }
    Ok(fmt)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("osr-format-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn provenance_records_nulls_for_what_a_build_did_not_set() {
        let p = Provenance::new(Some("abc"), None, Some("")).with_world_via("dev");
        assert_eq!(p.record_format, RecordFormat::current());
        assert_eq!(
            (p.commit.as_deref(), p.donor_commit.as_deref(), p.source_sha256.as_deref()),
            (Some("abc"), None, None)
        );
        assert_eq!(p.world_via.as_deref(), Some("dev"));
        assert!(matches!(p.profile.as_deref(), Some("dev" | "native")));
        let v = json!(p);
        assert!(v["donorCommit"].is_null() && v["recordFormat"]["version"] == 1, "{v}");
        let p2 = build_provenance!();
        assert_eq!(p2.record_format.id(), "openswarm-run/1");
    }

    #[test]
    fn declaration_round_trips_and_dispatches() {
        let f = RecordFormat::current();
        assert_eq!(f.id(), "openswarm-run/1");
        assert_eq!(declaration(), json!({"name": "openswarm-run", "version": 1}));
        assert!(reader(&f).is_ok());
        let e = reader(&RecordFormat { name: NAME.into(), version: 2 }).unwrap_err();
        assert_eq!(
            e.to_string(),
            "recording format openswarm-run/2: no reader in this binary (readers: openswarm-run/1)"
        );
        let e = reader(&RecordFormat { name: "other".into(), version: 1 }).unwrap_err();
        assert!(matches!(e, RecordError::Format { .. }));
    }

    #[test]
    fn undeclared_unknown_and_legacy_are_refused_by_name() {
        let d = dir("decl");
        let e = declared(&d).unwrap_err();
        assert!(e.to_string().contains("no config.json"), "{e}");
        std::fs::write(d.join("config.json"), "{\"agents\":2}\n").unwrap();
        let e = declared(&d).unwrap_err();
        assert_eq!(
            e.to_string(),
            "recording format undeclared: config.json declares no recordFormat"
        );
        std::fs::write(d.join("config.json"), "{\"agents\":2,\"recordFormat\":\"v1\"}\n").unwrap();
        let e = declared(&d).unwrap_err();
        assert!(
            matches!(&e, RecordError::Format { declared: Some(s), .. } if s == "\"v1\""),
            "{e}"
        );
        std::fs::write(
            d.join("config.json"),
            "{\"agents\":2,\"recordFormat\":{\"name\":\"openswarm-run\",\"version\":1}}\n",
        )
        .unwrap();
        assert_eq!(declared(&d).unwrap(), RecordFormat::current());
        std::fs::write(
            d.join("manifest.json"),
            "{\"recordFormat\":{\"name\":\"openswarm-run\",\"version\":3}}\n",
        )
        .unwrap();
        let e = declared(&d).unwrap_err();
        assert!(e.to_string().contains("manifest.json declares openswarm-run/3"), "{e}");
        std::fs::write(
            d.join("manifest.json"),
            "{\"recordFormat\":{\"name\":\"openswarm-run\",\"version\":1}}\n",
        )
        .unwrap();
        assert!(declared(&d).is_ok());
        // a legacy Python recording, even one that also has a config.json
        std::fs::write(d.join("arena-inputs.jsonl"), "").unwrap();
        let e = declared(&d).unwrap_err();
        assert!(
            matches!(&e, RecordError::Legacy { marker } if marker == "arena-inputs.jsonl"),
            "{e}"
        );
        assert!(e.to_string().contains("python -m openswarm.replay"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
