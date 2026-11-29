use std::path::Path;

use crate::{
    dsl::parse_project,
    model::{ParameterTarget, Project},
    time::MusicalTime,
    validate::validate_project,
};

use super::super::{
    RuntimeEvent, canonical_events, compile_schedules, compile_track_parameter_lock_lanes,
    materialize_patterns, tests::event_signature,
};
use super::PatternEvent;

const MINIMAL: &str = include_str!("../../../../tests/fixtures/minimal.crump");
const MELODY: &str = "    pattern melody 1bar {";
const BEAT: &str = "    pattern beat 1bar {";
const CHORD: &str = "      chord 0beat C4 maj 4beat 0.8";

fn source(events: &str, derived: &str, clip_pattern: &str) -> String {
    let start = MINIMAL.find(MELODY).unwrap();
    let end = MINIMAL.find(BEAT).unwrap();
    format!(
        "{}{MELODY}\n{events}\n    }}\n{derived}{}",
        &MINIMAL[..start],
        &MINIMAL[end..]
    )
    .replace(
        "clip melody pattern melody",
        &format!("clip melody pattern {clip_pattern}"),
    )
}

fn arp(source: &str, mode: &str, rate: &str, gate: &str, octaves: u8, seed: u64) -> String {
    format!(
        "    pattern rolling 1bar arp {source} {{\n      mode {mode}\n      rate {rate}\n      gate {gate}\n      octaves {octaves}\n      seed {seed}\n    }}\n"
    )
}

fn variation(id: &str, source: &str, probability: &str) -> String {
    format!(
        "    pattern {id} 1bar from {source} {{\n      rotate 1beat\n      transpose 2st\n      velocity 0.5\n      reverse true\n      probability {probability}\n      seed 99\n    }}\n"
    )
}

fn parse(source: &str) -> Project {
    let parsed = parse_project(Path::new("project.crump"), source);
    assert!(
        !parsed.diagnostics.has_errors(),
        "{:?}",
        parsed.diagnostics.as_slice()
    );
    parsed.project.unwrap()
}

fn notes(project: &Project, pattern: &str) -> Vec<(MusicalTime, u8, MusicalTime, f64)> {
    let patterns = materialize_patterns(project).expect("materialize");
    let mut notes = patterns[pattern]
        .events
        .iter()
        .filter_map(|event| match event.event {
            PatternEvent::Note {
                at,
                pitch,
                duration,
                velocity,
                ..
            } => Some((at, pitch, duration, velocity)),
            _ => None,
        })
        .collect::<Vec<_>>();
    notes.sort_by_key(|note| (note.0, note.1));
    notes
}

#[test]
fn all_chord_qualities_expand_to_their_intervals() {
    for (quality, intervals) in [
        ("maj", &[0, 4, 7][..]),
        ("min", &[0, 3, 7]),
        ("dim", &[0, 3, 6]),
        ("aug", &[0, 4, 8]),
        ("sus2", &[0, 2, 7]),
        ("sus4", &[0, 5, 7]),
        ("7", &[0, 4, 7, 10]),
        ("maj7", &[0, 4, 7, 11]),
        ("min7", &[0, 3, 7, 10]),
        ("dim7", &[0, 3, 6, 9]),
        ("m7b5", &[0, 3, 6, 10]),
        ("min_maj7", &[0, 3, 7, 11]),
        ("6", &[0, 4, 7, 9]),
        ("min6", &[0, 3, 7, 9]),
        ("9", &[0, 4, 7, 10, 14]),
        ("maj9", &[0, 4, 7, 11, 14]),
        ("min9", &[0, 3, 7, 10, 14]),
        ("add9", &[0, 4, 7, 14]),
        ("power", &[0, 7]),
    ] {
        let project = parse(&source(
            &format!("      chord 1beat C4 {quality} 2beat 0.8"),
            "",
            "melody",
        ));
        assert!(matches!(
            project.song.patterns[0].events.as_slice(),
            [PatternEvent::Chord { .. }]
        ));
        let notes = notes(&project, "melody");
        assert_eq!(
            notes,
            intervals
                .iter()
                .map(|interval| (
                    MusicalTime::whole(1),
                    60 + interval,
                    MusicalTime::whole(2),
                    0.8
                ))
                .collect::<Vec<_>>(),
            "{quality}"
        );
    }
}

