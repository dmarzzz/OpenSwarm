//! Following one run directory: one [`Tail`] per JSONL record file, plus `final.json` and the
//! seal (`manifest.json` with `replay.json`, or a native run's `public/seal.json`) once each can
//! be read, all pushed into a [`Merge`]. The [`Layout`] decides where each source is read; a
//! source the layout has no file for is never looked for.

use std::{collections::BTreeMap, io, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    merge::{Merge, Pos},
    source::{self, Layout, Source, Tail},
};

/// What one poll found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Polled {
    /// Lines pushed into the merge.
    pub lines: usize,
    /// Record bytes read.
    pub bytes: usize,
    /// The manifest was read in this poll: every file has been read to its end, and nothing more
    /// will come.
    pub sealed: bool,
}

/// One source's share of the coverage document: whether its file was there and what was read of
/// it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    /// The source's wire name ([`Source::as_str`]).
    pub source: &'static str,
    /// Its path relative to the run directory.
    pub file: String,
    /// Whether the file existed when last looked for.
    pub present: bool,
    /// Complete lines read (JSONL), or 1 for a document that was read.
    pub lines: u64,
    /// Lines that were not a JSON object (dropped).
    pub bad: u64,
    /// Lines over the line cap (dropped).
    pub oversized: u64,
}

/// The tails of one run and what has been read of its documents.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Follow {
    tails: BTreeMap<Source, Tail>,
    final_read: bool,
    replay_read: bool,
    sealed: bool,
    /// Lines that were not a JSON object, per file (dropped, counted).
    pub bad: BTreeMap<Source, u64>,
    /// Files seen to exist, per source.
    #[serde(default)]
    present: BTreeMap<Source, bool>,
}

impl Follow {
    /// Whether the seal has been read.
    pub fn sealed(&self) -> bool {
        self.sealed
    }

    /// Lines dropped for exceeding the line cap, over every file.
    pub fn oversized(&self) -> u64 {
        self.tails.values().map(|t| t.oversized).sum()
    }

    /// Every source `layout` expects, with what has been read of it: the coverage matrix.
    pub fn coverage(&self, run: &Path, layout: Layout) -> Vec<Coverage> {
        let mut sources = Source::expected(layout);
        let state = Source::State.path(run, layout);
        if self.present.get(&Source::State).copied().unwrap_or(false) ||
            state.is_some_and(|p| p.is_file())
        {
            sources.push(Source::State);
        }
        sources
            .into_iter()
            .map(|src| {
                let path = src.path(run, layout).unwrap_or_default();
                let file = path.strip_prefix(run).unwrap_or(&path).to_string_lossy().into_owned();
                let read = match src {
                    Source::Final => u64::from(self.final_read),
                    Source::Replay => u64::from(self.replay_read),
                    Source::Manifest => u64::from(self.sealed),
                    _ => self.tails.get(&src).map_or(0, |t| t.next_idx),
                };
                let present = self.present.get(&src).copied().unwrap_or(false) || path.is_file();
                Coverage {
                    source: src.as_str(),
                    file,
                    present,
                    lines: read,
                    bad: self.bad.get(&src).copied().unwrap_or(0),
                    oversized: self.tails.get(&src).map_or(0, |t| t.oversized),
                }
            })
            .collect()
    }

