//! The collector's pipeline, one poll at a time: plan, tail, merge, normalize, clock checks,
//! phases, fold, number.
//!
//! [`Pipeline::step`] is pure apart from reading the run's files: it takes the wall clock as an
//! argument and returns the new events, numbered. Its whole state serializes, so a restarted
//! collector continues with the same `seq` and the same tail offsets.

use std::{io, path::Path};

use serde::{Deserialize, Serialize};

use crate::{
    clock::Clock,
    event::Event,
    fold::Fold,
    follow::Follow,
    merge::{Merge, HOLD_MS},
    normalize::{self, Normalizer},
    phase::Phases,
    plan,
    source::{self, Layout, Source},
};

/// The pipeline's state.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Pipeline {
    /// The tails.
    pub follow: Follow,
    /// The merge.
    pub merge: Merge,
    /// The normalizer.
    pub norm: Normalizer,
    /// The guest clock checks.
    pub clock: Clock,
    /// The phase tracker.
    pub phases: Phases,
    /// The fold.
    pub fold: Fold,
    /// The last `seq` assigned.
    pub seq: u64,
    /// The host's name from the plan, when it names one.
    pub plan_host: Option<String>,
    /// The plan's `live`, once the plan has been read.
    pub live: Option<bool>,
    /// The run's rid, decided when the plan was first read ([`plan::rid_of`]); `None` until then,
    /// and for a run whose rid is its directory's name. Serialized, so a restart keeps it.
    #[serde(default)]
    pub rid: Option<String>,
    /// Where the records are read (decided from the run directory on the first step).
    #[serde(default)]
    pub layout: Layout,
    plan_done: bool,
    done: bool,
    /// While live is off and the run is not sealed: the plan's event, for the dark row.
    #[serde(skip)]
    pub dark: Option<Event>,
    /// Record bytes the last step read.
    #[serde(skip)]
    pub last_read: usize,
}

impl Pipeline {
    /// Whether the run is sealed and every event has been produced.
    pub fn done(&self) -> bool {
        self.done
    }

    /// After a restart, read the held lines back from their files.
    pub fn rehydrate(&mut self, run: &Path) -> io::Result<()> {
        self.merge.rehydrate(run, self.layout)
    }

    /// One poll at wall time `now` (unix ms). Nothing happens until the plan can be read. A run
    /// with `live: false` is not read at all until its manifest exists, then is built in one pass.
    pub fn step(&mut self, run: &Path, now: i64) -> io::Result<Vec<Event>> {
        if self.done {
            return Ok(Vec::new());
        }
        let mut staged = Vec::new();
        if !self.plan_done {
            self.layout = Layout::of(run);
            let Some(p) = plan::read(run, self.layout) else { return Ok(staged) };
            self.live = Some(p.live());
            if self.rid.is_none() {
                self.rid = plan::rid_of(run, &p, self.layout);
            }
            let seal = Source::Manifest.path(run, self.layout).expect("every layout has a seal");
            if !p.live() && source::read_doc(&seal).is_none() {
                self.dark = Some(self.norm.plan(&p, p.t.unwrap_or(0)));
                return Ok(staged);
            }
            self.dark = None;
            // the anchor: the plan's own time, else the world clock's epoch, else the first
            // input's (the sequencer's) time; never the wall clock, so a build is the same twice
            let first_input =
                || source::first_line(&Source::Inputs.path(run, self.layout)?)?["t"].as_i64();
            let t = match p.t.or_else(first_input) {
                Some(t) => t,
                None => match source::read_json(&seal) {
                    Some(m) => m["startedAtMs"].as_i64().unwrap_or(0),
                    None => return Ok(staged),
                },
            };
            self.plan_done = true;
            self.plan_host = p.host();
            self.merge.set_floor(t);
            let mut plan = self.norm.plan(&p, t);
            // the plan's record line: `plan.json` as written, else the `config.json` a synthesized
            // plan is built around
            let file = if source::plan_path(run, self.layout).is_file() {
                source::plan_path(Path::new(""), self.layout).to_string_lossy().into_owned()
            } else {
                source::CONFIG.to_string()
            };
            plan.src.insert("file".into(), file.into());
            plan.src.insert("line".into(), 1.into());
            staged.push(plan);
        }
        self.last_read = self.follow.poll(run, self.layout, &mut self.merge, now)?.bytes;
        let sealed = self.follow.sealed();
        self.merge.settle(now, sealed);
        let lines = self.merge.release(if sealed { None } else { Some(now - HOLD_MS) });
        for l in &lines {
            let mut events = self.norm.line(l);
            normalize::locate(&mut events, l, self.layout);
            for e in events {
                staged.extend(self.clock.due(e.t));
                let probes = self.clock.observe(&e);
                staged.push(e);
                staged.extend(probes);
            }
        }
        staged.extend(self.clock.due(if sealed { i64::MAX } else { now - HOLD_MS }));
        for e in &mut staged {
            if e.slot.is_none() &&
                let Some(a) = &e.agent
            {
                e.slot = self.norm.slot(a);
            }
        }
        let mut out = Vec::with_capacity(staged.len());
        for e in staged {
            for e in self.phases.around(e) {
                out.extend(self.fold.push(e));
            }
        }
        if !sealed {
            self.fold.flush(Some(now - HOLD_MS), &mut out);
        }
        if sealed {
            self.done = true;
        }
        for e in &mut out {
            self.seq += 1;
            e.seq = self.seq;
        }
        Ok(out)
    }
}

/// Build a sealed run's whole stream in memory, in one pass (no files written).
pub fn build(run: &Path) -> io::Result<Vec<Event>> {
    let mut p = Pipeline::default();
    let out = p.step(run, i64::MAX / 2)?;
    if !p.done() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the run has no plan or no manifest yet",
        ));
    }
    Ok(out)
}
