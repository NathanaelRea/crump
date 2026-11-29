//! Off-callback expansion of authored Chord Events and Arpeggio Patterns.

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use crate::{
    model::{ArpeggioMode, ArpeggioPattern, Pattern, PatternEvent, Project},
    time::MusicalTime,
};

use super::{EngineError, MaterializedEvent, canonical_events, event_semantic_key, first_u64_le};

pub(super) fn expand_chords(pattern: &Pattern) -> Result<Vec<MaterializedEvent>, EngineError> {
    let mut events = Vec::with_capacity(pattern.events.len());
    let mut duplicates = BTreeMap::new();
    for event in &pattern.events {
        let PatternEvent::Chord {
            at,
            root,
            quality,
            duration,
            velocity,
            inversion,
            sites,
        } = event
        else {
            events.push(MaterializedEvent {
                event: event.clone(),
                generated_key: None,
            });
            continue;
        };
        if *inversion >= quality.intervals().len() as u64 {
            return Err(EngineError::Compile(
                "chord inversion is out of range".to_owned(),
            ));
        }
        let chord_key = event_semantic_key(event);
        let ordinal = duplicates.entry(chord_key).or_insert(0_u64);
        for (tone, pitch) in quality.voiced_pitches(*root, *inversion).enumerate() {
            let pitch = midi_pitch(pitch).ok_or_else(|| {
                EngineError::Compile("voiced chord pitch is outside C-1..G9".to_owned())
            })?;
            let mut hasher = Sha256::new();
            hasher.update(b"crump-chord-tone-v1\0");
            hasher.update(chord_key);
            hasher.update(ordinal.to_le_bytes());
            hasher.update((tone as u64).to_le_bytes());
            events.push(MaterializedEvent {
                event: PatternEvent::Note {
                    at: *at,
                    pitch,
                    duration: *duration,
                    velocity: *velocity,
                    site: sites.site.clone(),
                    at_site: sites.at.clone(),
                    pitch_site: sites.root.clone(),
                    duration_site: sites.duration.clone(),
                    velocity_site: sites.velocity.clone(),
                },
                generated_key: Some(hasher.finalize().into()),
            });
        }
        *ordinal += 1;
    }
    Ok(events)
}

struct Candidate<'a> {
    note: &'a PatternEvent,
    key: [u8; 32],
    ordinal: usize,
    pitch: u8,
    layer: u8,
    first: u64,
    end: u64,
}