#[test]
fn chord_inversion_and_variation_transform_each_tone() {
    let project = parse(&source(
        "      chord 3beat A3 min7 2beat 0.6 inversion 2",
        &variation("answer", "melody", "1"),
        "answer",
    ));
    assert_eq!(
        notes(&project, "melody")
            .iter()
            .map(|note| note.1)
            .collect::<Vec<_>>(),
        [64, 67, 69, 72]
    );
    assert_eq!(
        notes(&project, "answer"),
        [66, 69, 71, 74].map(|pitch| (MusicalTime::whole(2), pitch, MusicalTime::whole(2), 0.3))
    );
}

#[test]
fn chord_tones_keep_distinct_stable_identities_through_groove_and_variation() {
    let event_lines = [
        "      chord 0beat C4 maj7 1beat 0.8",
        "      chord 1beat A3 min7 1beat 0.7 inversion 1",
        "      chord 0beat C4 maj7 1beat 0.8",
        "      note 0beat C4 1beat 0.8",
    ];
    let derived = format!(
        "    groove swing grid 1/2beat swing 0.6 timing 1/8beat velocity 0.1 probability 0.75 seed 41\n{}",
        variation("answer", "melody", "0.75"),
    );
    let build = |lines: [&str; 4], target| {
        parse(
            &source(&lines.join("\n"), &derived, target).replace(
                "clip melody pattern answer start 0bar duration 1bar mode once",
                "clip melody pattern answer start 0bar duration 1bar mode once {\n        groove swing\n      }",
            ),
        )
    };
    let original = build(event_lines, "answer");
    let reordered = build(
        [
            event_lines[3],
            event_lines[2],
            event_lines[0],
            event_lines[1],
        ],
        "answer",
    );
    let keys = |project: &Project, id: &str| {
        let patterns = materialize_patterns(project).unwrap();
        canonical_events(&patterns[id].events)
            .iter()
            .map(|event| event.semantic_key)
            .collect::<Vec<_>>()
    };
    let chord_keys = keys(&original, "melody");
    assert_eq!(chord_keys.len(), 13);
    assert!(chord_keys.windows(2).all(|pair| pair[0] != pair[1]));
    assert_eq!(chord_keys, keys(&reordered, "melody"));
    let variation_keys = keys(&original, "answer");
    assert!(variation_keys.len() < chord_keys.len());
    let materialized = materialize_patterns(&original).unwrap();
    let generated = materialized["answer"]
        .events
        .iter()
        .filter_map(|event| event.generated_key)
        .collect::<Vec<_>>();
    assert!(!generated.is_empty());
    assert!(generated.iter().all(|key| chord_keys.contains(key)));
    assert_eq!(variation_keys, keys(&reordered, "answer"));
    let schedule = |project: &Project| {
        compile_schedules(project)
            .unwrap()
            .into_iter()
            .find(|schedule| schedule.track_id == "lead")
            .expect("lead schedule")
            .events
            .iter()
            .map(event_signature)
            .collect::<Vec<_>>()
    };
    let grooved = schedule(&original);
    assert!(!grooved.is_empty());
    assert!(grooved.len() < variation_keys.len() * 2);
    assert_eq!(grooved, schedule(&reordered));
}

