# ADR 0033: Chord Events and Arpeggio Patterns

Status: Accepted
Date: 2026-11-28

## Context

Writing each chord tone and arpeggio step as a separate Note obscures their musical relationship and makes a change of voicing or rate tedious. ADR 0001 requires structured edits to preserve the authored construct. ADR 0003 gives Patterns finite spans and deterministic Event semantics. ADR 0010 limits the Project language to declarative constructs with fixed behavior.

## Decision

- A concrete Pattern can author one `chord` Event with onset, scientific-pitch root, fixed interval quality, duration, and velocity. An optional inversion raises the lowest listed intervals by one octave each. The first version uses that fixed voicing rule. Every voiced pitch must be in the supported Note range.
- Compilation gives each expanded tone an independent identity based on the chord's normalized onset and payload, the duplicate ordinal for identical Chords, and the interval index. That identity survives Variation transforms and feeds Variation and Groove probability. Identical duplicates are interchangeable and source order does not affect the set of identities.
- An `arp` Pattern references one equal-span source Pattern in the same lineage as `from`. Each directive is required, following the Variation precedent. The held set comes from half-open Note lifetimes sampled on an exact finite grid. A fixed traversal chooses a held pitch and uses its velocity. Exact gate ratios and integer octave layers keep timing and pitch behavior explicit. Rotation, reversal, and probability can act on either side of an arpeggio through a Variation.
- Empty steps reset traversal. Held sets use canonical tie-breaks, including simultaneous onsets in `as_played`. Random choices are keyed by the Project seed, arpeggio seed, Pattern ID, and grid step. The produced Note identity also includes the selected source Event identity and octave layer.
- An Arpeggio Pattern inherits its source Parameter Locks at their existing times. A subsequent Variation can transform those times using its normal rules.
- A schedule build materializes each lineage member once before Clip placement, with a cap of 16,384 arpeggio grid steps, a Project-wide budget of 131,072 materialized Pattern Events that every Pattern (used or not) is charged against before its expansion allocates, and the existing schedule admission limits. The audio callback consumes scheduled Events. The fixed vocabulary defines the entire computation under ADR 0010 and admits no functions, mutable variables, or arbitrary execution.
- Inspect retains authored chord payloads and arpeggio lineage. In the Event Grid all chord tones share one selection and checked edits apply to the chord's shared onset, duration, or velocity. A checked deletion removes the whole chord. Root, quality, and inversion use source editing. The Grid previews generated Notes from Arpeggio Patterns and Variations read-only. Editing or previewing either construct preserves its source form.

## Consequences

A chord can change quality without touching its unrelated source text, and an arpeggio can follow changes upstream without duplicating the Notes. Reusing one derived Pattern across several Clips or loop iterations repeats its selected pitches. Clip-level Grooves can still vary those Events independently.
