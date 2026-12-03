//! Prefix replay: exact inputs/events, explicit time, no implicit finalization.

use std::sync::{Arc, Mutex};

use openswarm_engine::{Engine, SinkError, Sinks, State};
use serde::Serialize;
use serde_json::Value;

use crate::{
    canonical_bytes, digest, Context, Error, FreshWorld, FrozenHead, Limits, Pins, Projection,
};

pub(crate) fn frames(raw: &[u8], limits: Limits) -> Result<(), Error> {
    if raw.len() as u64 > limits.disk_bytes {
        return Err(Error::Bounds);
    }
    if !raw.is_empty() && !raw.ends_with(b"\n") {
        return Err(Error::Format);
    }
    for line in raw.split_inclusive(|b| *b == b'\n') {
        if line.len() as u64 > limits.page_bytes {
            return Err(Error::Bounds);
        }
    }
    Ok(())
}
fn canonical_lines<T: Serialize>(items: &[T], raw: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    let mut offset = 0;
    let mut lines = Vec::with_capacity(items.len());
    for item in items {
        let line = canonical_bytes(item)?;
        let end = offset + line.len();
        if raw.get(offset..end) != Some(line.as_slice()) {
            return Err(Error::Format);
        }
        offset = end;
        lines.push(line);
    }
    if offset != raw.len() {
        return Err(Error::Format);
    }
    Ok(lines)
}
#[derive(Default)]
struct Seen {
    inputs: usize,
    events: usize,
    bad: bool,
}

/// Verify a frozen prefix with a fresh caller-supplied World. Every emitted input/event must match;
/// only closed prefixes call `final_state`, exactly once. This never mutates a live source.
/// The caller first authenticates/pins the source and validates the head with [`crate::Replica`].
pub fn verify_prefix(
    config: &Value,
    frozen: &FrozenHead,
    input_raw: &[u8],
    event_raw: &[u8],
    fresh: &mut dyn FreshWorld,
    context: &Context<'_>,
    limits: Limits,
) -> Result<Projection, Error> {
    let limits = limits.validate()?;
    context.check()?;
    let config_raw = canonical_bytes(config)?;
    if config_raw.len() as u64 > limits.config_bytes {
        return Err(Error::Bounds);
    }
    if !config.is_object() {
        return Err(Error::Format);
    }
    // Source/spec/world pins are checked by the authenticated caller. This pure verifier also
    // enforces the complete head shape and binds it to the exact configuration it will replay.
    frozen.validate(
        &Pins {
            source_id: frozen.head.source_id.clone(),
            spec_sha256: frozen.head.spec_sha256.clone(),
            world_sha256: frozen.head.world_sha256.clone(),
            config_sha256: digest(&config_raw),
        },
        limits,
    )?;
    frames(input_raw, limits)?;
    frames(event_raw, limits)?;
    let h = &frozen.head;
    if h.through_t < 0 {
        return Err(Error::Format);
    }
    for (raw, extent) in [(input_raw, &h.inputs), (event_raw, &h.events)] {
        if raw.len() as u64 != extent.bytes || digest(raw) != extent.sha256 {
            return Err(Error::Replay);
        }
    }
    let inputs = openswarm_record::strict::inputs(input_raw).map_err(|_| Error::Format)?;
    let events = openswarm_record::strict::events(event_raw, inputs.len() as u64)
        .map_err(|_| Error::Format)?;
    if inputs.len() as u64 != h.inputs.count || events.len() as u64 != h.events.count {
        return Err(Error::Replay);
    }
    if h.inputs.count > limits.inputs || h.events.count > limits.events {
        return Err(Error::Bounds);
    }
    if inputs.last().is_some_and(|i| i.t > h.through_t) {
        return Err(Error::Format);
    }
    let want_inputs = canonical_lines(&inputs, input_raw)?;
    let want_events = canonical_lines(&events, event_raw)?;
    let seen = Arc::new(Mutex::new(Seen::default()));
    let on_i = seen.clone();
    let on_e = seen.clone();
    let sinks = Sinks {
        on_input: Box::new(move |input| {
            let mut s = on_i.lock().map_err(|_| SinkError::new("recovery comparison failed"))?;
            let raw =
                canonical_bytes(input).map_err(|_| SinkError::new("recovery comparison failed"))?;
            if s.bad || want_inputs.get(s.inputs) != Some(&raw) {
                s.bad = true;
                return Err(SinkError::new("recovery input mismatch"));
            }
            s.inputs += 1;
            Ok(())
        }),
        on_event: Box::new(move |events| {
            if let Ok(mut s) = on_e.lock() {
                for event in events {
                    if canonical_bytes(event).ok().as_ref() != want_events.get(s.events) {
                        s.bad = true;
                    }
                    s.events += 1;
                }
            }
        }),
    };
    let world = fresh.create(context)?;
    context.check()?;
    let mut engine = Engine::new(config, world, sinks).map_err(|_| Error::World)?;
    context.check()?;
    for input in &inputs {
        context.check()?;
        match input.k.as_str() {
            "open" => {
                input.t.checked_add(engine.duration_ms()).ok_or(Error::Bounds)?;
                engine.open(input.t);
            }
            "act" => {
                // with the recorded request id, so the restored input is the recorded one
                engine.act_for(
                    input.t,
                    input.agent.as_deref().ok_or(Error::Format)?,
                    input.body.as_ref().ok_or(Error::Format)?,
                    input.req.as_deref(),
                );
            }
            "close" => {
                engine.close(input.t, input.why.as_deref().unwrap_or("closed"));
            }
            _ => return Err(Error::Format),
        }
        context.check()?;
        if seen.lock().map_err(|_| Error::Replay)?.bad ||
            engine.failed().is_some() ||
            engine.halted().is_some()
        {
            return Err(Error::Replay);
        }
    }
    engine.advance(h.through_t);
    context.check()?;
    if engine.opened().is_none() && h.through_t != 0 {
        return Err(Error::Replay);
    }
    if let Some(opened) = engine.opened() {
        let now = h.through_t.checked_sub(opened).ok_or(Error::Bounds)?;
        if now < 0 || events.iter().any(|e| e.t > now) {
            return Err(Error::Replay);
        }
    }
    let final_document = if engine.state() == State::Closed {
        let value = engine.final_state();
        context.check()?;
        if canonical_bytes(&value)?.len() as u64 > limits.final_bytes {
            return Err(Error::Bounds);
        }
        Some(value)
    } else {
        None
    };
    let s = seen.lock().map_err(|_| Error::Replay)?;
    if s.bad ||
        s.inputs != inputs.len() ||
        s.events != events.len() ||
        engine.failed().is_some() ||
        engine.halted().is_some()
    {
        return Err(Error::Replay);
    }
    let projection = Projection {
        state: engine.state().as_str().into(),
        seq: engine.seq(),
        cursor: engine.cursor(),
        now: engine.now(),
        opened: engine.opened(),
        next_timer: engine.next_timer(),
        final_document,
    };
    let raw = canonical_bytes(&projection)?;
    if projection != frozen.materialized || digest(&raw) != h.materialized_sha256 {
        return Err(Error::Replay);
    }
    Ok(projection)
}