    /// Read every file once. When the seal has appeared (`manifest.json`, or `public/seal.json`
    /// on a native run), every file is read to its end first (an unterminated last line is
    /// complete then), so the seal is the last thing pushed.
    pub fn poll(
        &mut self,
        run: &Path,
        layout: Layout,
        merge: &mut Merge,
        now: i64,
    ) -> io::Result<Polled> {
        if self.sealed {
            return Ok(Polled::default());
        }
        let seal_path = Source::Manifest.path(run, layout).expect("every layout has a seal");
        let at_end = source::read_json(&seal_path).is_some();
        let mut polled = Polled::default();
        for src in Source::JSONL {
            let Some(path) = src.path(run, layout) else { continue };
            let tail = self.tails.entry(src).or_default();
            loop {
                let lines = tail.poll(&path, at_end)?;
                if tail.last_read > 0 || !lines.is_empty() {
                    self.present.insert(src, true);
                }
                for l in lines {
                    match serde_json::from_slice::<Value>(&l.bytes) {
                        Ok(v) if v.is_object() => {
                            let pos = Pos { off: l.off, len: l.bytes.len() as u64 };
                            merge.push(src, l.idx, pos, v, now);
                            polled.lines += 1;
                        }
                        _ => *self.bad.entry(src).or_default() += 1,
                    }
                }
                polled.bytes += tail.last_read;
                // at the end, drain the file to EOF, not one chunk (a chunk can hold no whole
                // line: the middle of an oversized one)
                if !at_end || tail.last_read == 0 {
                    break;
                }
            }
        }
        if !self.final_read &&
            let Some(path) = Source::Final.path(run, layout) &&
            let Some(v) = source::read_json(&path)
        {
            self.final_read = true;
            self.present.insert(Source::Final, true);
            merge.push(Source::Final, 0, Pos::default(), v, now);
            polled.lines += 1;
        }
        // replay.json appearing: the replay ran (`run.phase replay`), also when it is read in the
        // same poll as the manifest; it sorts after every line before it and before the seal. On
        // a native run the seal document carries the verdict, so the replay is read with it.
        if !self.replay_read &&
            let Some(v) = match layout {
                Layout::Dev => Source::Replay.path(run, layout).and_then(|p| source::read_json(&p)),
                Layout::Native => at_end.then(|| source::read_json(&seal_path)).flatten(),
            }
        {
            self.replay_read = true;
            self.present.insert(Source::Replay, true);
            merge.push(Source::Replay, 0, Pos::default(), v, now);
            polled.lines += 1;
        }
        if at_end && let Some(seal) = source::read_seal(run, layout) {
            merge.push(Source::Manifest, 0, Pos::default(), seal, now);
            polled.lines += 1;
            self.sealed = true;
            self.present.insert(Source::Manifest, true);
            polled.sealed = true;
        }
        Ok(polled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sealed_run_is_read_to_the_end_and_the_seal_comes_last() {
        let d = std::env::temp_dir().join(format!("osw-collector-follow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("inputs.jsonl"), "{\"seq\":1,\"t\":10,\"k\":\"open\"}\n").unwrap();
        std::fs::write(d.join("access.jsonl"), "{\"at_ms\":20}\nnot json\n{\"at_ms\":30}").unwrap();
        let (mut f, mut m) = (Follow::default(), Merge::default());
        let p = f.poll(&d, Layout::Dev, &mut m, 0).unwrap();
        assert_eq!((p.lines, p.sealed), (2, false), "the torn last line waits");
        assert_eq!(f.bad[&Source::Access], 1);
        std::fs::write(d.join("final.json"), "{\"gameSeconds\": 1.0}").unwrap();
        std::fs::write(d.join("manifest.json"), "{\"endedAtMs\": 5}").unwrap();
        let p = f.poll(&d, Layout::Dev, &mut m, 0).unwrap();
        assert_eq!((p.lines, p.sealed), (3, true));
        m.settle(0, true);
        let l = m.release(None);
        let got: Vec<(Source, i64)> = l.iter().map(|l| (l.src, l.t)).collect();
        assert_eq!(
            got,
            [
                (Source::Inputs, 10),
                (Source::Access, 20),
                (Source::Access, 30),
                (Source::Final, 1_010),
                (Source::Manifest, 5)
            ]
        );
        assert_eq!(f.poll(&d, Layout::Dev, &mut m, 0).unwrap(), Polled::default());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_seal_drains_past_a_chunk_with_no_whole_line() {
        let d = std::env::temp_dir().join(format!("osw-collector-drain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // an oversized line longer than a read chunk, then lines after it
        let mut text = vec![b'x'; crate::source::READ_CHUNK + 10];
        text.extend_from_slice(b"\n{\"at_ms\":1}\n{\"at_ms\":2}");
        std::fs::write(d.join("access.jsonl"), text).unwrap();
        std::fs::write(d.join("manifest.json"), "{\"endedAtMs\": 5}").unwrap();
        let (mut f, mut m) = (Follow::default(), Merge::default());
        let p = f.poll(&d, Layout::Dev, &mut m, 0).unwrap();
        assert_eq!((p.lines, p.sealed, f.oversized()), (3, true, 1));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
