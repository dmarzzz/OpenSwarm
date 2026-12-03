//! openswarm-bundle: the world bundle document, `openswarm.world-bundle.v1`
//! (`src/docs/RUST_WORLD_GUESTS.md` §3a), and the raw drive that carries it to a world guest
//! (`src/docs/WORLD_DRIVES.md`).
//!
//! A custom world leaves the author's machine as one canonical JSON text, `{"schema", "manifest":
//! {"name", "entry", "api"}, "files": {<name>.py: <source>}}`, whose identity is the SHA-256 of
//! its canonical bytes (`settings.bundle_sha256`). `openswarm build` packs it, `check` and `plan`
//! verify it, the lifecycle helper (`openswarm-lifecycle`) writes it onto a world drive, and
//! `swarm-init` in the world guest decodes and verifies it before a byte of it is parsed as Python.
//! This crate is a leaf shared by all of them: it depends only on `openswarm-json` and
//! `openswarm-proto`, and nothing here imports a program, opens a directory or reads the
//! filesystem.
//!
//! ```text
//!   sources ──pack──► canonical bytes ──sha256──► BundleSha256 (the world's identity)
//!   bytes ──parse: size, strict JSON, canonical == bytes, known keys, manifest, files──► Bundle
//!   document ──drive::encode──► a 64 KiB header, N bytes, zeros ──sha256──► DriveSha256
//!   guest: whole device ──drive::verify (expected)──► document ──verify (bundle_sha256)──► Bundle
//! ```
//!
//! [`parse`] decodes a document and [`verify`] additionally requires the expected digest; both are
//! strict and bounded before anything is looked at: at most [`MAX_BUNDLE`] bytes, the one strict
//! parser ([`openswarm_json::parse`]: duplicate keys, depth, value count, non-finite numbers and
//! trailing data refused), then `canonical(value) == bytes`, then known keys only, the manifest
//! rules ([`validate_manifest`]: [`SCHEMA`], an `entry` of at most [`MAX_ENTRY`] bytes) and the
//! file rules (at most [`MAX_FILES`] files of at most [`MAX_FILE`] bytes each). [`pack`] builds a
//! document from sources. [`drive`] is the block-device form: [`drive::encode`] is a pure function
//! of the document, so [`DriveSha256`] is one value per world; [`drive::decode`] and
//! [`drive::verify`] are the guest's readers, over at most [`MAX_DRIVE`] bytes; [`drive_sha256`]
//! hashes an image.
//!
//! Trust and invariants. A document that fails any step has no digest, and a [`Bundle`] exists only
//! for a text that passed every step. [`BundleSha256`] (the document) and [`DriveSha256`] (the
//! artifact) are different types, so a recipe cannot confuse them. No [`BundleError`] variant
//! carries bundle content. The drive has no filesystem, so no partition or filesystem parser in the
//! guest sees author-written bytes before the digest check.
#![warn(missing_docs)]

pub mod drive;

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// The only schema.
pub const SCHEMA: &str = "openswarm.world-bundle.v1";
/// Historical manifest version emitted by [`pack`]. Typed manifests use api 2; wire API is
/// separate.
pub const API: u64 = 1;
/// The largest bundle document, in bytes.
pub const MAX_BUNDLE: usize = 512 << 10;
/// The largest source file, in UTF-8 bytes.
pub const MAX_FILE: usize = 64 << 10;
/// Most files in a bundle.
pub const MAX_FILES: usize = 32;
/// The largest bundle drive artifact, in bytes.
pub const MAX_DRIVE: usize = 4 << 20;
/// Longest `entry`, in bytes.
pub const MAX_ENTRY: usize = 64;

