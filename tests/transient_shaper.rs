//! Source, routing, Automation, and rendering contracts for the native Transient Shaper.

use std::{fs, path::Path};

use crump::{
    dsl::parse_project,
    engine::{CompiledProject, ProcessingMode, mix_graph::ProcessorStatePolicy},
    model::{ProcessorKind, Project, Unit},
    production_view::{MoveDirection, Operation, Provenance, Request, execute},
    project::load_project,
    validate::validate_project,
};

const SOURCE: &str = r#"crump 1
project "Transients" {
  id transients
  seed 17
  sample_rate 48000
  render_tail 0s
  song {
    tempo 120bpm
    meter 4/4
    end 1bar
    instrument drums "Drums" stock_drums {
      polyphony 2
      parameter tone "Tone" ratio 0 1 0.5 0.5
      faceplate {
        control tone "Tone" "Percussion brightness" maps tone
      }
      processor instrument_shape transient_shaper {
      }
    }
    pattern beat 1beat {
      hit 0beat kick 0.8
      hit 1/2beat kick 0.8
    }
    track kick "Kick" instrument drums level -12db pan 0 {
      processor trim utility {
      }
      processor track_shape transient {
        setting attack 0db
      }
      output group/drum_bus
      send parallel target return/drums tap post level -12db
      clip kicks pattern beat start 0beat duration 1beat mode once
    }
    group drum_bus "Drum Bus" level 0db {
      processor group_shape transient_shaper {
      }
    }
    return drums "Parallel Drums" level 0db {
      processor return_shape transient_shaper {
      }
    }
    master level 0db {
      processor master_shape transient_shaper {
      }
    }
    automation punch target processor/track_shape/attack {
      point dry 0beat 0db step
      point wet 1/2beat 12db step
    }
  }
}
"#;