#[test]
fn arpeggio_modes_produce_their_exact_sequences() {
    for (mode, expected) in [
        ("up", [60, 64, 67, 60, 64, 67, 60, 64]),
        ("down", [67, 64, 60, 67, 64, 60, 67, 64]),
        ("up_down", [60, 64, 67, 64, 60, 64, 67, 64]),
        ("down_up", [67, 64, 60, 64, 67, 64, 60, 64]),
        ("as_played", [60, 64, 67, 60, 64, 67, 60, 64]),
        ("random", [60, 60, 67, 60, 67, 60, 60, 67]),
    ] {
        let project = parse(&source(
            CHORD,
            &arp("melody", mode, "1/2beat", "0.5", 1, 7),
            "rolling",
        ));
        let expected = expected
            .into_iter()
            .enumerate()
            .map(|(step, pitch)| {
                (
                    MusicalTime::new(step as i64, 2).unwrap(),
                    pitch,
                    MusicalTime::new(1, 4).unwrap(),
                    0.8,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(notes(&project, "rolling"), expected, "{mode}");
    }
}

#[test]
fn arpeggio_octaves_held_boundaries_and_as_played_order() {
    let project = parse(&source(
        "      note 0beat G4 4beat 0.2\n      note 1/2beat C4 1beat 0.4\n      note 2beat A4 1beat 0.6",
        &arp("melody", "as_played", "1/2beat", "1/3", 2, 7),
        "rolling",
    ));
    let actual = notes(&project, "rolling");
    assert_eq!(
        actual
            .iter()
            .map(|note| (note.1, note.3))
            .collect::<Vec<_>>(),
        [
            (67, 0.2),
            (60, 0.4),
            (79, 0.2),
            (79, 0.2),
            (67, 0.2),
            (69, 0.6),
            (67, 0.2),
            (79, 0.2)
        ]
    );
    assert!(
        actual
            .iter()
            .all(|note| note.2 == MusicalTime::new(1, 6).unwrap())
    );

    let project = parse(&source(
        "      chord 0beat C4 power 4beat 1 inversion 1",
        &arp("melody", "up", "1/2beat", "1", 4, 7),
        "rolling",
    ));
    assert_eq!(
        notes(&project, "rolling")
            .iter()
            .map(|note| note.1)
            .collect::<Vec<_>>(),
        [67, 72, 79, 84, 91, 96, 103, 108]
    );
}

#[test]
fn arpeggio_gaps_reset_traversal_and_non_notes_are_ignored() {
    let project = parse(&source(
        "      chord 0beat C4 maj 1beat 0.8\n      note 5/4beat C5 1/8beat 1\n      hit 3/2beat hat 1\n      chord 2beat A3 min 2beat 0.7",
        &arp("melody", "up", "1/2beat", "1", 1, 7),
        "rolling",
    ));
    assert!(!validate_project(&project).has_errors());
    let expected = [(0, 60), (1, 64), (4, 57), (5, 60), (6, 64), (7, 57)];
    let actual = notes(&project, "rolling");
    assert_eq!(
        actual
            .iter()
            .map(|note| (note.0, note.1))
            .collect::<Vec<_>>(),
        expected.map(|(step, pitch)| (MusicalTime::new(step, 2).unwrap(), pitch))
    );
}

#[test]
fn random_arpeggios_are_seeded_and_source_order_independent() {
    let lines = [
        "      chord 0beat C4 maj 4beat 0.8",
        "      note 0beat C4 4beat 0.2",
    ];
    let build = |seed, lines: [&str; 2]| {
        parse(&source(
            &lines.join("\n"),
            &arp("melody", "random", "1/2beat", "0.5", 1, seed),
            "rolling",
        ))
    };
    let original = build(7, lines);
    let reordered = build(7, [lines[1], lines[0]]);
    let different = build(8, lines);
    let repeat = build(7, lines);
    assert_eq!(notes(&original, "rolling"), notes(&repeat, "rolling"));
    assert_eq!(notes(&original, "rolling"), notes(&reordered, "rolling"));
    assert_ne!(notes(&original, "rolling"), notes(&different, "rolling"));
}

#[test]
fn mixed_lineage_materializes_once_each_and_inherits_parameter_locks() {
    let derived = format!(
        "{}{}{}",
        variation("last", "rolling", "1"),
        arp("shifted", "up", "1/2beat", "0.5", 1, 7),
        variation("shifted", "melody", "1")
    );
    let source = source(
        &format!("      lock cutoff at 1/2beat parameter tone value 3200hz\n{CHORD}"),
        &derived,
        "last",
    )
    .replace("3000hz 3200hz", "3000hz 3200hz automatable");
    let project = parse(&source);
    let diagnostics = validate_project(&project);
    assert!(!diagnostics.has_errors(), "{:?}", diagnostics.as_slice());
    let notes = notes(&project, "last");
    assert_eq!(
        notes.iter().map(|note| note.1).collect::<Vec<_>>(),
        [64, 71, 68, 64, 71, 68]
    );
    assert!(notes.iter().all(|note| (note.3 - 0.2).abs() < f64::EPSILON));

    let target = ParameterTarget::Instrument {
        instrument: "lead".to_owned(),
        parameter: "tone".to_owned(),
    };
    let lanes = compile_track_parameter_lock_lanes(&project).unwrap();
    let points = &lanes[&("lead".to_owned(), target)];
    assert!(
        points
            .iter()
            .any(|point| point.frame == 12_000 && point.value.as_deref() == Some("3200hz"))
    );
    let schedules = compile_schedules(&project).unwrap();
    assert_eq!(
        schedules
            .iter()
            .find(|schedule| schedule.track_id == "lead")
            .expect("lead schedule")
            .events
            .iter()
            .filter(|event| matches!(event.kind, RuntimeEvent::NoteOn { .. }))
            .count(),
        6
    );
}

#[test]
fn chord_and_arpeggio_diagnostics_use_stable_codes() {
    let base = arp("melody", "up", "1/2beat", "1/2", 1, 7);
    for (events, derived, code) in [
        ("chord 0beat C4 maj 1beat", base.clone(), "CRP238"),
        ("chord 0beat C4 unknown 1beat 1", base.clone(), "CRP239"),
        ("chord 0beat C32767 maj 1beat 1", base.clone(), "CRP182"),
        (
            "chord 0beat C4 maj 1beat 1 inversion -1",
            base.clone(),
            "CRP206",
        ),
        ("chord 4beat C4 maj 1beat 1", base.clone(), "CRV062"),
        ("chord 0beat C4 maj 0beat 1", base.clone(), "CRV063"),
        ("chord 0beat C4 maj 1beat 1.1", base.clone(), "CRV090"),
        (
            "chord 0beat C4 power 1beat 1 inversion 2",
            base.clone(),
            "CRV221",
        ),
        ("chord 0beat G9 maj 1beat 1", base.clone(), "CRV222"),
        (
            "chord 0beat A8 maj 1beat 1 inversion 1",
            base.clone(),
            "CRV222",
        ),
        (
            CHORD,
            base.replace(
                "seed 7",
                "seed 7
      mode up",
            ),
            "CRP240",
        ),
        (CHORD, base.replace("seed 7", ""), "CRP240"),
        (CHORD, base.replace("mode up", "mode shuffle"), "CRP241"),
        (CHORD, base.replace("gate 1/2", "gate 50ms"), "CRP242"),
        (CHORD, base.replace("arp melody", "arp missing"), "CRV153"),
        (
            CHORD,
            base.replace("rolling 1bar", "rolling 2bar"),
            "CRV154",
        ),
        (CHORD, base.replace("rate 1/2beat", "rate 0beat"), "CRV223"),
        (
            CHORD,
            base.replace("rate 1/2beat", "rate 1/100000beat"),
            "CRV223",
        ),
        (CHORD, base.replace("gate 1/2", "gate 0"), "CRV224"),
        (CHORD, base.replace("gate 1/2", "gate 5/4"), "CRV224"),
        (CHORD, base.replace("octaves 1", "octaves 5"), "CRV225"),
        (
            "note 0beat G9 1beat 1",
            base.replace("octaves 1", "octaves 2"),
            "CRV226",
        ),
    ] {
        let source = source(events, &derived, "melody");
        let document = parse_project(Path::new("project.crump"), &source);
        let diagnostics = if document.diagnostics.has_errors() {
            document.diagnostics
        } else {
            validate_project(&document.project.unwrap())
        };
        assert!(
            diagnostics
                .as_slice()
                .iter()
                .any(|diagnostic| diagnostic.code == code),
            "expected {code} for {events}, {derived}: {:?}",
            diagnostics.as_slice()
        );
    }
}

#[test]
fn mixed_arpeggio_and_variation_cycles_are_rejected() {
    for derived in [
        arp("rolling", "up", "1/2beat", "1", 1, 7),
        format!(
            "{}{}",
            arp("answer", "up", "1/2beat", "1", 1, 7),
            variation("answer", "rolling", "1")
        ),
    ] {
        let project = parse(&source(CHORD, &derived, "melody"));
        assert!(
            validate_project(&project)
                .as_slice()
                .iter()
                .any(|diagnostic| diagnostic.code == "CRV160")
        );
        assert!(materialize_patterns(&project).is_err());
    }
}

#[test]
fn unused_arpeggios_share_one_project_materialization_budget() {
    // Each densest Arpeggio retains its full step count, so the Project budget admits
    // at most this many before the next one is rejected ahead of its allocation.
    let admitted = super::super::MAX_MATERIALIZED_PATTERN_EVENTS
        / usize::try_from(crate::model::ArpeggioPattern::MAX_STEPS).unwrap();
    let arps = |count: usize| {
        (0..count)
            .map(|index| {
                arp("melody", "up", "1/4096beat", "1", 1, 7)
                    .replace("pattern rolling", &format!("pattern rolling{index}"))
            })
            .collect::<String>()
    };
    let project = parse(&source(CHORD, &arps(admitted + 1), "melody"));
    let error = materialize_patterns(&project).unwrap_err();
    assert!(
        error.to_string().contains("materialization maximum"),
        "{error}"
    );
    assert!(
        validate_project(&project)
            .as_slice()
            .iter()
            .any(|diagnostic| diagnostic.code == "CRV091"),
    );

    // One fewer leaves room for the fixture's concrete Patterns.
    assert!(materialize_patterns(&parse(&source(CHORD, &arps(admitted - 1), "melody"))).is_ok());
}