/// Why a text is not a bundle. No variant carries bundle content.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BundleError {
    /// Empty, or over [`MAX_BUNDLE`].
    #[error("a bundle is 1 to {MAX_BUNDLE} bytes, not {bytes}")]
    Size {
        /// What was given.
        bytes: usize,
    },
    /// Not strict JSON (the parser's reason).
    #[error("bundle JSON: {0}")]
    Json(String),
    /// Strict JSON, but not the canonical encoding of its own value.
    #[error("a bundle is canonical JSON (sorted keys, no spaces, ASCII escapes)")]
    NotCanonical,
    /// The top-level shape, schema or manifest is wrong.
    #[error("bundle {0}")]
    Shape(&'static str),
    /// A file is wrong; the name is one the file rules already bounded.
    #[error("bundle file {name:?}: {why}")]
    File {
        /// The file name (at most 51 bytes of a plain name, or `?` when not a plain name).
        name: String,
        /// What is wrong.
        why: &'static str,
    },
    /// The digest is not the expected one.
    #[error("bundle digest {actual} is not the registered {expected}")]
    Digest {
        /// What was registered.
        expected: String,
        /// What the document has.
        actual: String,
    },
    /// The drive artifact is over [`MAX_DRIVE`].
    #[error("a bundle drive is at most {MAX_DRIVE} bytes, not {bytes}")]
    DriveSize {
        /// What was given.
        bytes: usize,
    },
}

/// The document digest: SHA-256 of the canonical bundle bytes, 64 lowercase hex. This is the
/// registered `settings.bundle_sha256` and what the guest's `Fact::World` carries.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BundleSha256(String);

impl BundleSha256 {
    /// The hex digest.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for BundleSha256 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The drive artifact hash: SHA-256 of the whole drive image, 64 lowercase hex. The helper's
/// `Artifact.sha256` for the bundle drive; never the document digest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DriveSha256(String);

impl DriveSha256 {
    /// The hex digest.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DriveSha256 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A decoded bundle: validated, with its digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    name: String,
    entry: String,
    files: BTreeMap<String, String>,
    digest: BundleSha256,
    manifest: Value,
}

impl Bundle {
    /// The world's name, `[a-z][a-z0-9-]{2,39}`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// `module:Class`, the module among the files.
    pub fn entry(&self) -> &str {
        &self.entry
    }

    /// The files, by name (sorted): flat `<name>.py` to UTF-8 source.
    pub fn files(&self) -> &BTreeMap<String, String> {
        &self.files
    }

    /// The document digest.
    pub fn digest(&self) -> &BundleSha256 {
        &self.digest
    }