fn parse(source: &str) -> Project {
    let parsed = parse_project(Path::new("project.crump"), source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    parsed.project.expect("parsed Project")
}

fn compile(source: &str) -> CompiledProject {
    let project = parse(source);
    let diagnostics = validate_project(&project);
    assert!(!diagnostics.has_errors(), "{diagnostics:?}");
    CompiledProject::compile(&project).expect("compiled Project")
}

fn render(compiled: &CompiledProject, block_size: usize) -> Vec<[f32; 2]> {
    let mut runtime = compiled.runtime();
    let mut output = vec![[0.0; 2]; 16_384];
    for block in output.chunks_mut(block_size) {
        assert_eq!(
            runtime
                .process_block(block, ProcessingMode::Offline)
                .unwrap(),
            block.len()
        );
    }
    output
}

#[test]
fn transient_shaper_parses_and_renders_in_every_insert_chain() {
    let compiled = compile(SOURCE);
    let inspection = compiled.mix_graph_inspection();
    for (id, owner) in [
        ("instrument_shape", "instrument/drums@kick"),
        ("track_shape", "track/kick"),
        ("group_shape", "group/drum_bus"),
        ("return_shape", "return/drums"),
        ("master_shape", "master"),
    ] {
        let processor = inspection
            .processors
            .iter()
            .find(|processor| processor.id == id)
            .expect(id);
        assert_eq!(processor.owner, owner);
        assert_eq!(processor.kind, ProcessorKind::TransientShaper);
        assert_eq!(processor.intrinsic_latency_frames, 0);
        assert_eq!(processor.output_latency_frames, 0);
        assert_eq!(processor.state_policy, ProcessorStatePolicy::Continue);
        assert_eq!(serde_json::to_value(processor.tail_policy).unwrap(), "none");
        assert_eq!(processor.tail_frames_upper_bound, None);
        assert!(processor.state_bytes > 0 && processor.work_units_per_frame > 0);
        assert_eq!(processor.settings.len(), 6);
        for (setting, (key, unit, minimum, maximum, default)) in processor.settings.iter().zip([
            ("attack", Unit::Decibels, -24.0, 24.0, 0.0),
            ("sustain", Unit::Decibels, -24.0, 24.0, 0.0),
            ("fast", Unit::Seconds, 0.000_1, 0.01, 0.001),
            ("slow", Unit::Seconds, 0.02, 0.2, 0.05),
            ("mix", Unit::Ratio, 0.0, 1.0, 1.0),
            ("output", Unit::Decibels, -24.0, 24.0, 0.0),
        ]) {
            assert_eq!(setting.key, key);
            assert_eq!(setting.unit, Some(unit));
            assert_eq!(setting.minimum, Some(minimum));
            assert_eq!(setting.maximum, Some(maximum));
            assert_eq!(setting.value, Some(default));
            assert_eq!(
                setting.parameter_target,
                id == "track_shape" && key == "attack"
            );
        }
    }
    let track = inspection
        .channels
        .iter()
        .find(|channel| channel.identity == "track/kick")
        .unwrap();
    assert_eq!(
        track.processors,
        ["instrument_shape", "trim", "track_shape"]
    );

    let output = render(&compiled, 64);
    assert_eq!(output, render(&compiled, 256));
    let baseline = render(
        &compile(&SOURCE.replace("1/2beat 12db", "1/2beat 0db")),
        128,
    );
    let bypassed = render(
        &compile(&SOURCE.replace(
            "        setting attack 0db",
            "        bypass true\n        setting attack 0db",
        )),
        128,
    );
    assert_eq!(baseline, bypassed);
    assert_eq!(output[..12_000], baseline[..12_000]);
    let second_peak = |samples: &[[f32; 2]]| {
        samples[12_000..12_480]
            .iter()
            .map(|frame| frame[0].abs())
            .fold(0.0_f32, f32::max)
    };
    assert!(second_peak(&baseline) > 0.0);
    assert!(second_peak(&output) > 1.5 * second_peak(&baseline));
}

#[test]
fn transient_shaper_validation_enforces_the_setting_contract() {
    for (setting, code) in [
        ("attack 25db", "CRV122"),
        ("attack 2ms", "CRV123"),
        ("sustain -25db", "CRV122"),
        ("fast 0ms", "CRV122"),
        ("fast 11ms", "CRV122"),
        ("slow 19ms", "CRV122"),
        ("slow 201ms", "CRV122"),
        ("mix 101%", "CRV122"),
        ("output 25db", "CRV122"),
        ("speed 1ms", "CRV124"),
    ] {
        let source = SOURCE.replace(
            "      processor master_shape transient_shaper {",
            &format!("      processor master_shape transient_shaper {{\n        setting {setting}"),
        );
        let diagnostics = validate_project(&parse(&source));
        assert!(
            diagnostics.as_slice().iter().any(|diagnostic| {
                diagnostic.code == code && diagnostic.message.contains("master_shape")
            }),
            "{setting}: {diagnostics:?}"
        );
    }
}

#[test]
fn transient_shaper_supports_checked_setting_bypass_and_move_edits() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("project.crump"), SOURCE).unwrap();
    let edit = |operation| {
        execute(
            root.path(),
            Request {
                expected_revision: Some(load_project(root.path()).unwrap().revision),
                operation,
                provenance: Provenance::human("tester", "Shape drums", "Checked insert edit"),
            },
        )
    };
    let sustain = |value: &str| Operation::SetProcessorSetting {
        processor: "return_shape".to_owned(),
        setting: "sustain".to_owned(),
        value: value.to_owned(),
    };
    assert!(edit(sustain("25db")).is_err());
    edit(sustain("-6db")).unwrap();
    edit(Operation::SetProcessorBypass {
        processor: "group_shape".to_owned(),
        bypass: true,
    })
    .unwrap();
    edit(Operation::MoveProcessor {
        processor: "track_shape".to_owned(),
        direction: MoveDirection::Earlier,
    })
    .unwrap();
    let changed = fs::read_to_string(root.path().join("project.crump")).unwrap();
    let compiled = compile(&changed);
    let inspection = compiled.mix_graph_inspection();
    let track = inspection
        .channels
        .iter()
        .find(|channel| channel.identity == "track/kick")
        .unwrap();
    assert_eq!(
        track.processors,
        ["instrument_shape", "track_shape", "trim"]
    );
    let processor = |id| {
        inspection
            .processors
            .iter()
            .find(|processor| processor.id == id)
            .unwrap()
    };
    assert!(processor("group_shape").authored_bypass);
    let sustain = processor("return_shape")
        .settings
        .iter()
        .find(|setting| setting.key == "sustain")
        .unwrap();
    assert_eq!(sustain.value, Some(-6.0));
    assert!(sustain.parameter_target);
}
