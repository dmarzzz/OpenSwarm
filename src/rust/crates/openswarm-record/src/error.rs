//! The one error type the crate's boundary speaks: every refusal names what was refused (a file, a
//! line, a field), the operation that failed and, for I/O, the underlying [`std::io::Error`].
//! Nothing here is a bare string.

use std::path::PathBuf;

/// Why a record was refused or could not be read. `Display` is the one-line reason that goes into
/// `replay.json` and the report; `source()` (for the I/O variants) is the OS error.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// The recording declares no format, an unknown one, or a version this binary has no reader
    /// for.
    #[error("recording format {}: {why}", declared.as_deref().unwrap_or("undeclared"))]
    Format {
        /// `name/version` as declared, or `None` when absent.
        declared: Option<String>,
        /// What is wrong with it.
        why: String,
    },
    /// A legacy Python recording (`arena-*.json`): the Rust replayer never reads it; the preserved
    /// reader does.
    #[error(
        "legacy Python recording ({marker} present): use the preserved legacy reader `python -m openswarm.replay`, the Rust replayer does not read it"
    )]
    Legacy {
        /// The file that identified it.
        marker: String,
    },
    /// A record file is not what a bounded, no-follow read may use (a symlink, FIFO, device,
    /// hard-linked file, oversize file, or one that changed while read), or it could not be
    /// opened.
    #[error("{op} {}: {why}", path.display())]
    UnsafeFile {
        /// The file.
        path: PathBuf,
        /// `open`, `fstat`, `read`, `size`.
        op: &'static str,
        /// What was found.
        why: String,
        /// The OS error, when there was one.
        #[source]
        source: Option<std::io::Error>,
    },
    /// A record file fails strict validation: where (file, line, input `seq`, field) and why.
    #[error("{file}{}{}{}: {why}", line.map(|l| format!(":{l}")).unwrap_or_default(), seq.map(|s| format!(" (seq {s})")).unwrap_or_default(), field.map(|f| format!(" field {f:?}")).unwrap_or_default())]
    Validation {
        /// The record file (`inputs.jsonl`, `events.jsonl`, `final.json`, `config.json`,
        /// `world.json`).
        file: &'static str,
        /// 1-based line, for JSON-lines files.
        line: Option<usize>,
        /// The input/event sequence number the line claims, when it has one.
        seq: Option<u64>,
        /// The offending field.
        field: Option<&'static str>,
        /// What is wrong.
        why: String,
    },
    /// The world named by the recording is not in the trusted registry, or its pinned source
    /// digest differs.
    #[error("world {name:?}: {why}")]
    WorldRegistry {
        /// What the recording named.
        name: String,
        /// Why it is refused.
        why: String,
    },
    /// The trusted world could not be started or failed during the replay.
    #[error("world {name:?} (registry entry): {why}")]
    World {
        /// The registry entry.
        name: String,
        /// What happened.
        why: String,
        /// The OS error, for a failed start.
        #[source]
        source: Option<std::io::Error>,
    },
    /// The replay ran and differs from the record.
    #[error("replay does not match the record at {what} {index}")]
    Mismatch {
        /// The event index (0-based), or the number of events for the final state.
        index: usize,
        /// `event` or `final`.
        what: &'static str,
        /// The recorded line (canonical JSON), if any.
        expected: Option<String>,
        /// The replayed line, if any.
        got: Option<String>,
    },
    /// A requirement of a completed run is unmet (the gateway's ledger not reconciled, the report
    /// not built).
    #[error("{what}: {why}")]
    Incomplete {
        /// `ledger`, `report`.
        what: &'static str,
        /// What is missing.
        why: String,
    },
    /// Publishing a record file (`replay.json`, `manifest.json`, `report.md`) failed.
    #[error("{op} {}", path.display())]
    Durability {
        /// The file.
        path: PathBuf,
        /// `create`, `write`, `fsync`, `rename`.
        op: &'static str,
        /// The OS error.
        #[source]
        source: std::io::Error,
    },
}

impl RecordError {
    /// A short kind name (`format`, `legacy`, `unsafeFile`, `validation`, `worldRegistry`, `world`,
    /// `mismatch`, `incomplete`, `durability`) for `replay.json`.
    pub fn kind(&self) -> &'static str {
        match self {
            RecordError::Format { .. } => "format",
            RecordError::Legacy { .. } => "legacy",
            RecordError::UnsafeFile { .. } => "unsafeFile",
            RecordError::Validation { .. } => "validation",
            RecordError::WorldRegistry { .. } => "worldRegistry",
            RecordError::World { .. } => "world",
            RecordError::Mismatch { .. } => "mismatch",
            RecordError::Incomplete { .. } => "incomplete",
            RecordError::Durability { .. } => "durability",
        }
    }

    pub(crate) fn invalid(file: &'static str, why: impl Into<String>) -> RecordError {
        RecordError::Validation { file, line: None, seq: None, field: None, why: why.into() }
    }

    pub(crate) fn at_line(file: &'static str, line: usize, why: impl Into<String>) -> RecordError {
        RecordError::Validation { file, line: Some(line), seq: None, field: None, why: why.into() }
    }

    pub(crate) fn field(
        file: &'static str,
        line: Option<usize>,
        seq: Option<u64>,
        field: &'static str,
        why: impl Into<String>,
    ) -> RecordError {
        RecordError::Validation { file, line, seq, field: Some(field), why: why.into() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_names_the_place() {
        let e = RecordError::field("inputs.jsonl", Some(7), Some(999_999), "seq", "expected 7");
        assert_eq!(e.to_string(), "inputs.jsonl:7 (seq 999999) field \"seq\": expected 7");
        assert_eq!(e.kind(), "validation");
        let e = RecordError::Format { declared: None, why: "absent".into() };
        assert_eq!(e.to_string(), "recording format undeclared: absent");
        let e = RecordError::UnsafeFile {
            path: "/r/inputs.jsonl".into(),
            op: "open",
            why: "a symlink".into(),
            source: Some(std::io::Error::from_raw_os_error(libc::ELOOP)),
        };
        assert!(e.to_string().starts_with("open /r/inputs.jsonl: a symlink"), "{e}");
        assert!(std::error::Error::source(&e).is_some());
    }
}