    /// The checked manifest, including api-2 parameter declarations when present.
    pub fn manifest(&self) -> &Value {
        &self.manifest
    }
}

/// Validate a data-only manifest using the same envelope and parameter rules as [`parse`].
/// Historical api 1 is readable; launch callers must additionally require api 2. Entry syntax
/// is checked here, while [`parse`] also verifies that its module exists in the bundle files.
pub fn validate_manifest(value: &Value) -> Result<(), BundleError> {
    let manifest = value.as_object().ok_or(BundleError::Shape("manifest is an object"))?;
    ints_fit(value)?;
    match manifest.get("api").and_then(Value::as_u64) {
        Some(1) => only_keys(
            manifest,
            &["api", "entry", "name"],
            "manifest has exactly name, entry and api",
        )?,
        Some(2) => {
            if !["api", "entry", "name", "params"].iter().all(|key| manifest.contains_key(*key)) ||
                manifest.keys().any(|key| {
                    !["api", "entry", "name", "params", "constraints"].contains(&key.as_str())
                })
            {
                return Err(BundleError::Shape(
                    "api-2 manifest needs name, entry, api, params and optional constraints",
                ));
            }
            openswarm_proto::params::validate_schema_params(
                &Value::Object(manifest.clone()),
                &BTreeMap::new(),
                1000,
            )
            .map_err(|_| BundleError::Shape("api-2 parameter schema is invalid"))?;
        }
        _ => return Err(BundleError::Shape("manifest api is 1 (historical) or 2 (typed)")),
    }
    if manifest.get("name").and_then(Value::as_str).is_none_or(|s| !is_name(s)) {
        return Err(BundleError::Shape("manifest name is [a-z][a-z0-9-]{2,39}"));
    }
    if manifest.get("entry").and_then(Value::as_str).is_none_or(|s| !is_entry_name(s)) {
        return Err(BundleError::Shape("manifest entry is module:Class"));
    }
    Ok(())
}

/// Decode `raw` as a bundle: bounds, strict JSON, canonical form, shape, manifest and file rules,
/// in that order. The digest is over the canonical bytes, which the check made equal to `raw`.
pub fn parse(raw: &[u8]) -> Result<Bundle, BundleError> {
    if raw.is_empty() || raw.len() > MAX_BUNDLE {
        return Err(BundleError::Size { bytes: raw.len() });
    }
    let value = openswarm_json::parse(raw).map_err(|e| BundleError::Json(e.to_string()))?;
    ints_fit(&value)?;
    let canonical = openswarm_proto::canonical(&value);
    if canonical.as_bytes() != raw {
        return Err(BundleError::NotCanonical);
    }
    let Value::Object(doc) = value else { return Err(BundleError::Shape("is a JSON object")) };
    only_keys(&doc, &["files", "manifest", "schema"], "has exactly schema, manifest and files")?;
    if doc.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
        return Err(BundleError::Shape("schema is not openswarm.world-bundle.v1"));
    }
    let Some(Value::Object(manifest)) = doc.get("manifest") else {
        return Err(BundleError::Shape("manifest is an object"));
    };
    validate_manifest(&Value::Object(manifest.clone()))?;
    let name = match manifest.get("name") {
        Some(Value::String(n)) if is_name(n) => n.clone(),
        _ => return Err(BundleError::Shape("manifest name is [a-z][a-z0-9-]{2,39}")),
    };
    let Some(Value::Object(files)) = doc.get("files") else {
        return Err(BundleError::Shape("files is an object"));
    };
    if files.is_empty() || files.len() > MAX_FILES {
        return Err(BundleError::Shape("files holds 1 to 32 files"));
    }
    let mut out = BTreeMap::new();
    for (file, source) in files {
        if !is_file_name(file) {
            return Err(BundleError::File {
                name: if file.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)) {
                    file.chars().take(51).collect()
                } else {
                    "?".into()
                },
                why: "a file is a flat [A-Za-z_][A-Za-z_0-9]{0,47}.py",
            })
        }
        let Value::String(src) = source else {
            return Err(BundleError::File { name: file.clone(), why: "source is text" });
        };
        if src.len() > MAX_FILE {
            return Err(BundleError::File { name: file.clone(), why: "source is over 65536 bytes" });
        }
        if src.contains('\0') {
            return Err(BundleError::File { name: file.clone(), why: "source contains NUL" });
        }
        out.insert(file.clone(), src.clone());
    }
    let entry = match manifest.get("entry") {
        Some(Value::String(e)) if is_entry(e, &out) => e.clone(),
        _ => {
            return Err(BundleError::Shape(
                "manifest entry is module:Class with module among the files",
            ))
        }
    };
    let digest = BundleSha256(hex::encode(Sha256::digest(canonical.as_bytes())));
    Ok(Bundle { name, entry, files: out, digest, manifest: Value::Object(manifest.clone()) })
}

/// [`parse`], then require the digest to be `expected` (64 lowercase hex). A mismatch is
/// [`BundleError::Digest`]; the guest answers it with `done: bundle digest differs`.
pub fn verify(raw: &[u8], expected: &str) -> Result<Bundle, BundleError> {
    let bundle = parse(raw)?;
    if bundle.digest.as_str() != expected {
        return Err(BundleError::Digest {
            expected: expected.chars().take(64).collect(),
            actual: bundle.digest.0,
        });
    }
    Ok(bundle)
}