pub(super) fn arpeggiate(
    project: &Project,
    pattern: &Pattern,
    arp: &ArpeggioPattern,
    source: &[MaterializedEvent],
) -> Result<Vec<MaterializedEvent>, EngineError> {
    let steps = arp.step_count(pattern.span).ok_or_else(|| {
        EngineError::Compile(format!(
            "Arpeggio Pattern `{}` requires a positive rate and at most {} steps",
            pattern.id,
            ArpeggioPattern::MAX_STEPS
        ))
    })?;
    if arp.gate <= MusicalTime::ZERO
        || arp.gate > MusicalTime::whole(1)
        || !(1..=4).contains(&arp.octaves)
    {
        return Err(EngineError::Compile(format!(
            "Arpeggio Pattern `{}` has a gate or octave count outside its domain",
            pattern.id
        )));
    }
    let duration = arp.rate.checked_product(arp.gate)?;
    let mut candidates = Vec::new();
    for canonical in canonical_events(source) {
        let PatternEvent::Note {
            at,
            pitch,
            duration,
            ..
        } = canonical.event
        else {
            continue;
        };
        let first = first_step_at_or_after(*at, arp.rate, steps);
        let end = first_step_at_or_after(at.checked_add(*duration)?, arp.rate, steps);
        if first >= end {
            continue;
        }
        for layer in 0..arp.octaves as u8 {
            let expanded_pitch = u16::from(*pitch) + 12 * u16::from(layer);
            let pitch = midi_pitch(expanded_pitch).ok_or_else(|| EngineError::ArpeggioPitch {
                pattern: pattern.id.clone(),
                pitch: expanded_pitch,
            })?;
            candidates.push(Candidate {
                note: canonical.event,
                key: canonical.semantic_key,
                ordinal: canonical.duplicate_ordinal,
                pitch,
                layer,
                first,
                end,
            });
        }
    }
    if arp.mode == ArpeggioMode::AsPlayed {
        candidates.sort_unstable_by_key(|candidate| {
            (
                candidate.layer,
                candidate.note.at(),
                candidate.pitch,
                candidate.key,
                candidate.ordinal,
            )
        });
    } else {
        let descending = matches!(arp.mode, ArpeggioMode::Down | ArpeggioMode::DownUp);
        candidates.sort_unstable_by_key(|candidate| {
            let pitch_order = if descending {
                127 - candidate.pitch
            } else {
                candidate.pitch
            };
            (
                pitch_order,
                candidate.note.at(),
                candidate.key,
                candidate.ordinal,
                candidate.layer,
            )
        });
    }

    let mut changes = Vec::with_capacity(candidates.len() * 2);
    for (index, candidate) in candidates.iter().enumerate() {
        changes.push((candidate.first, index, true));
        changes.push((candidate.end, index, false));
    }
    changes.sort_unstable();
    let mut changes = changes.into_iter().peekable();
    let mut active = BTreeSet::new();
    let mut held = Vec::new();
    let mut position = 0;
    let mut events = Vec::new();

    let mut pattern_hash = Sha256::new();
    pattern_hash.update(b"crump-arpeggio-pattern-v1\0");
    pattern_hash.update(project.seed.to_le_bytes());
    pattern_hash.update(arp.seed.to_le_bytes());
    pattern_hash.update(pattern.id.as_bytes());

    for step in 0..steps {
        if changes.peek().is_some_and(|change| change.0 == step) {
            while let Some((_, index, start)) = changes.next_if(|change| change.0 == step) {
                if start {
                    active.insert(index);
                } else {
                    active.remove(&index);
                }
            }
            held.clear();
            held.extend(active.iter().copied());
        }
        if held.is_empty() {
            position = 0;
            continue;
        }

        let mut step_hash = pattern_hash.clone();
        step_hash.update(step.to_le_bytes());
        let step_key = step_hash.finalize();
        let count = held.len();
        let index = match arp.mode {
            ArpeggioMode::Random => (first_u64_le(&step_key) % count as u64) as usize,
            ArpeggioMode::UpDown | ArpeggioMode::DownUp if count > 1 => {
                let period = 2 * (count - 1);
                let phase = position % period;
                phase.min(period - phase)
            }
            _ => position % count,
        };
        position += 1;
        let candidate = &candidates[held[index]];
        let mut event = candidate.note.clone();
        let PatternEvent::Note {
            at,
            pitch,
            duration: length,
            ..
        } = &mut event
        else {
            unreachable!("the arpeggio candidate is always a Note")
        };
        *at = arp.rate.checked_mul(step)?;
        *pitch = candidate.pitch;
        *length = duration;

        let mut hasher = Sha256::new();
        hasher.update(b"crump-arpeggio-note-v1\0");
        hasher.update(step_key);
        hasher.update(candidate.key);
        hasher.update((candidate.ordinal as u64).to_le_bytes());
        hasher.update([candidate.layer]);
        events.push(MaterializedEvent {
            event,
            generated_key: Some(hasher.finalize().into()),
        });
    }
    Ok(events)
}

fn first_step_at_or_after(at: MusicalTime, rate: MusicalTime, steps: u64) -> u64 {
    let numerator = i128::from(at.numerator()) * i128::from(rate.denominator());
    let denominator = i128::from(at.denominator()) * i128::from(rate.numerator());
    numerator
        .div_euclid(denominator)
        .saturating_add(i128::from(numerator.rem_euclid(denominator) != 0))
        .clamp(0, i128::from(steps)) as u64
}

fn midi_pitch(pitch: u16) -> Option<u8> {
    (pitch <= 127).then_some(pitch as u8)
}

#[cfg(test)]
mod tests;