/// The hash of a bundle drive artifact (the whole image, at most [`MAX_DRIVE`] bytes). It is not
/// the document digest: a drive holds `bundle.json` inside a filesystem.
pub fn drive_sha256(image: &[u8]) -> Result<DriveSha256, BundleError> {
    if image.len() > MAX_DRIVE {
        return Err(BundleError::DriveSize { bytes: image.len() });
    }
    Ok(DriveSha256(hex::encode(Sha256::digest(image))))
}

/// Build the canonical bytes of a bundle from already-read sources (the packer's last step; the
/// directory reading that feeds it is the CLI's). The result is validated by [`parse`] before it
/// is returned, so what comes back always decodes.
pub fn pack(
    name: &str,
    entry: &str,
    files: &BTreeMap<String, String>,
) -> Result<Vec<u8>, BundleError> {
    let mut manifest = Map::new();
    manifest.insert("api".into(), API.into());
    manifest.insert("entry".into(), entry.into());
    manifest.insert("name".into(), name.into());
    let mut doc = Map::new();
    doc.insert("schema".into(), SCHEMA.into());
    doc.insert("manifest".into(), Value::Object(manifest));
    doc.insert(
        "files".into(),
        Value::Object(files.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect()),
    );
    let raw = openswarm_proto::canonical(&Value::Object(doc)).into_bytes();
    parse(&raw)?;
    Ok(raw)
}

/// Every integer fits a signed 64-bit (the legacy rule; the strict parser already bounds depth,
/// so this walk is bounded too).
fn ints_fit(v: &Value) -> Result<(), BundleError> {
    match v {
        Value::Number(n) if n.as_i64().is_none() && n.as_u64().is_some() => {
            Err(BundleError::Json("an integer over 2^63-1".into()))
        }
        Value::Array(a) => a.iter().try_for_each(ints_fit),
        Value::Object(m) => m.values().try_for_each(ints_fit),
        _ => Ok(()),
    }
}

fn only_keys(m: &Map<String, Value>, keys: &[&str], why: &'static str) -> Result<(), BundleError> {
    if m.len() == keys.len() && keys.iter().all(|k| m.contains_key(*k)) {
        Ok(())
    } else {
        Err(BundleError::Shape(why))
    }
}

/// `[a-z][a-z0-9-]{2,39}`
fn is_name(s: &str) -> bool {
    let b = s.as_bytes();
    (3..=40).contains(&b.len()) &&
        b[0].is_ascii_lowercase() &&
        b[1..].iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// `[A-Za-z_][A-Za-z_0-9]{0,47}`
fn is_identifier(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=48).contains(&b.len()) &&
        (b[0].is_ascii_alphabetic() || b[0] == b'_') &&
        b[1..].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

/// `<identifier>.py`
fn is_file_name(s: &str) -> bool {
    s.strip_suffix(".py").is_some_and(is_identifier)
}

/// `[A-Za-z0-9:._-]{1,64}`, and more exactly `module:Class` with `module.py` among `files`.
fn is_entry(s: &str, files: &BTreeMap<String, String>) -> bool {
    is_entry_name(s) &&
        s.split_once(':').is_some_and(|(module, _)| files.contains_key(&format!("{module}.py")))
}

fn is_entry_name(s: &str) -> bool {
    (1..=MAX_ENTRY).contains(&s.len()) &&
        s.split_once(':')
            .is_some_and(|(module, class)| is_identifier(module) && is_identifier(class))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ECHO: &[u8] = include_bytes!("../../../tests/fixtures/bundle-echo/bundle.json");
    const ECHO_SHA256: &str = include_str!("../../../tests/fixtures/bundle-echo/bundle.sha256");

    fn files(src: &str) -> BTreeMap<String, String> {
        BTreeMap::from([("w.py".to_string(), src.to_string())])
    }

    fn small() -> Vec<u8> {
        pack("tiny", "w:W", &files("class W: pass\n")).unwrap()
    }

    #[test]
    fn the_echo_fixture_has_the_pinned_digest() {
        let b = parse(ECHO).unwrap();
        assert_eq!(b.digest().as_str(), ECHO_SHA256.trim());
        assert_eq!(b.digest().as_str(), hex::encode(Sha256::digest(ECHO)));
        assert_eq!((b.name(), b.entry()), ("echo", "echo:Echo"));
        assert_eq!(b.files().keys().collect::<Vec<_>>(), ["echo.py"]);
        assert!(verify(ECHO, ECHO_SHA256.trim()).is_ok());
        let e = verify(ECHO, &"0".repeat(64)).unwrap_err();
        assert!(matches!(e, BundleError::Digest { .. }), "{e}");
    }

    #[test]
    fn pack_round_trips_and_one_byte_changes_the_digest() {
        let raw = small();
        let a = parse(&raw).unwrap();
        let mut other = raw;
        let i = other.windows(4).position(|w| w == b"pass").unwrap();
        other[i] = b'P';
        let b = parse(&other).unwrap();
        assert_ne!(a.digest(), b.digest());
        assert_eq!(a.files()["w.py"], "class W: pass\n");
    }

    #[test]
    fn typed_manifest_is_validated_and_bound_by_the_bundle_identity() {
        let mut document = serde_json::json!({
            "schema": SCHEMA,
            "manifest": {"name":"counter", "entry":"w:W", "api":2,
                "params":{"count":{"type":"int", "default":2, "min":1, "max":5}}},
            "files":{"w.py":"class W: pass\n"}
        });
        let first = parse(openswarm_proto::canonical(&document).as_bytes()).unwrap();
        assert_eq!(first.manifest(), &document["manifest"]);
        document["manifest"]["params"]["count"]["default"] = Value::from(3);
        let second = parse(openswarm_proto::canonical(&document).as_bytes()).unwrap();
        assert_ne!(first.digest(), second.digest());
        document["manifest"]["params"]["count"]["default"] = Value::from(6);
        assert!(matches!(
            parse(openswarm_proto::canonical(&document).as_bytes()),
            Err(BundleError::Shape(_))
        ));
    }

    #[test]
    fn strict_json_faults_are_refused() {
        let raw = String::from_utf8(small()).unwrap();
        // non-canonical spacing
        let e = parse(raw.replace("\"api\":1", "\"api\": 1").as_bytes()).unwrap_err();
        assert_eq!(e, BundleError::NotCanonical);
        // trailing bytes
        // trailing whitespace is legal JSON, so the canonical check is what refuses it
        assert_eq!(parse(format!("{raw} ").as_bytes()).unwrap_err(), BundleError::NotCanonical);
        assert!(matches!(parse(format!("{raw}x").as_bytes()).unwrap_err(), BundleError::Json(_)));
        assert!(matches!(
            parse(format!("{raw}\n").as_bytes()).unwrap_err(),
            BundleError::NotCanonical
        ));
        // duplicate key: the strict parser sees it before any value could normalise it
        let dup = raw.replace("\"api\":1", "\"api\":1,\"api\":1");
        assert!(
            matches!(parse(dup.as_bytes()).unwrap_err(), BundleError::Json(ref m) if m.contains("duplicate key"))
        );
        // 1e999, 2^63 and NaN never reach the shape check
        for api in ["1e999", "9223372036854775808", "NaN"] {
            let e =
                parse(raw.replace("\"api\":1", &format!("\"api\":{api}")).as_bytes()).unwrap_err();
            assert!(!matches!(e, BundleError::Shape(_)), "{api}: {e}");
        }
        // depth 65 inside a file value's place
        let deep = format!("{}{}", "[".repeat(65), "]".repeat(65));
        let e = parse(raw.replace("\"class W: pass\\n\"", &deep).as_bytes()).unwrap_err();
        assert!(matches!(e, BundleError::Json(ref m) if m.contains("nesting over 64")), "{e}");
        assert_eq!(parse(b"").unwrap_err(), BundleError::Size { bytes: 0 });
        assert_eq!(
            parse(&vec![b' '; MAX_BUNDLE + 1]).unwrap_err(),
            BundleError::Size { bytes: MAX_BUNDLE + 1 }
        );
        assert!(matches!(parse(b"[]").unwrap_err(), BundleError::Shape(_)));
    }

    #[test]
    fn unknown_keys_and_wrong_manifests_are_refused() {
        let raw = String::from_utf8(small()).unwrap();
        let cases = [
            ("{\"files\"", "{\"extra\":1,\"files\""),
            ("\"api\":1,", "\"api\":1,\"debug\":true,"),
            ("\"api\":1", "\"api\":2"),
            ("\"api\":1", "\"api\":\"1\""),
            ("\"name\":\"tiny\"", "\"name\":\"Tiny\""),
            ("\"name\":\"tiny\"", "\"name\":\"ab\""),
            ("\"entry\":\"w:W\"", "\"entry\":\"x:W\""),
            ("\"entry\":\"w:W\"", "\"entry\":\"w\""),
            ("\"entry\":\"w:W\"", "\"entry\":\"w:W:W\""),
            ("\"entry\":\"w:W\"", "\"entry\":\"w:W!\""),
            ("openswarm.world-bundle.v1", "openswarm.world-bundle.v2"),
        ];
        for (from, to) in cases {
            let doc = raw.replace(from, to);
            assert!(doc != raw, "{from} not found");
            // re-canonicalise so only the shape fails
            let v: Value = serde_json::from_str(&doc).unwrap();
            let doc = openswarm_proto::canonical(&v);
            let e = parse(doc.as_bytes()).unwrap_err();
            assert!(matches!(e, BundleError::Shape(_)), "{to}: {e}");
        }
        let long = format!("w:{}", "W".repeat(63));
        assert!(pack("tiny", &long, &files("x")).is_err());
    }

    #[test]
    fn file_rules() {
        let bad = |name: &str, src: &str| {
            pack("tiny", "w:W", &{
                let mut f = files("class W: pass\n");
                f.insert(name.into(), src.into());
                f
            })
            .unwrap_err()
        };
        assert!(
            matches!(bad("notes.txt", "x"), BundleError::File { why, .. } if why.contains("flat"))
        );
        assert!(matches!(bad("sub/a.py", "x"), BundleError::File { ref name, .. } if name == "?"));
        assert!(
            matches!(bad("a.py", "x\0y"), BundleError::File { why, .. } if why.contains("NUL"))
        );
        assert!(
            matches!(bad("a.py", &"x".repeat(MAX_FILE + 1)), BundleError::File { why, .. } if why.contains("over"))
        );
        assert!(pack("tiny", "w:W", &{
            let mut f = files("class W: pass\n");
            f.insert("a.py".into(), "x".repeat(MAX_FILE));
            f
        })
        .is_ok());
        let mut many = files("class W: pass\n");
        for i in 0..MAX_FILES {
            many.insert(format!("f{i}.py"), "x".into());
        }
        assert!(matches!(pack("tiny", "w:W", &many).unwrap_err(), BundleError::Shape(_)));
        assert!(matches!(
            pack("tiny", "w:W", &BTreeMap::new()).unwrap_err(),
            BundleError::Shape(_)
        ));
        // a non-text source
        let raw = String::from_utf8(small()).unwrap().replace("\"class W: pass\\n\"", "1");
        assert!(
            matches!(parse(raw.as_bytes()).unwrap_err(), BundleError::File { why, .. } if why == "source is text")
        );
    }

    #[test]
    fn the_drive_hash_is_its_own_type_and_bound() {
        let d = drive_sha256(ECHO).unwrap();
        assert_eq!(d.as_str(), ECHO_SHA256.trim(), "same bytes, same sha; different type");
        assert_eq!(
            drive_sha256(&vec![0; MAX_DRIVE + 1]).unwrap_err(),
            BundleError::DriveSize { bytes: MAX_DRIVE + 1 }
        );
        assert!(drive_sha256(&[]).is_ok());
    }
}
