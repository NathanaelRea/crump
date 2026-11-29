use super::*;

pub(super) fn execute(cli: &Cli) -> Result<Success, Failure> {
    match cli.command.as_ref() {
        Some(Command::New(args)) => command_new(cli, args),
        Some(Command::Validate) => command_validate(cli),
        Some(Command::Inspect(args)) => command_inspect(cli, args),
        Some(Command::Status) => command_status(cli),
        Some(Command::Publish(args)) => command_publish(cli, args),
        Some(Command::Check) => command_check(cli),
        Some(Command::Play(args)) => command_play(cli, args),
        Some(Command::Gui) => command_gui(cli),
        Some(Command::Render(args)) => command_render(cli, args),
        Some(Command::Qualify(args)) => command_qualify(cli, args),
        Some(Command::History(command)) => command_history(cli, command),
        Some(Command::Edit(command)) => command_edit(cli, command),
        Some(Command::Mix(command)) => command_mix(cli, command),
        Some(Command::Asset(command)) => command_asset(cli, command),
        Some(Command::Module(command)) => command_module(cli, command),
        Some(Command::Doctor) => command_doctor(cli),
        // A bare interactive `crump` opens the desktop window where a display exists, and
        // `status` otherwise (scripts, `--json`, plain terminals).
        None if !cli.json
            && cfg!(feature = "gui")
            && graphical_display_available()
            && (std::io::stdin().is_terminal() || !workspace_needs_project_picker(cli)) =>
        {
            command_gui(cli)
        }
        None => command_status(cli),
    }
}

/// Whether a Wayland or X11 display is reachable, so a window can open.
fn graphical_display_available() -> bool {
    ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

fn command_new(cli: &Cli, args: &NewArgs) -> Result<Success, Failure> {
    let root = args.path.as_ref().unwrap_or(&cli.project);
    fs::create_dir_all(root).map_err(|error| Failure::operational("new", "io_error", error))?;
    let source_path = root.join(crate::project::PROJECT_FILE);
    if source_path.exists() {
        return Err(Failure::conflict(
            "new",
            "project_exists",
            format!("{} already exists", source_path.display()),
        ));
    }
    let fallback_name = root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("Untitled");
    let name = clean_name(args.name.as_deref().unwrap_or(fallback_name));
    let id = args.id.clone().unwrap_or_else(|| slug_id(&name));
    if !valid_id(&id) {
        return Err(Failure::blocked(
            "new",
            "invalid_project_id",
            "Project ID must start with an ASCII letter and use only letters, digits, `_`, or `-`",
            json!([]),
        ));
    }
    let source = blank_project_source(&name, &id);
    write_atomic_file(&source_path, source.as_bytes(), false)
        .map_err(|error| Failure::operational("new", "io_error", error))?;
    let bundle =
        load_project(root).map_err(|error| Failure::operational("new", "project_io", error))?;
    if bundle.diagnostics.has_errors() {
        return Err(Failure::blocked(
            "new",
            "generated_project_invalid",
            "generated Project did not validate",
            json!(bundle.diagnostics.as_slice()),
        ));
    }
    let store = HistoryStore::open(root)
        .map_err(|error| Failure::operational("new", "history_error", error))?;
    let entry = store
        .publish(
            &bundle,
            Publication::new(
                ChangeOrigin::system("crump new"),
                "Create blank Project",
                "Initial valid source state",
            ),
        )
        .map_err(|error| Failure::operational("new", "history_error", error))?;
    Ok(Success {
        command: "new",
        human: format!(
            "Created {} at {} (Active Revision {})",
            name,
            root.display(),
            bundle.revision
        ),
        data: json!({
            "root": bundle.root,
            "project_id": id,
            "revision": bundle.revision,
            "history_entry": entry,
        }),
    })
}

fn command_validate(cli: &Cli) -> Result<Success, Failure> {
    let bundle = load(cli, "validate")?;
    let valid = !bundle.diagnostics.has_errors();
    let success = Success {
        command: "validate",
        human: diagnostics_human(&bundle, "Candidate is valid"),
        data: json!({
            "valid": valid,
            "revision": bundle.revision,
            "diagnostics": bundle.diagnostics.as_slice(),
        }),
    };
    if valid {
        Ok(success)
    } else {
        Err(Failure::blocked(
            "validate",
            "validation_failed",
            "Candidate Revision is invalid",
            json!(bundle.diagnostics.as_slice()),
        ))
    }
}

fn command_inspect(cli: &Cli, args: &InspectArgs) -> Result<Success, Failure> {
    let bundle = load(cli, "inspect")?;
    let (active_entry, active_revision) = active_identity(&bundle, "inspect")?;
    let project = bundle.project.as_ref();
    let files: Vec<_> = bundle
        .sources
        .keys()
        .map(|path| path.display().to_string())
        .collect();
    let assets = portable_asset_data(&bundle);
    let (
        control_frame,
        effective_parameters,
        mix_graph,
        envelope_followers,
        sample_sources,
        spectral_analyses,
        wavetables,
    ) = if let Some(project) = project
        && !bundle.diagnostics.has_errors()
    {
        let at =
            crate::time::parse_musical_time(&args.at, project.song.meter).map_err(|error| {
                Failure::blocked(
                    "inspect",
                    "invalid_control_time",
                    error.to_string(),
                    json!([]),
                )
            })?;
        let frame = at
            .to_frames(project.song.tempo_bpm, project.sample_rate)
            .map_err(|error| {
                Failure::blocked(
                    "inspect",
                    "invalid_control_time",
                    error.to_string(),
                    json!([]),
                )
            })?;
        let compiled = CompiledProject::compile_for(
            project,
            &bundle.assets,
            crate::engine::AdmissionProfile::Offline,
        )
        .map_err(|error| {
            Failure::blocked(
                "inspect",
                "control_compile_failed",
                error.to_string(),
                json!([]),
            )
        })?;
        if frame > compiled.total_frames() {
            return Err(Failure::blocked(
                "inspect",
                "invalid_control_time",
                format!(
                    "requested control frame {frame} exceeds the inclusive render boundary {}",
                    compiled.total_frames()
                ),
                json!([]),
            ));
        }
        (
            Some(frame),
            Some(compiled.control_snapshot_at_frame(frame)),
            Some(compiled.mix_graph_inspection().clone()),
            Some(compiled.envelope_follower_inspection()),
            Some(compiled.sample_source_inspection().to_vec()),
            Some(compiled.spectral_analysis_inspection().to_vec()),
            Some(compiled.wavetable_inspection().to_vec()),
        )
    } else {
        (None, None, None, None, None, None, None)
    };
    let audition = if active_revision.as_ref() == Some(&bundle.revision)
        && let Some(project) = project
        && !bundle.diagnostics.has_errors()
    {
        Some(
            AuditionPlan::default()
                .prepare(&bundle.revision, project, &bundle.assets)
                .map_err(|error| {
                    Failure::blocked(
                        "inspect",
                        "audition_compile_failed",
                        error.to_string(),
                        json!([]),
                    )
                })?
                .inspection(),
        )
    } else {
        None
    };
    Ok(Success {
        command: "inspect",
        human: if let Some(project) = project {
            format!(
                "{}: {} Instrument(s), {} Pattern(s), {} Track(s), {} Automation lane(s)\nCandidate {}",
                project.name,
                project.song.instruments.len(),
                project.song.patterns.len(),
                project.song.tracks.len(),
                project.song.automations.len(),
                bundle.revision
            )
        } else {
            diagnostics_human(&bundle, "Candidate could not be parsed")
        },
        data: json!({
            "candidate_revision": bundle.revision,
            "active_revision": active_revision,
            "active_entry": active_entry,
            "candidate_is_active": active_revision.as_ref() == Some(&bundle.revision),
            "source_files": files,
            "assets": assets,
            "project": project,
            "control_frame": control_frame,
            "effective_parameters": effective_parameters,
            "mix_graph": mix_graph,
            "envelope_followers": envelope_followers,
            "sample_sources": sample_sources,
            "spectral_analyses": spectral_analyses,
            "wavetables": wavetables,
            "audition": audition,
            "diagnostics": bundle.diagnostics.as_slice(),
        }),
    })
}

fn command_status(cli: &Cli) -> Result<Success, Failure> {
    let bundle = load(cli, "status")?;
    let (active_entry, active_revision) = active_identity(&bundle, "status")?;
    let candidate_is_active = active_revision.as_ref() == Some(&bundle.revision);
    let valid = !bundle.diagnostics.has_errors();
    let state = if !valid {
        "invalid_candidate"
    } else if active_revision.is_none() {
        "unpublished_candidate"
    } else if candidate_is_active {
        "active"
    } else {
        "valid_candidate"
    };
    Ok(Success {
        command: "status",
        human: format!(
            "State: {state}\nCandidate: {} ({})\nActive: {}",
            bundle.revision,
            if valid { "valid" } else { "invalid" },
            active_revision
                .as_ref()
                .map_or("none", |revision| revision.0.as_str())
        ),
        data: json!({
            "state": state,
            "candidate_revision": bundle.revision,
            "candidate_valid": valid,
            "active_revision": active_revision,
            "active_entry": active_entry,
            "candidate_is_active": candidate_is_active,
            "diagnostics": bundle.diagnostics.as_slice(),
        }),
    })
}

fn command_publish(cli: &Cli, args: &PublishArgs) -> Result<Success, Failure> {
    let origin = match args.origin {
        OriginArg::Human => ChangeOrigin::human(&args.actor),
        OriginArg::Agent => ChangeOrigin::agent(&args.actor),
        OriginArg::System => ChangeOrigin::system(&args.actor),
    };
    let outcome = execute_production_view(
        &cli.project,
        ProductionViewRequest {
            expected_revision: None,
            operation: ProductionViewOperation::PublishCandidate,
            provenance: ProductionViewProvenance {
                origin,
                summary: args.summary.clone(),
                explanation: args.explanation.clone(),
            },
        },
    )
    .map_err(|error| match error {
        ProductionViewError::InvalidBase { .. } => Failure::blocked(
            "publish",
            "invalid_candidate",
            "invalid Candidate Revision was not published; the previous Active Revision is unchanged",
            json!(error.diagnostics()),
        ),
        ProductionViewError::History(error) => publication_failure(error),
        ProductionViewError::Project(error) => {
            Failure::operational("publish", "project_io", error)
        }
        error => Failure::operational("publish", "history_error", error),
    })?;
    let revision = outcome.history_entry.revision.clone();
    let mut human = format!(
        "Published {} as history entry {}",
        revision, outcome.history_entry.id
    );
    for diagnostic in &outcome.diagnostics {
        human.push_str(&format!("\n{}: {}", diagnostic.code, diagnostic.message));
    }
    Ok(Success {
        command: "publish",
        human,
        data: json!({
            "revision": revision,
            "history_entry": outcome.history_entry,
            "diagnostics": outcome.diagnostics,
        }),
    })
}

fn publication_failure(error: HistoryError) -> Failure {
    match error {
        error @ HistoryError::StaleCandidate { .. } => {
            Failure::conflict("publish", "stale_candidate", error)
        }
        error @ HistoryError::AlreadyActive(_) => {
            Failure::conflict("publish", "already_active", error)
        }
        error @ (HistoryError::InvalidCandidate(_)
        | HistoryError::InvalidProvenance(_)
        | HistoryError::WrongProject) => Failure::blocked(
            "publish",
            "publication_rejected",
            error.to_string(),
            json!([]),
        ),
        error => Failure::operational("publish", "history_error", error),
    }
}

fn command_check(cli: &Cli) -> Result<Success, Failure> {
    let bundle = load(cli, "check")?;
    let Some(project) = bundle.project.as_ref() else {
        return Err(Failure::blocked(
            "check",
            "unparseable_candidate",
            "Candidate Project could not be parsed",
            json!(bundle.diagnostics.as_slice()),
        ));
    };
    let report = check_musical_sketch(project);
    if !report.passed {
        return Err(Failure::blocked(
            "check",
            "acceptance_failed",
            "Candidate does not satisfy objective Musical Sketch checks",
            json!(report),
        ));
    }
    Ok(Success {
        command: "check",
        human: "All objective Musical Sketch checks passed".to_owned(),
        data: json!(report),
    })
}

fn audition_plan(args: &PlayArgs) -> Result<AuditionPlan, Failure> {
    let parts = args.target.split('/').collect::<Vec<_>>();
    let target = match parts.as_slice() {
        ["song"] => AuditionTarget::Song,
        ["track", track] if !track.is_empty() => AuditionTarget::Track {
            track: (*track).to_owned(),
        },
        ["clip", clip] if !clip.is_empty() => AuditionTarget::Clip {
            clip: (*clip).to_owned(),
            track: None,
        },
        ["clip", track, clip] if !track.is_empty() && !clip.is_empty() => AuditionTarget::Clip {
            clip: (*clip).to_owned(),
            track: Some((*track).to_owned()),
        },
        ["pattern", pattern] if !pattern.is_empty() => AuditionTarget::Pattern {
            pattern: (*pattern).to_owned(),
            track: None,
        },
        ["pattern", pattern, track] if !pattern.is_empty() && !track.is_empty() => {
            AuditionTarget::Pattern {
                pattern: (*pattern).to_owned(),
                track: Some((*track).to_owned()),
            }
        }
        ["asset", asset] if !asset.is_empty() => AuditionTarget::Asset {
            asset: (*asset).to_owned(),
            start_frame: args.sample_start_frame,
            end_frame: args.sample_end_frame,
        },
        ["mapping", instrument, mapping] if !instrument.is_empty() && !mapping.is_empty() => {
            AuditionTarget::Mapping {
                instrument: (*instrument).to_owned(),
                mapping: (*mapping).to_owned(),
                track: None,
            }
        }
        ["mapping", instrument, mapping, track]
            if !instrument.is_empty() && !mapping.is_empty() && !track.is_empty() =>
        {
            AuditionTarget::Mapping {
                instrument: (*instrument).to_owned(),
                mapping: (*mapping).to_owned(),
                track: Some((*track).to_owned()),
            }
        }
        ["occurrence", pattern, occurrence] if !pattern.is_empty() && !occurrence.is_empty() => {
            AuditionTarget::Occurrence {
                pattern: (*pattern).to_owned(),
                occurrence: (*occurrence).to_owned(),
                track: None,
            }
        }
        ["occurrence", pattern, occurrence, track]
            if !pattern.is_empty() && !occurrence.is_empty() && !track.is_empty() =>
        {
            AuditionTarget::Occurrence {
                pattern: (*pattern).to_owned(),
                occurrence: (*occurrence).to_owned(),
                track: Some((*track).to_owned()),
            }
        }
        _ => {
            return Err(Failure::blocked(
                "play",
                "invalid_audition_target",
                "--target must be song, track/ID, clip/[TRACK/]ID, pattern/ID[/TRACK], asset/ID, mapping/INSTRUMENT/MAPPING[/TRACK], or occurrence/PATTERN/ID[/TRACK]",
                json!([]),
            ));
        }
    };
    if !matches!(target, AuditionTarget::Asset { .. })
        && (args.sample_start_frame.is_some() || args.sample_end_frame.is_some())
    {
        return Err(Failure::blocked(
            "play",
            "invalid_audition_target",
            "--sample-start-frame and --sample-end-frame require an asset target",
            json!([]),
        ));
    }
    if let (Some(start), Some(end)) = (args.sample_start_frame, args.sample_end_frame)
        && start >= end
    {
        return Err(Failure::blocked(
            "play",
            "invalid_audition_target",
            "sample region start must precede its exclusive end",
            json!([]),
        ));
    }
    let transient_bypass = args
        .bypass
        .iter()
        .cloned()
        .map(|processor| (processor, true))
        .collect::<BTreeMap<_, _>>();
    Ok(AuditionPlan {
        target,
        path: args.path.into(),
        range: AuditionRange {
            from: args.from.clone(),
            to: args.to.clone(),
            looping: args.loop_range,
        },
        transient_bypass,
        soloed_channels: Default::default(),
        cue: None,
    })
}

fn command_play(cli: &Cli, args: &PlayArgs) -> Result<Success, Failure> {
    if args
        .seconds
        .is_some_and(|seconds| !seconds.is_finite() || seconds <= 0.0)
    {
        return Err(Failure::blocked(
            "play",
            "invalid_duration",
            "--seconds must be a positive finite value",
            json!([]),
        ));
    }
    let candidate = load(cli, "play")?;
    let active = {
        let store = HistoryStore::open(&candidate.root)
            .map_err(|error| Failure::operational("play", "history_error", error))?;
        store
            .active_bundle()
            .map_err(|error| Failure::operational("play", "history_error", error))?
            .ok_or_else(|| {
                Failure::blocked(
                    "play",
                    "no_active_revision",
                    "Project has no Active Revision; publish a valid Candidate first",
                    json!([]),
                )
            })?
    };
    let project = active.publishable().ok_or_else(|| {
        Failure::blocked(
            "play",
            "invalid_active_revision",
            "Active Revision is invalid",
            json!([]),
        )
    })?;
    let audition_plan = audition_plan(args)?;
    let prepared = audition_plan
        .prepare_with_cache(
            &active.revision,
            project,
            &active.assets,
            Default::default(),
            Some(&active.root),
        )
        .map_err(|error| {
            Failure::blocked(
                "play",
                "audition_prepare_failed",
                error.to_string(),
                json!([]),
            )
        })?;
    let audition_status = prepared.status().clone();
    let mix_graph = prepared.mix_graph_inspection().clone();
    let initial_inspection = prepared.inspection();
    let start_frame = audition_status.start_frame;
    let end_frame = audition_status.end_frame;
    let range_data = json!({
        "from_locator": args.from,
        "to_locator": args.to,
        "start_frame": start_frame,
        "end_frame": end_frame,
        "loop": audition_status.looping,
    });
    if args.plan {
        return Ok(Success {
            command: "play",
            human: format!(
                "Audition {:?} via {:?} over [{start_frame}, {end_frame}) frames{}",
                audition_status.target,
                audition_status.path,
                if audition_status.looping {
                    " · looped"
                } else {
                    ""
                }
            ),
            data: json!({
                "active_revision": active.revision,
                "candidate_revision": candidate.revision,
                "candidate_was_active": candidate.revision == active.revision,
                "range": range_data,
                "audition": initial_inspection,
            }),
        });
    }

    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if args.loop_range && args.seconds.is_none() && !interactive {
        return Err(Failure::blocked(
            "play",
            "unbounded_loop",
            "non-interactive loop playback requires --seconds",
            json!([]),
        ));
    }
    let mut player = Player::start(prepared.into_runtime())
        .map_err(|error| Failure::operational("play", "audio_unavailable", error))?;
    let started = std::time::Instant::now();
    let mut report;
    let mut stream_failure = None;
    loop {
        report = player.poll();
        if report.overloaded {
            stream_failure = Some((
                "audio_overload",
                "playback stopped because this Project cannot be computed in real time on this \
                 machine (CPU overload); see `crump qualify`, or use `crump render`"
                    .to_owned(),
            ));
            break;
        }
        if report.stream_state == StreamStatus::Error {
            stream_failure = Some((
                "pipewire_stream_error",
                "PipeWire stream entered an error state".to_owned(),
            ));
            break;
        }
        if report.stream_state == StreamStatus::Stopped && report.callbacks > 0 {
            stream_failure = Some((
                "pipewire_stream_stopped",
                "PipeWire stream stopped before playback completed".to_owned(),
            ));
            break;
        }
        if report.callbacks == 0 && started.elapsed() >= std::time::Duration::from_secs(10) {
            stream_failure = Some((
                "pipewire_stream_timeout",
                format!(
                    "PipeWire stream produced no audio callbacks within 10 seconds (state: {:?})",
                    report.stream_state
                ),
            ));
            break;
        }
        if !audition_status.looping && report.engine.frame.saturating_add(1) >= end_frame {
            break;
        }
        if args
            .seconds
            .is_some_and(|seconds| started.elapsed().as_secs_f64() >= seconds)
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    player
        .shutdown()
        .map_err(|error| Failure::operational("play", "shutdown_failed", error))?;
    if let Some((code, message)) = stream_failure {
        return Err(Failure::operational("play", code, message));
    }
    let audition_inspection = inspection_from_parts(
        audition_status,
        &mix_graph,
        report.engine,
        &audition_plan.transient_bypass,
    );
    Ok(Success {
        command: "play",
        human: format!(
            "Played Active Revision {} ({:.2}s, peak {:.3})",
            active.revision,
            started.elapsed().as_secs_f64(),
            report.engine.peak
        ),
        data: json!({
            "active_revision": active.revision,
            "candidate_revision": candidate.revision,
            "candidate_was_active": candidate.revision == active.revision,
            "elapsed_seconds": started.elapsed().as_secs_f64(),
            "range": range_data,
            "audition": audition_inspection,
            "telemetry": report,
        }),
    })
}

fn command_gui(cli: &Cli) -> Result<Success, Failure> {
    if cli.json {
        return Err(Failure::blocked(
            "gui",
            "interactive_command",
            "the desktop Production Workspace is interactive and cannot use --json",
            json!([]),
        ));
    }
    // A window can be launched without a terminal, where the interactive Project picker cannot
    // run, so the Project must then already be identified.
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if workspace_needs_project_picker(cli) && !terminal {
        return Err(Failure::blocked(
            "gui",
            "project_required",
            format!(
                "{} is not a Crump Project; pass --project with a Project directory",
                cli.project.display()
            ),
            json!([]),
        ));
    }
    let Some(project) = interactive_project(cli, "gui")? else {
        return Ok(Success {
            command: "gui",
            human: "Project selection cancelled".to_owned(),
            data: json!({ "closed": true, "opened": false }),
        });
    };

    #[cfg(feature = "gui")]
    {
        crate::workspace::run_gui(&project)
            .map_err(|error| Failure::operational("gui", "workspace_error", error))?;
        Ok(Success {
            command: "gui",
            human: "Production Workspace closed".to_owned(),
            data: json!({ "closed": true, "opened": true, "project": project }),
        })
    }
    #[cfg(not(feature = "gui"))]
    Err(Failure::operational(
        "gui",
        "desktop_client_unavailable",
        format!(
            "this build has no desktop client and cannot open {}; rebuild with the `gui` feature",
            project.display()
        ),
    ))
}

/// The Project an interactive client should open, asking the terminal Project picker when the
/// working directory is not a Project. `None` means the user cancelled the picker.
fn interactive_project(cli: &Cli, command: &'static str) -> Result<Option<PathBuf>, Failure> {
    if !workspace_needs_project_picker(cli) {
        return Ok(Some(cli.project.clone()));
    }
    match select_project(&cli.project)
        .map_err(|error| Failure::operational(command, "project_selection", error))?
    {
        ProjectSelection::Selected(project) => Ok(Some(project)),
        ProjectSelection::Cancelled => Ok(None),
    }
}

pub(super) fn workspace_needs_project_picker(cli: &Cli) -> bool {
    !cli.project_explicit && !cli.project.join(crate::project::PROJECT_FILE).is_file()
}

fn command_render(cli: &Cli, args: &RenderArgs) -> Result<Success, Failure> {
    let candidate = load(cli, "render")?;
    let active = {
        let store = HistoryStore::open(&candidate.root)
            .map_err(|error| Failure::operational("render", "history_error", error))?;
        store
            .active_bundle()
            .map_err(|error| Failure::operational("render", "history_error", error))?
            .ok_or_else(|| {
                Failure::blocked(
                    "render",
                    "no_active_revision",
                    "Project has no Active Revision; publish a valid Candidate first",
                    json!([]),
                )
            })?
    };
    let output = if args.output.is_absolute() {
        args.output.clone()
    } else {
        candidate.root.join(&args.output)
    };
    if args.plan {
        let project = active.project.as_ref().ok_or_else(|| {
            Failure::operational(
                "render",
                "render_failed",
                "Active Revision could not be parsed",
            )
        })?;
        let compiled = CompiledProject::compile_for(
            project,
            &active.assets,
            crate::engine::AdmissionProfile::Offline,
        )
        .map_err(|error| Failure::operational("render", "render_failed", error))?;
        let stems = plan_render_stems(&compiled, &args.stems)
            .map_err(|error| Failure::operational("render", "render_failed", error))?;
        let arrangement_frames = compiled.arrangement_frames();
        let total_frames = compiled.total_frames();
        let render_tail_frames = total_frames.saturating_sub(arrangement_frames);
        let tail_policy = args
            .tail
            .map(RenderTailPolicy::from)
            .unwrap_or(project.render_tail_policy);
        let output_frame_count = match tail_policy {
            RenderTailPolicy::Append => total_frames,
            RenderTailPolicy::Wrap => arrangement_frames,
        };
        let duration_seconds = output_frame_count as f64 / f64::from(project.sample_rate);
        let (planned_destination, destination_exists) =
            inspect_render_destination(&active, &output)
                .map_err(|error| Failure::operational("render", "unsafe_destination", error))?;
        return Ok(Success {
            command: "render",
            human: format!(
                "Render Range: [0, {total_frames}) frames -> {output_frame_count} output frames ({tail_policy}, {duration_seconds:.6} seconds)\nDestination: {}",
                planned_destination.display()
            ),
            data: json!({
                "candidate_revision": candidate.revision,
                "rendered_active_revision": active.revision,
                "candidate_was_active": candidate.revision == active.revision,
                "destination": planned_destination,
                "destination_exists": destination_exists,
                "would_replace": !args.no_replace && destination_exists,
                "would_conflict": args.no_replace && destination_exists,
                "render_range": {
                    "start_frame": 0,
                    "arrangement_end_frame": arrangement_frames,
                    "render_tail_frames": render_tail_frames,
                    "end_frame_exclusive": total_frames,
                    "tail_policy": tail_policy,
                    "output_frame_count": output_frame_count,
                    "sample_rate": project.sample_rate,
                    "duration_seconds": duration_seconds,
                },
                "stems": stems,
            }),
        });
    }
    if args.no_replace && output.exists() {
        return Err(Failure::conflict(
            "render",
            "destination_exists",
            format!("render destination {} already exists", output.display()),
        ));
    }
    let mut options = RenderOptions::new(output);
    options.replace = !args.no_replace;
    options.stems.clone_from(&args.stems);
    options.tail_policy_override = args.tail.map(RenderTailPolicy::from);
    if let Some(threads) = args.threads {
        options.threads = OfflineThreads::at_most(threads);
    }
    // A long render that is told to stop reports that, and removes its staging, instead of dying
    // silently with partial files left behind.
    options.interrupt = Interrupt::on_termination_signals()
        .map_err(|error| Failure::operational("render", "signal_handling", error))?;
    let result = render_project(&active, &options).map_err(|error| match error {
        EngineError::Interrupted { signal } => Failure::interrupted(
            "render",
            signal,
            format!(
                "render interrupted by {signal}; nothing was published and staging was removed"
            ),
        ),
        error => Failure::operational("render", "render_failed", error),
    })?;
    Ok(Success {
        command: "render",
        human: {
            let mut human = format!(
                "Rendered {} frames to {}\nWAV SHA-256: {}",
                result.manifest.frame_count,
                result.wav.display(),
                result.manifest.wav_sha256
            );
            if result.manifest.wrap_peak_exceeded {
                let pre_wrap = result.manifest.pre_wrap_peak.unwrap_or(0.0);
                human.push_str(&format!(
                    "\nwarning: wrap tail folding raised sample peak from {pre_wrap:.6} to {:.6}; adjust Master headroom or limiter ceiling",
                    result.manifest.analysis.sample_peak
                ));
            }
            if result.manifest.feedback_mutes > 0 {
                human.push_str(&format!(
                    "\nwarning: the feedback guard muted {} runaway or non-finite graph voice(s); check delay_line loop gain",
                    result.manifest.feedback_mutes
                ));
            }
            human
        },
        data: json!({
            "candidate_revision": candidate.revision,
            "rendered_active_revision": active.revision,
            "candidate_was_active": candidate.revision == active.revision,
            "render": result,
        }),
    })
}

fn command_qualify(cli: &Cli, args: &QualifyArgs) -> Result<Success, Failure> {
    if !args.maximum_p999_utilization.is_finite()
        || args.maximum_p999_utilization <= 0.0
        || args.maximum_p999_utilization > 1.0
    {
        return Err(Failure::blocked(
            "qualify",
            "invalid_utilization_margin",
            "--maximum-p999-utilization must be finite and in (0, 1]",
            json!([]),
        ));
    }
    let candidate = load(cli, "qualify")?;
    let (active, history_dir) = {
        let store = HistoryStore::open(&candidate.root)
            .map_err(|error| Failure::operational("qualify", "history_error", error))?;
        let active = store
            .active_bundle()
            .map_err(|error| Failure::operational("qualify", "history_error", error))?
            .ok_or_else(|| {
                Failure::blocked(
                    "qualify",
                    "no_active_revision",
                    "Project has no Active Revision; publish a valid Candidate first",
                    json!([]),
                )
            })?;
        (active, store.storage_directory().to_owned())
    };
    let project = active.publishable().ok_or_else(|| {
        Failure::blocked(
            "qualify",
            "invalid_active_revision",
            "Active Revision is invalid",
            json!([]),
        )
    })?;
    let compiled = CompiledProject::compile_with_assets(project, &active.assets)
        .map_err(|error| Failure::operational("qualify", "compile_failed", error))?;
    let locator_frame = |locator_id: &str| {
        project
            .song
            .locators
            .iter()
            .find(|locator| locator.id == locator_id)
            .ok_or_else(|| {
                Failure::blocked(
                    "qualify",
                    "unknown_locator",
                    format!("unknown Song Locator `{locator_id}`"),
                    json!([]),
                )
            })?
            .at
            .to_frames(project.song.tempo_bpm, project.sample_rate)
            .map_err(|error| {
                Failure::blocked("qualify", "invalid_range", error.to_string(), json!([]))
            })
    };
    let start_frame = args.from.as_deref().map_or(Ok(0), locator_frame)?;
    let end_frame = args
        .to
        .as_deref()
        .map_or(Ok(compiled.total_frames()), locator_frame)?;
    if start_frame >= end_frame {
        return Err(Failure::blocked(
            "qualify",
            "invalid_range",
            "the qualification start must precede its end",
            json!([]),
        ));
    }
    let options = QualificationOptions {
        start_frame,
        end_frame,
        quantum_frames: args.quantum,
        maximum_p999_utilization: args.maximum_p999_utilization,
    };
    let output = args
        .output
        .as_ref()
        .map(|path| {
            let path = if path.is_absolute() {
                path.clone()
            } else {
                candidate.root.join(path)
            };
            inspect_qualification_output(&candidate, &active, &history_dir, &path)
        })
        .transpose()
        .map_err(|error| {
            Failure::blocked(
                "qualify",
                "unsafe_destination",
                error.to_string(),
                json!([]),
            )
        })?;
    let resources = &compiled.mix_graph_inspection().resources;
    if args.plan {
        return Ok(Success {
            command: "qualify",
            human: format!(
                "Qualification range [{start_frame}, {end_frame}) at {} frames · offline plan only",
                args.quantum
            ),
            data: json!({
                "candidate_revision": candidate.revision,
                "qualified_active_revision": active.revision,
                "candidate_was_active": candidate.revision == active.revision,
                "range": {
                    "from_locator": args.from,
                    "to_locator": args.to,
                    "start_frame": start_frame,
                    "end_frame": end_frame,
                    "sample_rate": project.sample_rate,
                    "duration_seconds": (end_frame - start_frame) as f64 / f64::from(project.sample_rate),
                },
                "quantum_frames": args.quantum,
                "final_block_frames": ((end_frame - start_frame - 1) % args.quantum as u64 + 1),
                "maximum_p999_utilization": args.maximum_p999_utilization,
                "resources": resources,
                "report_path": output,
                "report_exists": output.as_ref().is_some_and(|path| path.exists()),
                "would_replace": args.replace && output.as_ref().is_some_and(|path| path.exists()),
                "would_conflict": !args.replace && output.as_ref().is_some_and(|path| path.exists()),
                "backend": "offline",
                "automated_evidence_required": [
                    "realtime::native::tests::maximum_topology_steady_state_and_controls_are_allocation_free",
                    "realtime::native::tests::maximum_topology_publication_transition_and_reclamation_are_allocation_free",
                    "realtime::native::tests::granular_spectral_independent_maxima_callback_is_allocation_free",
                ],
                "external_evidence_required": [
                    "independent producer workflow and level-matched listening judgment",
                    "PipeWire xrun count from the target graph",
                    "named-hardware 30-minute realtime endurance",
                ],
            }),
        });
    }

    if !args.replace
        && let Some(path) = &output
        && path.exists()
    {
        return Err(Failure::conflict(
            "qualify",
            "report_exists",
            format!("qualification report {} already exists", path.display()),
        ));
    }
    let report = qualify_compiled_project(&active, &compiled, options)
        .map_err(|error| Failure::operational("qualify", "qualification_failed", error))?;
    if let Some(path) = &output {
        let mut bytes = serde_json::to_vec_pretty(&report)
            .map_err(|error| Failure::operational("qualify", "report_failed", error))?;
        bytes.push(b'\n');
        if let Err(error) = write_atomic_file(path, &bytes, args.replace) {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                return Err(Failure::conflict(
                    "qualify",
                    "report_exists",
                    format!("qualification report {} already exists", path.display()),
                ));
            }
            return Err(Failure::operational("qualify", "report_failed", error));
        }
    }
    if args.require_pass && !report.passed {
        return Err(Failure {
            command: "qualify",
            code: "qualification_not_passed",
            message: format!(
                "qualification failed: p99.9 {:.3} (maximum {:.3}), missed deadlines {}, non-finite samples {}",
                report.p999_callback_utilization,
                report.maximum_p999_utilization,
                report.missed_deadlines,
                report.non_finite_sample_count,
            ),
            exit_code: 1,
            diagnostics: json!([{
                "report_path": output,
                "qualification": report,
            }]),
        });
    }
    Ok(Success {
        command: "qualify",
        human: format!(
            "Profiled {} frames at quantum {} · p99.9 {:.3} · missed {} · {}",
            report.profiled_frames,
            report.actual_quantum_frames,
            report.p999_callback_utilization,
            report.missed_deadlines,
            if report.passed { "PASS" } else { "FAIL" }
        ),
        data: json!({
            "candidate_revision": candidate.revision,
            "qualified_active_revision": active.revision,
            "candidate_was_active": candidate.revision == active.revision,
            "report_path": output,
            "qualification": report,
        }),
    })
}

fn command_history(cli: &Cli, command: &HistoryCommand) -> Result<Success, Failure> {
    let bundle = load(cli, "history")?;
    match command {
        HistoryCommand::CommitMessage => {
            let message = open_history(&bundle.root)?
                .commit_message()
                .map_err(|error| history_failure("history.commit-message", error))?;
            Ok(Success {
                command: "history.commit-message",
                human: message.clone().unwrap_or_default(),
                data: json!({ "message": message }),
            })
        }
        HistoryCommand::List => {
            let store = open_history(&bundle.root)?;
            let entries = store
                .list()
                .map_err(|error| history_failure("history.list", error))?;
            let human = if entries.is_empty() {
                "Project History is empty".to_owned()
            } else {
                entries
                    .iter()
                    .map(|entry| {
                        format!(
                            "{}  {}  {:?}/{}  {}",
                            entry.id,
                            entry.revision,
                            entry.origin.kind,
                            entry.origin.name,
                            entry.summary
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok(Success {
                command: "history.list",
                human,
                data: json!({ "entries": entries }),
            })
        }
        HistoryCommand::Show { id } => {
            let store = open_history(&bundle.root)?;
            let entry = store
                .entry(id)
                .map_err(|error| history_failure("history.show", error))?;
            let diff = store
                .diff(id)
                .map_err(|error| history_failure("history.show", error))?;
            Ok(Success {
                command: "history.show",
                human: format!(
                    "{} · {}\n{} / {}\n{}\n\n{}",
                    entry.id,
                    entry.summary,
                    entry.origin.name,
                    entry.created_at,
                    entry.explanation,
                    diff
                ),
                data: json!({ "entry": entry, "diff": diff }),
            })
        }
        HistoryCommand::Diff { id } => {
            let store = open_history(&bundle.root)?;
            let diff = store
                .diff(id)
                .map_err(|error| history_failure("history.diff", error))?;
            Ok(Success {
                command: "history.diff",
                human: diff.clone(),
                data: json!({ "id": id, "diff": diff }),
            })
        }
        HistoryCommand::Restore {
            id,
            explanation,
            actor,
        } => {
            let outcome = execute_production_view(
                &bundle.root,
                ProductionViewRequest {
                    expected_revision: Some(bundle.revision.clone()),
                    operation: ProductionViewOperation::RestoreHistory {
                        entry_id: id.clone(),
                    },
                    provenance: ProductionViewProvenance::human(
                        actor,
                        "Restore selected Project state",
                        explanation,
                    ),
                },
            )
            .map_err(|error| match error {
                ProductionViewError::History(error) => history_failure("history.restore", error),
                ProductionViewError::Project(error) => {
                    Failure::operational("history.restore", "project_io", error)
                }
                ProductionViewError::Edit(EditError::StaleRevision { .. }) => {
                    Failure::conflict("history.restore", "history_conflict", error)
                }
                error => Failure::operational("history.restore", "history_error", error),
            })?;
            Ok(Success {
                command: "history.restore",
                human: format!(
                    "Restored {id} as new history entry {}",
                    outcome.history_entry.id
                ),
                data: json!({ "history_entry": outcome.history_entry }),
            })
        }
    }
}

fn history_failure(command: &'static str, error: HistoryError) -> Failure {
    match error {
        HistoryError::UnknownEntry(id) => Failure::blocked(
            command,
            "unknown_history_entry",
            format!("unknown committed history entry `{id}`"),
            json!([]),
        ),
        error @ (HistoryError::AlreadyActive(_) | HistoryError::StaleCandidate { .. }) => {
            Failure::conflict(command, "history_conflict", error)
        }
        error @ (HistoryError::InvalidCandidate(_)
        | HistoryError::InvalidProvenance(_)
        | HistoryError::WrongProject) => {
            Failure::blocked(command, "history_rejected", error.to_string(), json!([]))
        }
        error => Failure::operational(command, "history_error", error),
    }
}

fn command_edit(cli: &Cli, command: &EditCommand) -> Result<Success, Failure> {
    if let Some((operation, summary, operation_command)) = shared_edit_operation(command) {
        return execute_cli_production_view(cli, operation, summary, operation_command);
    }
    let bundle = load(cli, "edit")?;
    if bundle.diagnostics.has_errors() {
        return Err(Failure::blocked(
            "edit",
            "invalid_base",
            "Production View edits require a valid Active Revision",
            json!(bundle.diagnostics.as_slice()),
        ));
    }
    let multi_replacement_edit = match command {
        EditCommand::GrooveCreate(EditGrooveCreateArgs {
            id,
            grid,
            swing,
            timing,
            velocity,
            probability,
            seed,
            summary,
        }) => Some((
            vec![
                create_groove(
                    &bundle,
                    &GroovePlacement {
                        id: id.clone(),
                        grid: grid.clone(),
                        swing: *swing,
                        timing: timing.clone(),
                        velocity: *velocity,
                        probability: *probability,
                        seed: *seed,
                    },
                )
                .map_err(|error| sample_edit_failure("edit.groove_create", error))?,
            ],
            summary.as_str(),
        )),
        EditCommand::GrooveUpdate(EditGrooveUpdateArgs {
            id,
            grid,
            swing,
            timing,
            velocity,
            probability,
            seed,
            summary,
        }) => Some((
            update_groove(
                &bundle,
                &GroovePlacement {
                    id: id.clone(),
                    grid: grid.clone(),
                    swing: *swing,
                    timing: timing.clone(),
                    velocity: *velocity,
                    probability: *probability,
                    seed: *seed,
                },
            )
            .map_err(|error| sample_edit_failure("edit.groove_update", error))?,
            summary.as_str(),
        )),
        EditCommand::GrooveDelete(EditGrooveDeleteArgs { id, summary }) => Some((
            vec![
                delete_groove(&bundle, id)
                    .map_err(|error| sample_edit_failure("edit.groove_delete", error))?,
            ],
            summary.as_str(),
        )),
        EditCommand::PatternVariationCreate(EditPatternVariationCreateArgs {
            id,
            source,
            rotate,
            transpose,
            velocity,
            reverse,
            probability,
            seed,
            summary,
        }) => Some((
            vec![
                create_pattern_variation(
                    &bundle,
                    &PatternVariationPlacement {
                        id: id.clone(),
                        source: source.clone(),
                        rotate: rotate.clone(),
                        transpose_semitones: *transpose,
                        velocity_scale: *velocity,
                        reverse: *reverse,
                        probability: *probability,
                        seed: *seed,
                    },
                )
                .map_err(|error| sample_edit_failure("edit.pattern_variation_create", error))?,
            ],
            summary.as_str(),
        )),
        EditCommand::PatternVariationUpdate(EditPatternVariationUpdateArgs {
            id,
            source,
            rotate,
            transpose,
            velocity,
            reverse,
            probability,
            seed,
            summary,
        }) => Some((
            update_pattern_variation(
                &bundle,
                &PatternVariationPlacement {
                    id: id.clone(),
                    source: source.clone(),
                    rotate: rotate.clone(),
                    transpose_semitones: *transpose,
                    velocity_scale: *velocity,
                    reverse: *reverse,
                    probability: *probability,
                    seed: *seed,
                },
            )
            .map_err(|error| sample_edit_failure("edit.pattern_variation_update", error))?,
            summary.as_str(),
        )),
        EditCommand::PatternVariationDelete(EditPatternVariationDeleteArgs { id, summary }) => {
            Some((
                vec![delete_pattern_variation(&bundle, id).map_err(|error| {
                    sample_edit_failure("edit.pattern_variation_delete", error)
                })?],
                summary.as_str(),
            ))
        }
        EditCommand::ParameterLockCreate(EditParameterLockCreateArgs {
            pattern,
            id,
            at,
            parameter,
            value,
            timing,
            summary,
        }) => {
            let at = resolve_edit_time(&bundle, at, timing, "edit.parameter_lock_create")?;
            Some((
                vec![
                    create_parameter_lock(
                        &bundle,
                        &ParameterLockPlacement {
                            pattern: pattern.clone(),
                            id: id.clone(),
                            at,
                            parameter: parameter.clone(),
                            value: value.clone(),
                        },
                    )
                    .map_err(|error| sample_edit_failure("edit.parameter_lock_create", error))?,
                ],
                summary.as_str(),
            ))
        }
        EditCommand::ParameterLockUpdate(EditParameterLockUpdateArgs {
            pattern,
            id,
            at,
            parameter,
            value,
            timing,
            summary,
        }) => {
            let at = resolve_edit_time(&bundle, at, timing, "edit.parameter_lock_update")?;
            Some((
                update_parameter_lock(
                    &bundle,
                    &ParameterLockPlacement {
                        pattern: pattern.clone(),
                        id: id.clone(),
                        at,
                        parameter: parameter.clone(),
                        value: value.clone(),
                    },
                )
                .map_err(|error| sample_edit_failure("edit.parameter_lock_update", error))?,
                summary.as_str(),
            ))
        }
        EditCommand::ParameterLockDelete(EditParameterLockDeleteArgs {
            pattern,
            id,
            summary,
        }) => Some((
            vec![
                delete_parameter_lock(&bundle, pattern, id)
                    .map_err(|error| sample_edit_failure("edit.parameter_lock_delete", error))?,
            ],
            summary.as_str(),
        )),
        EditCommand::ClipGroove(EditClipGrooveArgs {
            id,
            groove,
            summary,
        }) => Some((
            vec![
                set_clip_groove(&bundle, id, groove.as_deref())
                    .map_err(|error| sample_edit_failure("edit.clip_groove", error))?,
            ],
            summary.as_str(),
        )),
        EditCommand::TimeInsert(EditTimeInsertArgs {
            at,
            duration,
            automation,
            timing,
            summary,
        }) => {
            let at = resolve_edit_time(&bundle, at, timing, "edit.time_insert")?;
            let duration = resolve_edit_time(&bundle, duration, timing, "edit.time_insert")?;
            Some((
                insert_arrangement_time(&bundle, &at, &duration, (*automation).into())
                    .map_err(|error| sample_edit_failure("edit.time_insert", error))?,
                summary.as_str(),
            ))
        }
        EditCommand::TimeDelete(EditTimeDeleteArgs {
            at,
            duration,
            automation,
            timing,
            summary,
        }) => {
            let at = resolve_edit_time(&bundle, at, timing, "edit.time_delete")?;
            let duration = resolve_edit_time(&bundle, duration, timing, "edit.time_delete")?;
            Some((
                delete_arrangement_time(&bundle, &at, &duration, (*automation).into())
                    .map_err(|error| sample_edit_failure("edit.time_delete", error))?,
                summary.as_str(),
            ))
        }
        EditCommand::TimeDuplicate(EditTimeDuplicateArgs {
            source_at,
            duration,
            destination,
            suffix,
            automation,
            timing,
            summary,
        }) => {
            let source_at = resolve_edit_time(&bundle, source_at, timing, "edit.time_duplicate")?;
            let duration = resolve_edit_time(&bundle, duration, timing, "edit.time_duplicate")?;
            let destination =
                resolve_edit_time(&bundle, destination, timing, "edit.time_duplicate")?;
            Some((
                duplicate_arrangement_time(
                    &bundle,
                    &source_at,
                    &duration,
                    &destination,
                    suffix,
                    (*automation).into(),
                )
                .map_err(|error| sample_edit_failure("edit.time_duplicate", error))?,
                summary.as_str(),
            ))
        }
        EditCommand::LocatorCreate(EditLocatorCreateArgs {
            id,
            name,
            at,
            timing,
            summary,
        }) => {
            let at = resolve_edit_time(&bundle, at, timing, "edit.locator_create")?;
            Some((
                vec![
                    create_locator(&bundle, id, name, &at)
                        .map_err(|error| sample_edit_failure("edit.locator_create", error))?,
                ],
                summary.as_str(),
            ))
        }
        EditCommand::LocatorMove(EditLocatorMoveArgs {
            id,
            at,
            timing,
            summary,
        }) => {
            let at = resolve_edit_time(&bundle, at, timing, "edit.locator_move")?;
            Some((
                vec![
                    move_locator(&bundle, id, &at)
                        .map_err(|error| sample_edit_failure("edit.locator_move", error))?,
                ],
                summary.as_str(),
            ))
        }
        EditCommand::LocatorDelete(EditLocatorDeleteArgs { id, summary }) => Some((
            vec![
                delete_locator(&bundle, id)
                    .map_err(|error| sample_edit_failure("edit.locator_delete", error))?,
            ],
            summary.as_str(),
        )),
        EditCommand::ClipCreate(EditClipCreateArgs {
            track,
            id,
            pattern,
            start,
            duration,
            mode,
            offset,
            transpose,
            gain_db,
            fade_in,
            fade_out,
            groove,
            timing,
            summary,
        }) => {
            let mode = mode.parse::<ClipMode>().map_err(|error| {
                Failure::blocked(
                    "edit.clip_create",
                    "edit_rejected",
                    error.to_string(),
                    json!([]),
                )
            })?;
            let start = resolve_edit_time(&bundle, start, timing, "edit.clip_create")?;
            let duration = resolve_edit_time(&bundle, duration, timing, "edit.clip_create")?;
            let offset = resolve_edit_time(&bundle, offset, timing, "edit.clip_create")?;
            Some((
                vec![
                    create_clip(
                        &bundle,
                        track,
                        &ClipPlacement {
                            id: id.clone(),
                            pattern: pattern.clone(),
                            start,
                            duration,
                            mode,
                            source_offset: offset,
                            transpose_semitones: *transpose,
                            gain_db: *gain_db,
                            fade_in: fade_in.clone(),
                            fade_out: fade_out.clone(),
                            groove: groove.clone(),
                        },
                    )
                    .map_err(|error| sample_edit_failure("edit.clip_create", error))?,
                ],
                summary.as_str(),
            ))
        }
        EditCommand::ClipDelete(EditClipDeleteArgs { id, summary }) => Some((
            vec![
                delete_clip(&bundle, id)
                    .map_err(|error| sample_edit_failure("edit.clip_delete", error))?,
            ],
            summary.as_str(),
        )),
        EditCommand::ClipMove(EditClipMoveArgs {
            id,
            start,
            timing,
            summary,
        }) => {
            let start = resolve_edit_time(&bundle, start, timing, "edit.clip_move")?;
            Some((
                vec![
                    move_clip(&bundle, id, &start)
                        .map_err(|error| sample_edit_failure("edit.clip_move", error))?,
                ],
                summary.as_str(),
            ))
        }
        EditCommand::ClipResize(EditClipResizeArgs {
            id,
            duration,
            timing,
            summary,
        }) => {
            let duration = resolve_edit_time(&bundle, duration, timing, "edit.clip_resize")?;
            Some((
                vec![
                    resize_clip(&bundle, id, &duration)
                        .map_err(|error| sample_edit_failure("edit.clip_resize", error))?,
                ],
                summary.as_str(),
            ))
        }
        EditCommand::ClipDuplicate(EditClipDuplicateArgs {
            id,
            new_id,
            start,
            timing,
            summary,
        }) => {
            let start = resolve_edit_time(&bundle, start, timing, "edit.clip_duplicate")?;
            Some((
                vec![
                    duplicate_clip(&bundle, id, new_id, &start)
                        .map_err(|error| sample_edit_failure("edit.clip_duplicate", error))?,
                ],
                summary.as_str(),
            ))
        }
        EditCommand::ClipSplit(EditClipSplitArgs {
            id,
            new_id,
            at,
            timing,
            summary,
        }) => {
            let at = resolve_edit_time(&bundle, at, timing, "edit.clip_split")?;
            Some((
                split_clip(&bundle, id, new_id, &at)
                    .map_err(|error| sample_edit_failure("edit.clip_split", error))?,
                summary.as_str(),
            ))
        }
        EditCommand::ClipOffset(EditClipOffsetArgs {
            id,
            offset,
            timing,
            summary,
        }) => {
            let offset = resolve_edit_time(&bundle, offset, timing, "edit.clip_offset")?;
            Some((
                set_clip_source_offset(&bundle, id, &offset)
                    .map_err(|error| sample_edit_failure("edit.clip_offset", error))?,
                summary.as_str(),
            ))
        }
        EditCommand::ClipTranspose(EditClipTransposeArgs {
            id,
            semitones,
            summary,
        }) => Some((
            set_clip_transpose(&bundle, id, *semitones)
                .map_err(|error| sample_edit_failure("edit.clip_transpose", error))?,
            summary.as_str(),
        )),
        EditCommand::ClipGain(EditClipGainArgs {
            id,
            gain_db,
            summary,
        }) => Some((
            set_clip_gain(&bundle, id, *gain_db)
                .map_err(|error| sample_edit_failure("edit.clip_gain", error))?,
            summary.as_str(),
        )),
        EditCommand::ClipFade(EditClipFadeArgs {
            id,
            fade_in,
            fade_out,
            timing,
            summary,
        }) => {
            let fade_in = resolve_edit_time(&bundle, fade_in, timing, "edit.clip_fade")?;
            let fade_out = resolve_edit_time(&bundle, fade_out, timing, "edit.clip_fade")?;
            Some((
                set_clip_fades(&bundle, id, &fade_in, &fade_out)
                    .map_err(|error| sample_edit_failure("edit.clip_fade", error))?,
                summary.as_str(),
            ))
        }
        EditCommand::SamplePlace(EditSamplePlaceArgs {
            pattern,
            id,
            mapping,
            at,
            duration,
            start_frame,
            end_frame,
            gain_db,
            pan,
            fade_in,
            fade_out,
            velocity,
            timing,
            summary,
        }) => {
            let at = resolve_edit_time(&bundle, at, timing, "edit.sample_place")?;
            let duration = resolve_edit_time(&bundle, duration, timing, "edit.sample_place")?;
            Some((
                vec![
                    place_sample_occurrence(
                        &bundle,
                        pattern,
                        &SamplePlacement {
                            id: id.clone(),
                            mapping: mapping.clone(),
                            at,
                            duration,
                            start_frame: *start_frame,
                            end_frame: *end_frame,
                            gain_db: *gain_db,
                            pan: *pan,
                            fade_in_frames: *fade_in,
                            fade_out_frames: *fade_out,
                            velocity: *velocity,
                            direction: None,
                            loop_region: None,
                        },
                    )
                    .map_err(|error| sample_edit_failure("edit.sample_place", error))?,
                ],
                summary.as_str(),
            ))
        }
        EditCommand::SampleSliceMap(EditSampleSliceMapArgs {
            instrument,
            asset,
            prefix,
            start_key,
            boundaries,
            direction,
            summary,
        }) => {
            let start_key = parse_pitch(start_key).map_err(|error| {
                Failure::blocked(
                    "edit.sample_slice_map",
                    "invalid_pitch",
                    error.to_string(),
                    json!([]),
                )
            })?;
            Some((
                vec![
                    create_sample_slice_map(
                        &bundle,
                        &SampleSliceMapPlacement {
                            instrument: instrument.clone(),
                            asset: asset.clone(),
                            id_prefix: prefix.clone(),
                            start_key,
                            boundaries: boundaries.clone(),
                            direction: crate::model::SampleDirection::from(*direction),
                        },
                    )
                    .map_err(|error| sample_edit_failure("edit.sample_slice_map", error))?,
                ],
                summary.as_str(),
            ))
        }
        EditCommand::SampleMove(EditSampleMoveArgs {
            pattern,
            id,
            at,
            timing,
            summary,
        }) => {
            let at = resolve_edit_time(&bundle, at, timing, "edit.sample_move")?;
            Some((
                vec![
                    move_sample_occurrence(&bundle, pattern, id, &at)
                        .map_err(|error| sample_edit_failure("edit.sample_move", error))?,
                ],
                summary.as_str(),
            ))
        }
        EditCommand::SampleDuplicate(EditSampleDuplicateArgs {
            pattern,
            id,
            new_id,
            at,
            timing,
            summary,
        }) => {
            let at = resolve_edit_time(&bundle, at, timing, "edit.sample_duplicate")?;
            Some((
                vec![
                    duplicate_sample_occurrence(&bundle, pattern, id, new_id, &at)
                        .map_err(|error| sample_edit_failure("edit.sample_duplicate", error))?,
                ],
                summary.as_str(),
            ))
        }
        EditCommand::SampleSplit(EditSampleSplitArgs {
            pattern,
            id,
            new_id,
            at,
            source_frame,
            timing,
            summary,
        }) => {
            let at = resolve_edit_time(&bundle, at, timing, "edit.sample_split")?;
            Some((
                vec![
                    split_sample_occurrence(&bundle, pattern, id, new_id, &at, *source_frame)
                        .map_err(|error| sample_edit_failure("edit.sample_split", error))?,
                ],
                summary.as_str(),
            ))
        }
        EditCommand::SampleTrim(EditSampleTrimArgs { .. }) => {
            unreachable!("shared operation returned above")
        }
        EditCommand::SampleSlip(EditSampleSlipArgs {
            pattern,
            id,
            frames,
            summary,
        }) => Some((
            slip_sample_occurrence(&bundle, pattern, id, *frames)
                .map_err(|error| sample_edit_failure("edit.sample_slip", error))?,
            summary.as_str(),
        )),
        EditCommand::SampleFade(EditSampleFadeArgs { .. })
        | EditCommand::SampleDirection(EditSampleDirectionArgs { .. })
        | EditCommand::SampleLoop(EditSampleLoopArgs { .. })
        | EditCommand::SampleLoopClear(EditSampleLoopClearArgs { .. })
        | EditCommand::SampleGain(EditSampleGainArgs { .. })
        | EditCommand::SamplePan(EditSamplePanArgs { .. }) => {
            unreachable!("shared operation returned above")
        }
        _ => None,
    };
    if let Some((replacements, summary)) = multi_replacement_edit {
        return commit_cli_edit(&bundle, replacements, summary);
    }
    let (replacement, summary) = match command {
        EditCommand::Target(EditTargetArgs { .. })
        | EditCommand::Parameter(EditParameterArgs { .. })
        | EditCommand::TrackFreeze(EditTrackFreezeArgs { .. })
        | EditCommand::TrackLevel(EditTrackLevelArgs { .. })
        | EditCommand::TrackPan(EditTrackPanArgs { .. })
        | EditCommand::ProcessorSetting(EditProcessorSettingArgs { .. })
        | EditCommand::InstrumentRoute(_)
        | EditCommand::ProcessorBypass(EditProcessorBypassArgs { .. })
        | EditCommand::ProcessorMove(EditProcessorMoveArgs { .. }) => {
            unreachable!("shared operation returned above")
        }
        EditCommand::AutomationCreate(EditAutomationCreateArgs {
            lane,
            target,
            value,
            summary,
        }) => {
            let target = target.parse::<ParameterTarget>().map_err(|error| {
                Failure::blocked(
                    "edit.automation_create",
                    "invalid_target",
                    error.to_string(),
                    json!([]),
                )
            })?;
            (
                create_automation_lane(&bundle, lane, &target, value).map_err(|error| {
                    Failure::blocked(
                        "edit.automation_create",
                        "edit_rejected",
                        error.to_string(),
                        json!([]),
                    )
                })?,
                summary,
            )
        }
        EditCommand::AutomationDelete(EditAutomationDeleteArgs { lane, summary }) => (
            delete_automation_lane(&bundle, lane).map_err(|error| {
                Failure::blocked(
                    "edit.automation_delete",
                    "edit_rejected",
                    error.to_string(),
                    json!([]),
                )
            })?,
            summary,
        ),
        EditCommand::AutomationPointCreate(EditAutomationPointCreateArgs {
            lane,
            point,
            time,
            timing,
            value,
            curve,
            summary,
        }) => {
            let time = resolve_edit_time(&bundle, time, timing, "edit.automation_point_create")?;
            let curve = curve.parse::<AutomationInterpolation>().map_err(|error| {
                Failure::blocked(
                    "edit.automation_point_create",
                    "invalid_curve",
                    error.to_string(),
                    json!([]),
                )
            })?;
            (
                create_automation_point(&bundle, lane, point, &time, value, curve).map_err(
                    |error| {
                        Failure::blocked(
                            "edit.automation_point_create",
                            "edit_rejected",
                            error.to_string(),
                            json!([]),
                        )
                    },
                )?,
                summary,
            )
        }
        EditCommand::AutomationPointTime(EditAutomationPointTimeArgs { .. })
        | EditCommand::AutomationPointValue(EditAutomationPointValueArgs { .. })
        | EditCommand::AutomationPointCurve(EditAutomationPointCurveArgs { .. }) => {
            unreachable!("shared operation returned above")
        }
        EditCommand::AutomationPointDelete(EditAutomationPointDeleteArgs {
            lane,
            point,
            summary,
        }) => (
            delete_automation_point(&bundle, lane, point).map_err(|error| {
                Failure::blocked(
                    "edit.automation_point_delete",
                    "edit_rejected",
                    error.to_string(),
                    json!([]),
                )
            })?,
            summary,
        ),
        EditCommand::NotePitch(EditNotePitchArgs { .. })
        | EditCommand::EventTime(EditEventTimeArgs { .. })
        | EditCommand::NoteDuration(EditNoteDurationArgs { .. })
        | EditCommand::EventVelocity(EditEventVelocityArgs { .. })
        | EditCommand::HitVoice(EditHitVoiceArgs { .. }) => {
            unreachable!("shared operation returned above")
        }
        EditCommand::GrooveCreate(EditGrooveCreateArgs { .. })
        | EditCommand::GrooveUpdate(EditGrooveUpdateArgs { .. })
        | EditCommand::GrooveDelete(EditGrooveDeleteArgs { .. })
        | EditCommand::PatternVariationCreate(EditPatternVariationCreateArgs { .. })
        | EditCommand::PatternVariationUpdate(EditPatternVariationUpdateArgs { .. })
        | EditCommand::PatternVariationDelete(EditPatternVariationDeleteArgs { .. })
        | EditCommand::ParameterLockCreate(EditParameterLockCreateArgs { .. })
        | EditCommand::ParameterLockUpdate(EditParameterLockUpdateArgs { .. })
        | EditCommand::ParameterLockDelete(EditParameterLockDeleteArgs { .. })
        | EditCommand::ClipGroove(EditClipGrooveArgs { .. })
        | EditCommand::TimeInsert(EditTimeInsertArgs { .. })
        | EditCommand::TimeDelete(EditTimeDeleteArgs { .. })
        | EditCommand::TimeDuplicate(EditTimeDuplicateArgs { .. })
        | EditCommand::LocatorCreate(EditLocatorCreateArgs { .. })
        | EditCommand::LocatorMove(EditLocatorMoveArgs { .. })
        | EditCommand::LocatorDelete(EditLocatorDeleteArgs { .. })
        | EditCommand::ClipCreate(EditClipCreateArgs { .. })
        | EditCommand::ClipDelete(EditClipDeleteArgs { .. })
        | EditCommand::ClipMove(EditClipMoveArgs { .. })
        | EditCommand::ClipResize(EditClipResizeArgs { .. })
        | EditCommand::ClipDuplicate(EditClipDuplicateArgs { .. })
        | EditCommand::ClipSplit(EditClipSplitArgs { .. })
        | EditCommand::ClipOffset(EditClipOffsetArgs { .. })
        | EditCommand::ClipTranspose(EditClipTransposeArgs { .. })
        | EditCommand::ClipGain(EditClipGainArgs { .. })
        | EditCommand::ClipFade(EditClipFadeArgs { .. })
        | EditCommand::SamplePlace(EditSamplePlaceArgs { .. })
        | EditCommand::SampleSliceMap(EditSampleSliceMapArgs { .. })
        | EditCommand::SampleMove(EditSampleMoveArgs { .. })
        | EditCommand::SampleDuplicate(EditSampleDuplicateArgs { .. })
        | EditCommand::SampleSplit(EditSampleSplitArgs { .. })
        | EditCommand::SampleTrim(EditSampleTrimArgs { .. })
        | EditCommand::SampleSlip(EditSampleSlipArgs { .. })
        | EditCommand::SampleFade(EditSampleFadeArgs { .. })
        | EditCommand::SampleDirection(EditSampleDirectionArgs { .. })
        | EditCommand::SampleLoop(EditSampleLoopArgs { .. })
        | EditCommand::SampleLoopClear(EditSampleLoopClearArgs { .. })
        | EditCommand::SampleGain(EditSampleGainArgs { .. })
        | EditCommand::SamplePan(EditSamplePanArgs { .. }) => {
            unreachable!("multi-replacement edits returned above")
        }
    };
    commit_cli_edit(&bundle, vec![replacement], summary)
}

fn shared_edit_operation(
    command: &EditCommand,
) -> Option<(ProductionViewOperation, &str, &'static str)> {
    let result = match command {
        EditCommand::Target(EditTargetArgs {
            target,
            value,
            summary,
        }) => (
            ProductionViewOperation::SetParameterTarget {
                target: target.clone(),
                value: PhysicalValue::Number(*value),
            },
            summary.as_str(),
            "edit.target",
        ),
        EditCommand::Parameter(EditParameterArgs {
            instrument,
            parameter,
            value,
            summary,
        }) => (
            ProductionViewOperation::SetInstrumentParameter {
                instrument: instrument.clone(),
                parameter: parameter.clone(),
                value: PhysicalValue::Number(*value),
            },
            summary.as_str(),
            "edit.parameter",
        ),
        EditCommand::TrackFreeze(EditTrackFreezeArgs {
            track,
            frozen,
            summary,
        }) => (
            ProductionViewOperation::SetTrackFreeze {
                track: track.clone(),
                frozen: *frozen,
            },
            summary.as_str(),
            "edit.track_freeze",
        ),
        EditCommand::TrackLevel(EditTrackLevelArgs {
            track,
            value,
            summary,
        }) => (
            ProductionViewOperation::SetTrackLevel {
                track: track.clone(),
                value: PhysicalValue::Number(*value),
            },
            summary.as_str(),
            "edit.track_level",
        ),
        EditCommand::TrackPan(EditTrackPanArgs {
            track,
            value,
            summary,
        }) => (
            ProductionViewOperation::SetTrackPan {
                track: track.clone(),
                value: PhysicalValue::Number(*value),
            },
            summary.as_str(),
            "edit.track_pan",
        ),
        EditCommand::ProcessorSetting(EditProcessorSettingArgs {
            processor,
            setting,
            value,
            summary,
        }) => (
            ProductionViewOperation::SetProcessorSetting {
                processor: processor.clone(),
                setting: setting.clone(),
                value: value.clone(),
            },
            summary.as_str(),
            "edit.processor_setting",
        ),
        EditCommand::InstrumentRoute(InstrumentRouteEditCommand::Depth {
            instrument,
            route,
            depth,
            summary,
        }) => (
            ProductionViewOperation::SetInstrumentRouteDepth {
                instrument: instrument.clone(),
                route: route.clone(),
                depth: depth.clone(),
            },
            summary.as_str(),
            "edit.instrument_route_depth",
        ),
        EditCommand::InstrumentRoute(InstrumentRouteEditCommand::Bypass {
            instrument,
            route,
            bypass,
            summary,
        }) => (
            ProductionViewOperation::SetInstrumentRouteBypass {
                instrument: instrument.clone(),
                route: route.clone(),
                bypass: *bypass,
            },
            summary.as_str(),
            "edit.instrument_route_bypass",
        ),
        EditCommand::ProcessorBypass(EditProcessorBypassArgs {
            processor,
            bypass,
            summary,
        }) => (
            ProductionViewOperation::SetProcessorBypass {
                processor: processor.clone(),
                bypass: *bypass,
            },
            summary.as_str(),
            "edit.processor_bypass",
        ),
        EditCommand::ProcessorMove(EditProcessorMoveArgs {
            processor,
            direction,
            summary,
        }) => (
            ProductionViewOperation::MoveProcessor {
                processor: processor.clone(),
                direction: match direction {
                    ProcessorMoveArg::Earlier => MoveDirection::Earlier,
                    ProcessorMoveArg::Later => MoveDirection::Later,
                },
            },
            summary.as_str(),
            "edit.processor_move",
        ),
        EditCommand::AutomationPointTime(EditAutomationPointTimeArgs {
            lane,
            point,
            time,
            timing,
            summary,
        }) => (
            ProductionViewOperation::SetAutomationPointTime {
                lane: lane.clone(),
                point: point.clone(),
                time: time.clone(),
                snap_to: timing.snap.then(|| timing.grid.clone()).flatten(),
            },
            summary.as_str(),
            "edit.automation_point_time",
        ),
        EditCommand::AutomationPointValue(EditAutomationPointValueArgs {
            lane,
            point,
            value,
            summary,
        }) => (
            ProductionViewOperation::SetAutomationPointValue {
                lane: lane.clone(),
                point: point.clone(),
                value: value.clone(),
            },
            summary.as_str(),
            "edit.automation_point_value",
        ),
        EditCommand::AutomationPointCurve(EditAutomationPointCurveArgs {
            lane,
            point,
            curve,
            summary,
        }) => (
            ProductionViewOperation::SetAutomationPointCurve {
                lane: lane.clone(),
                point: point.clone(),
                curve: curve.clone(),
            },
            summary.as_str(),
            "edit.automation_point_curve",
        ),
        EditCommand::NotePitch(EditNotePitchArgs {
            pattern,
            event,
            pitch,
            summary,
        }) => (
            ProductionViewOperation::SetNotePitch {
                pattern: pattern.clone(),
                event: *event,
                pitch: pitch.clone(),
            },
            summary.as_str(),
            "edit.note_pitch",
        ),
        EditCommand::EventTime(EditEventTimeArgs {
            pattern,
            event,
            value,
            timing,
            summary,
        }) => (
            ProductionViewOperation::SetEventTime {
                pattern: pattern.clone(),
                event: *event,
                time: value.clone(),
                snap_to: timing.snap.then(|| timing.grid.clone()).flatten(),
            },
            summary.as_str(),
            "edit.event_time",
        ),
        EditCommand::NoteDuration(EditNoteDurationArgs {
            pattern,
            event,
            value,
            timing,
            summary,
        }) => (
            ProductionViewOperation::SetNoteDuration {
                pattern: pattern.clone(),
                event: *event,
                duration: value.clone(),
                snap_to: timing.snap.then(|| timing.grid.clone()).flatten(),
            },
            summary.as_str(),
            "edit.note_duration",
        ),
        EditCommand::EventVelocity(EditEventVelocityArgs {
            pattern,
            event,
            value,
            summary,
        }) => (
            ProductionViewOperation::SetEventVelocity {
                pattern: pattern.clone(),
                event: *event,
                value: PhysicalValue::Number(*value),
            },
            summary.as_str(),
            "edit.event_velocity",
        ),
        EditCommand::HitVoice(EditHitVoiceArgs {
            pattern,
            event,
            voice,
            summary,
        }) => (
            ProductionViewOperation::SetHitVoice {
                pattern: pattern.clone(),
                event: *event,
                voice: voice.clone(),
            },
            summary.as_str(),
            "edit.hit_voice",
        ),
        EditCommand::SampleTrim(EditSampleTrimArgs {
            pattern,
            id,
            start_frame,
            end_frame,
            summary,
        }) => (
            ProductionViewOperation::TrimSample {
                pattern: pattern.clone(),
                occurrence: id.clone(),
                start_frame: *start_frame,
                end_frame: *end_frame,
            },
            summary.as_str(),
            "edit.sample_trim",
        ),
        EditCommand::SampleFade(EditSampleFadeArgs {
            pattern,
            id,
            fade_in,
            fade_out,
            summary,
        }) => (
            ProductionViewOperation::FadeSample {
                pattern: pattern.clone(),
                occurrence: id.clone(),
                fade_in_frames: *fade_in,
                fade_out_frames: *fade_out,
            },
            summary.as_str(),
            "edit.sample_fade",
        ),
        EditCommand::SampleDirection(EditSampleDirectionArgs {
            pattern,
            id,
            direction,
            summary,
        }) => (
            ProductionViewOperation::SetSampleDirection {
                pattern: pattern.clone(),
                occurrence: id.clone(),
                direction: crate::model::SampleDirection::from(*direction).to_string(),
            },
            summary.as_str(),
            "edit.sample_direction",
        ),
        EditCommand::SampleLoop(EditSampleLoopArgs {
            pattern,
            id,
            start_frame,
            end_frame,
            crossfade,
            summary,
        }) => (
            ProductionViewOperation::SetSampleLoop {
                pattern: pattern.clone(),
                occurrence: id.clone(),
                start_frame: *start_frame,
                end_frame: *end_frame,
                crossfade_frames: *crossfade,
            },
            summary.as_str(),
            "edit.sample_loop",
        ),
        EditCommand::SampleLoopClear(EditSampleLoopClearArgs {
            pattern,
            id,
            summary,
        }) => (
            ProductionViewOperation::ClearSampleLoop {
                pattern: pattern.clone(),
                occurrence: id.clone(),
            },
            summary.as_str(),
            "edit.sample_loop_clear",
        ),
        EditCommand::SampleGain(EditSampleGainArgs {
            pattern,
            id,
            gain_db,
            summary,
        }) => (
            ProductionViewOperation::SetSampleGain {
                pattern: pattern.clone(),
                occurrence: id.clone(),
                value: PhysicalValue::Number(*gain_db),
            },
            summary.as_str(),
            "edit.sample_gain",
        ),
        EditCommand::SamplePan(EditSamplePanArgs {
            pattern,
            id,
            pan,
            summary,
        }) => (
            ProductionViewOperation::SetSamplePan {
                pattern: pattern.clone(),
                occurrence: id.clone(),
                value: PhysicalValue::Number(*pan),
            },
            summary.as_str(),
            "edit.sample_pan",
        ),
        _ => return None,
    };
    Some(result)
}

fn execute_cli_production_view(
    cli: &Cli,
    operation: ProductionViewOperation,
    summary: &str,
    operation_command: &'static str,
) -> Result<Success, Failure> {
    debug_assert!(crate::production_view::is_shared_edit(&operation));
    let outcome = execute_production_view(
        &cli.project,
        ProductionViewRequest {
            expected_revision: None,
            operation,
            provenance: ProductionViewProvenance::human(
                "cli",
                summary,
                "Checked Production View edit",
            ),
        },
    )
    .map_err(|error| production_view_failure(operation_command, error))?;
    Ok(Success {
        command: "edit",
        human: format!(
            "Applied source-backed edit as history entry {}",
            outcome.history_entry.id
        ),
        data: json!({ "history_entry": outcome.history_entry }),
    })
}

fn production_view_failure(command: &'static str, error: ProductionViewError) -> Failure {
    match error {
        ProductionViewError::InvalidBase { .. } => Failure::blocked(
            "edit",
            "invalid_base",
            error.to_string(),
            json!(error.diagnostics()),
        ),
        ProductionViewError::InvalidOperationValue { .. } => {
            let code = match error.value_kind() {
                Some(ProductionViewValueKind::ParameterTarget) => "invalid_target",
                Some(ProductionViewValueKind::AutomationCurve) => "invalid_curve",
                Some(ProductionViewValueKind::Pitch) => "invalid_pitch",
                Some(ProductionViewValueKind::DrumVoice) => "invalid_drum_voice",
                Some(ProductionViewValueKind::SampleDirection) => "invalid_sample_direction",
                Some(ProductionViewValueKind::MusicalTime) => "invalid_time",
                Some(ProductionViewValueKind::TimeGrid) => "invalid_grid",
                Some(ProductionViewValueKind::PhysicalValue) | None => "edit_rejected",
            };
            Failure::blocked(command, code, error.to_string(), json!([]))
        }
        ProductionViewError::Edit(error) => match error {
            error @ (EditError::StaleRevision { .. }
            | EditError::CandidateNotActive { .. }
            | EditError::StaleTarget { .. }
            | EditError::AssetDestinationExists(_)) => {
                Failure::conflict("edit", "edit_conflict", error)
            }
            EditError::InvalidResult(diagnostics) => Failure::blocked(
                "edit",
                "invalid_result",
                "Structured Source Edit produced an invalid Candidate Revision",
                json!(diagnostics),
            ),
            error @ (EditError::Project(_) | EditError::History(_) | EditError::Io { .. }) => {
                Failure::operational("edit", "edit_transaction_failed", error)
            }
            error => Failure::blocked(command, "edit_rejected", error.to_string(), json!([])),
        },
        ProductionViewError::History(error) => publication_failure(error),
        ProductionViewError::Project(error) => Failure::operational("edit", "project_io", error),
    }
}

fn sample_edit_failure(command: &'static str, error: EditError) -> Failure {
    Failure::blocked(command, "edit_rejected", error.to_string(), json!([]))
}

fn resolve_edit_time(
    bundle: &ProjectBundle,
    value: &str,
    timing: &TimeGridArgs,
    command: &'static str,
) -> Result<String, Failure> {
    let project = bundle.project.as_ref().ok_or_else(|| {
        Failure::blocked(
            command,
            "invalid_base",
            "Project model is unavailable",
            json!([]),
        )
    })?;
    let resolved = project
        .song
        .locators
        .iter()
        .find(|locator| locator.id == value)
        .map_or_else(|| value.to_owned(), |locator| locator.at.to_string());
    if timing.free || !timing.snap {
        return Ok(resolved);
    }
    let grid = timing.grid.as_deref().ok_or_else(|| {
        Failure::blocked(
            command,
            "invalid_grid",
            "--snap requires --grid TIME",
            json!([]),
        )
    })?;
    let value = parse_musical_time(&resolved, project.song.meter)
        .map_err(|error| Failure::blocked(command, "invalid_time", error.to_string(), json!([])))?;
    let grid = parse_musical_time(grid, project.song.meter)
        .map_err(|error| Failure::blocked(command, "invalid_grid", error.to_string(), json!([])))?;
    value
        .snap_to_grid(grid)
        .map(|snapped| snapped.to_string())
        .map_err(|error| Failure::blocked(command, "invalid_grid", error.to_string(), json!([])))
}

fn commit_cli_edit(
    bundle: &ProjectBundle,
    replacements: Vec<crate::edit::CheckedReplacement>,
    summary: &str,
) -> Result<Success, Failure> {
    let entry = apply_structured_edit(
        &bundle.root,
        &bundle.revision,
        replacements,
        Publication::new(
            ChangeOrigin::human("cli"),
            summary,
            "Checked Production View edit",
        ),
    )
    .map_err(edit_transaction_failure)?;
    Ok(Success {
        command: "edit",
        human: format!("Applied source-backed edit as history entry {}", entry.id),
        data: json!({ "history_entry": entry }),
    })
}

fn edit_transaction_failure(error: EditError) -> Failure {
    match error {
        error @ (EditError::StaleRevision { .. }
        | EditError::CandidateNotActive { .. }
        | EditError::StaleTarget { .. }
        | EditError::AssetDestinationExists(_)) => {
            Failure::conflict("edit", "edit_conflict", error)
        }
        EditError::InvalidResult(diagnostics) => Failure::blocked(
            "edit",
            "invalid_result",
            "Structured Source Edit produced an invalid Candidate Revision",
            json!(diagnostics),
        ),
        error @ (EditError::Empty
        | EditError::InvalidBase
        | EditError::OverlappingOrInvalidRange(_)
        | EditError::InvalidUtf8Boundary(_)
        | EditError::UnknownSource(_)
        | EditError::UnsafePath(_)
        | EditError::UndeclaredAssetPath(_)
        | EditError::UnknownTarget(_)
        | EditError::WrongTargetKind(_)
        | EditError::InvalidValue(_)
        | EditError::OutOfRange { .. }) => {
            Failure::blocked("edit", "edit_rejected", error.to_string(), json!([]))
        }
        EditError::History(
            error @ (HistoryError::AlreadyActive(_) | HistoryError::StaleCandidate { .. }),
        ) => Failure::conflict("edit", "edit_conflict", error),
        error @ (EditError::Project(_) | EditError::History(_) | EditError::Io { .. }) => {
            Failure::operational("edit", "edit_transaction_failed", error)
        }
    }
}

fn command_mix(cli: &Cli, command: &MixCommand) -> Result<Success, Failure> {
    match command {
        MixCommand::LevelTo(args) => {
            let bundle = load(cli, "mix.level_to")?;
            if bundle.diagnostics.has_errors() {
                return Err(Failure::blocked(
                    "mix.level_to",
                    "invalid_base",
                    "mix level-to requires a valid Project",
                    json!(bundle.diagnostics.as_slice()),
                ));
            }
            let origin = match args.origin {
                OriginArg::Human => ChangeOrigin::human(&args.actor),
                OriginArg::Agent => ChangeOrigin::agent(&args.actor),
                OriginArg::System => ChangeOrigin::system(&args.actor),
            };
            let result = level_to(
                &bundle,
                &LevelToRequest {
                    owner: args.owner.clone(),
                    target_db: args.target,
                    measure: args.measure.into(),
                    dry_run: args.dry_run,
                    origin,
                    summary: args.summary.clone(),
                    explanation: args.explanation.clone(),
                },
            )
            .map_err(|error| level_to_failure(&bundle, error))?;

            let unit = result.measure.unit_label();
            let peak_line = match (
                result.resulting_sample_peak_dbfs,
                result.resulting_true_peak_dbtp,
            ) {
                (Some(sample), Some(true_peak)) => {
                    format!(
                        "Resulting peak: {sample:.2} dBFS sample / {true_peak:.2} dBTP true peak"
                    )
                }
                (Some(sample), None) => format!("Resulting peak: {sample:.2} dBFS sample"),
                (None, Some(true_peak)) => format!("Resulting peak: {true_peak:.2} dBTP true peak"),
                (None, None) => "Resulting peak: digital silence".to_owned(),
            };
            let mut human = if result.changed {
                let entry_id = result
                    .history_entry
                    .as_ref()
                    .map_or("<unknown>", |entry| entry.id.as_str());
                format!(
                    "{}: measured {:.2} {unit} ({}); set level {:.2} dB -> {:.2} dB ({:+.2} dB) as history entry {entry_id}\n{peak_line}",
                    result.owner,
                    result.measured_db,
                    result.measure,
                    result.previous_level_db,
                    result.new_level_db,
                    result.delta_db,
                )
            } else if result.within_tolerance {
                format!(
                    "{}: measured {:.2} {unit} ({}) is already within {:.2} dB of {:.2} {unit}; level unchanged at {:.2} dB\n{peak_line}",
                    result.owner,
                    result.measured_db,
                    result.measure,
                    result.tolerance_db,
                    result.target_db,
                    result.previous_level_db,
                )
            } else {
                format!(
                    "{}: measured {:.2} {unit} ({}); dry-run would set level {:.2} dB -> {:.2} dB ({:+.2} dB)\n{peak_line}",
                    result.owner,
                    result.measured_db,
                    result.measure,
                    result.previous_level_db,
                    result.new_level_db,
                    result.delta_db,
                )
            };
            if result.resulting_would_clip {
                human.push_str("\nwarning: resulting peak reaches or exceeds 0 dBFS / 0 dBTP");
            }
            let data = serde_json::to_value(&result).map_err(|error| {
                Failure::operational("mix.level_to", "serialization_error", error)
            })?;
            Ok(Success {
                command: "mix.level_to",
                human,
                data,
            })
        }
    }
}

fn level_to_failure(bundle: &ProjectBundle, error: LevelToError) -> Failure {
    match error {
        LevelToError::InvalidBase => Failure::blocked(
            "mix.level_to",
            "invalid_base",
            error.to_string(),
            json!(bundle.diagnostics.as_slice()),
        ),
        LevelToError::InvalidTargetValue(_) => Failure::blocked(
            "mix.level_to",
            "invalid_target",
            error.to_string(),
            json!([]),
        ),
        LevelToError::UnknownOwner(_) => Failure::blocked(
            "mix.level_to",
            "unknown_owner",
            error.to_string(),
            json!([]),
        ),
        LevelToError::AutomatedTarget(_) => Failure::blocked(
            "mix.level_to",
            "automated_target",
            error.to_string(),
            json!([]),
        ),
        LevelToError::UnmeasurableSignal { .. } => Failure::blocked(
            "mix.level_to",
            "unmeasurable_signal",
            error.to_string(),
            json!([]),
        ),
        LevelToError::Engine(EngineError::Validation(diagnostics)) => Failure::blocked(
            "mix.level_to",
            "validation_failed",
            "Project validation failed during offline loudness measurement",
            json!(diagnostics),
        ),
        LevelToError::Engine(error) => Failure::operational("mix.level_to", "render_failed", error),
        LevelToError::Edit(error) => match error {
            error @ (EditError::StaleRevision { .. }
            | EditError::CandidateNotActive { .. }
            | EditError::StaleTarget { .. }
            | EditError::AssetDestinationExists(_)) => {
                Failure::conflict("mix.level_to", "edit_conflict", error)
            }
            EditError::OutOfRange { .. } => {
                Failure::blocked("mix.level_to", "out_of_range", error.to_string(), json!([]))
            }
            EditError::InvalidResult(diagnostics) => Failure::blocked(
                "mix.level_to",
                "invalid_result",
                "Structured Source Edit produced an invalid Candidate Revision",
                json!(diagnostics),
            ),
            EditError::History(
                error @ (HistoryError::AlreadyActive(_) | HistoryError::StaleCandidate { .. }),
            ) => Failure::conflict("mix.level_to", "edit_conflict", error),
            EditError::History(error @ HistoryError::InvalidProvenance(_)) => Failure::blocked(
                "mix.level_to",
                "edit_rejected",
                error.to_string(),
                json!([]),
            ),
            error @ (EditError::Project(_) | EditError::History(_) | EditError::Io { .. }) => {
                Failure::operational("mix.level_to", "edit_transaction_failed", error)
            }
            error => Failure::blocked(
                "mix.level_to",
                "edit_rejected",
                error.to_string(),
                json!([]),
            ),
        },
        LevelToError::Io(error) => Failure::operational("mix.level_to", "io_error", error),
    }
}

fn command_asset(cli: &Cli, command: &AssetCommand) -> Result<Success, Failure> {
    match command {
        AssetCommand::Import {
            source,
            id,
            name,
            summary,
        } => {
            let bundle = load(cli, "asset.import")?;
            if bundle.diagnostics.has_errors() {
                return Err(Failure::blocked(
                    "asset.import",
                    "invalid_base",
                    "media import requires a valid Active Candidate",
                    json!(bundle.diagnostics.as_slice()),
                ));
            }
            let entry = import_media_asset(
                &bundle.root,
                &bundle.revision,
                source,
                id,
                name.as_deref().unwrap_or(id),
                Publication::new(
                    ChangeOrigin::human("cli"),
                    summary,
                    "Copied external WAV into portable Project media",
                ),
            )
            .map_err(|error| {
                let mut failure = edit_transaction_failure(error);
                failure.command = "asset.import";
                failure
            })?;
            Ok(Success {
                command: "asset.import",
                human: format!("Imported media asset {id} as history entry {}", entry.id),
                data: json!({ "asset_id": id, "history_entry": entry }),
            })
        }
        AssetCommand::ImportWavetable {
            source,
            id,
            name,
            frame_length,
            frames,
            normalization,
            morph,
            summary,
        } => {
            let bundle = load(cli, "asset.import-wavetable")?;
            if bundle.diagnostics.has_errors() {
                return Err(Failure::blocked(
                    "asset.import-wavetable",
                    "invalid_base",
                    "wavetable import requires a valid source-v2 Active Candidate",
                    json!(bundle.diagnostics.as_slice()),
                ));
            }
            let options = WavetableImportOptions {
                frame_length: *frame_length,
                frames: *frames,
                normalization: (*normalization).into(),
                morph: (*morph).into(),
            };
            let entry = import_wavetable_asset(
                &bundle.root,
                &bundle.revision,
                source,
                id,
                name.as_deref().unwrap_or(id),
                options,
                Publication::new(
                    ChangeOrigin::human("cli"),
                    summary,
                    "Copied an exact mono WAV and authored its complete bounded table interpretation",
                ),
            )
            .map_err(|error| {
                let mut failure = edit_transaction_failure(error);
                failure.command = "asset.import-wavetable";
                failure
            })?;
            Ok(Success {
                command: "asset.import-wavetable",
                human: format!(
                    "Imported wavetable {id} ({} × {} samples) as history entry {}",
                    options.frames, options.frame_length, entry.id
                ),
                data: json!({
                    "asset_id": id,
                    "frame_length": options.frame_length,
                    "frames": options.frames,
                    "normalization": options.normalization,
                    "morph": options.morph,
                    "history_entry": entry,
                }),
            })
        }
        AssetCommand::Bounce {
            source,
            from,
            to,
            tail_seconds,
            id,
            name,
            origin,
            actor,
            summary,
            explanation,
        } => {
            if !tail_seconds.is_finite() || *tail_seconds < 0.0 {
                return Err(Failure::blocked(
                    "asset.bounce",
                    "invalid_tail",
                    "--tail-seconds must be finite and non-negative",
                    json!([]),
                ));
            }
            let candidate = load(cli, "asset.bounce")?;
            let store = HistoryStore::open(&candidate.root)
                .map_err(|error| Failure::operational("asset.bounce", "history_error", error))?;
            let active = store
                .active_bundle()
                .map_err(|error| Failure::operational("asset.bounce", "history_error", error))?
                .ok_or_else(|| {
                    Failure::blocked(
                        "asset.bounce",
                        "no_active_revision",
                        "Project has no Active Revision; publish a valid Candidate first",
                        json!([]),
                    )
                })?;
            drop(store);
            if candidate.revision != active.revision {
                return Err(Failure::conflict(
                    "asset.bounce",
                    "candidate_not_active",
                    "bounce publication requires the current Candidate to equal the exact Active Revision",
                ));
            }
            let project = active.publishable().ok_or_else(|| {
                Failure::blocked(
                    "asset.bounce",
                    "invalid_active_revision",
                    "Active Revision is invalid",
                    json!([]),
                )
            })?;
            let resolve_frame = |value: &str| {
                let time = project
                    .song
                    .locators
                    .iter()
                    .find(|locator| locator.id == value)
                    .map(|locator| Ok(locator.at))
                    .unwrap_or_else(|| parse_musical_time(value, project.song.meter))
                    .map_err(|error| {
                        Failure::blocked(
                            "asset.bounce",
                            "invalid_range",
                            error.to_string(),
                            json!([]),
                        )
                    })?;
                time.to_frames(project.song.tempo_bpm, project.sample_rate)
                    .map_err(|error| {
                        Failure::blocked(
                            "asset.bounce",
                            "invalid_range",
                            error.to_string(),
                            json!([]),
                        )
                    })
            };
            let start_frame = resolve_frame(from)?;
            let end_frame = resolve_frame(to)?;
            let source = if source == "master" {
                BounceSource::Master
            } else {
                let (owner, tap) = source.rsplit_once(':').ok_or_else(|| {
                    Failure::blocked(
                        "asset.bounce",
                        "invalid_source",
                        "bounce source must be `master` or `OWNER:TAP`",
                        json!([]),
                    )
                })?;
                BounceSource::Channel {
                    owner: owner.parse::<ChannelRef>().map_err(|error| {
                        Failure::blocked(
                            "asset.bounce",
                            "invalid_source",
                            error.to_string(),
                            json!([]),
                        )
                    })?,
                    tap: tap.parse::<TapPoint>().map_err(|error| {
                        Failure::blocked(
                            "asset.bounce",
                            "invalid_source",
                            error.to_string(),
                            json!([]),
                        )
                    })?,
                }
            };
            let tail_frames = (*tail_seconds * f64::from(project.sample_rate)).round();
            if tail_frames > u64::MAX as f64 {
                return Err(Failure::blocked(
                    "asset.bounce",
                    "invalid_tail",
                    "bounce tail is too long",
                    json!([]),
                ));
            }
            let request = BounceRequest {
                active_revision: active.revision.clone(),
                source,
                start_frame,
                end_frame,
                tail: if tail_frames == 0.0 {
                    BounceTailPolicy::None
                } else {
                    BounceTailPolicy::Frames(tail_frames as u64)
                },
                format: BounceFormatPolicy::StereoFloat32Wav,
                asset_id: id.clone(),
                asset_name: name.clone().unwrap_or_else(|| id.clone()),
            };
            let artifact = bounce_revision(&active, &request).map_err(|error| {
                Failure::blocked(
                    "asset.bounce",
                    "bounce_rejected",
                    error.to_string(),
                    json!([]),
                )
            })?;
            let origin = match origin {
                OriginArg::Human => ChangeOrigin::human(actor),
                OriginArg::Agent => ChangeOrigin::agent(actor),
                OriginArg::System => ChangeOrigin::system(actor),
            };
            let entry = publish_bounce_asset(
                &candidate.root,
                &candidate.revision,
                &artifact,
                Publication::new(origin, summary, explanation),
            )
            .map_err(|error| {
                let mut failure = edit_transaction_failure(error);
                failure.command = "asset.bounce";
                failure
            })?;
            Ok(Success {
                command: "asset.bounce",
                human: format!(
                    "Bounced {} frames to {} as history entry {}\nWAV SHA-256: {}",
                    artifact.frame_count(),
                    artifact.path().display(),
                    entry.id,
                    artifact.sha256()
                ),
                data: json!({
                    "asset_id": id,
                    "path": artifact.path(),
                    "sha256": artifact.sha256(),
                    "sample_rate": artifact.sample_rate(),
                    "frame_count": artifact.frame_count(),
                    "provenance": artifact.provenance(),
                    "history_entry": entry,
                }),
            })
        }
        AssetCommand::Prepare {
            source,
            from_frame,
            to_frame,
            output_frames,
            pitch_semitones,
            formants,
            quality,
            id,
            name,
            origin,
            actor,
            summary,
            explanation,
        } => {
            let candidate = load(cli, "asset.prepare")?;
            let store = HistoryStore::open(&candidate.root)
                .map_err(|error| Failure::operational("asset.prepare", "history_error", error))?;
            let active = store
                .active_bundle()
                .map_err(|error| Failure::operational("asset.prepare", "history_error", error))?
                .ok_or_else(|| {
                    Failure::blocked(
                        "asset.prepare",
                        "no_active_revision",
                        "Project has no Active Revision; publish a valid Candidate first",
                        json!([]),
                    )
                })?;
            drop(store);
            if candidate.revision != active.revision {
                return Err(Failure::conflict(
                    "asset.prepare",
                    "candidate_not_active",
                    "sample preparation requires the current Candidate to equal the exact Active Revision",
                ));
            }
            let request = SampleTransformRequest {
                active_revision: active.revision.clone(),
                source_asset: source.clone(),
                source_start_frame: *from_frame,
                source_end_frame: *to_frame,
                output_frames: *output_frames,
                pitch_semitones: *pitch_semitones,
                formants: (*formants).into(),
                quality: (*quality).into(),
                format: SampleTransformFormatPolicy::StereoFloat32Wav,
                asset_id: id.clone(),
                asset_name: name.clone().unwrap_or_else(|| id.clone()),
            };
            let artifact = transform_sample_revision(&active, &request).map_err(|error| {
                Failure::blocked(
                    "asset.prepare",
                    "transform_rejected",
                    error.to_string(),
                    json!([]),
                )
            })?;
            let origin = match origin {
                OriginArg::Human => ChangeOrigin::human(actor),
                OriginArg::Agent => ChangeOrigin::agent(actor),
                OriginArg::System => ChangeOrigin::system(actor),
            };
            let entry = publish_sample_transform_asset(
                &candidate.root,
                &candidate.revision,
                &artifact,
                Publication::new(origin, summary, explanation),
            )
            .map_err(|error| {
                let mut failure = edit_transaction_failure(error);
                failure.command = "asset.prepare";
                failure
            })?;
            Ok(Success {
                command: "asset.prepare",
                human: format!(
                    "Prepared {} frames to {} as history entry {}\nWAV SHA-256: {}",
                    artifact.frame_count(),
                    artifact.path().display(),
                    entry.id,
                    artifact.sha256()
                ),
                data: json!({
                    "asset_id": id,
                    "path": artifact.path(),
                    "sha256": artifact.sha256(),
                    "sample_rate": artifact.sample_rate(),
                    "frame_count": artifact.frame_count(),
                    "provenance": artifact.provenance(),
                    "history_entry": entry,
                }),
            })
        }
        AssetCommand::Collect { summary } => {
            let bundle = load(cli, "asset.collect")?;
            if bundle.diagnostics.has_errors() {
                return Err(Failure::blocked(
                    "asset.collect",
                    "invalid_base",
                    "media collection requires a valid Active Candidate",
                    json!(bundle.diagnostics.as_slice()),
                ));
            }
            let entry = collect_media_assets(
                &bundle.root,
                &bundle.revision,
                Publication::new(
                    ChangeOrigin::human("cli"),
                    summary,
                    "Collected exact WAV bytes into canonical portable paths",
                ),
            )
            .map_err(|error| {
                let mut failure = edit_transaction_failure(error);
                failure.command = "asset.collect";
                failure
            })?;
            Ok(Success {
                command: "asset.collect",
                human: format!("Collected portable media as history entry {}", entry.id),
                data: json!({ "history_entry": entry }),
            })
        }
        AssetCommand::List => {
            let bundle = load(cli, "asset.list")?;
            let assets = portable_asset_data(&bundle);
            Ok(Success {
                command: "asset.list",
                human: format!("{} portable media asset(s)", assets.len()),
                data: json!({
                    "revision": bundle.revision,
                    "assets": assets,
                    "diagnostics": bundle.diagnostics.as_slice(),
                }),
            })
        }
    }
}

fn portable_asset_data(bundle: &ProjectBundle) -> Vec<Value> {
    bundle
        .assets
        .iter()
        .map(|asset| {
            let metadata = asset.metadata();
            let declaration = bundle
                .project
                .as_ref()
                .and_then(|project| project.assets.iter().find(|item| item.id == asset.id()));
            json!({
                "id": asset.id(),
                "name": asset.name(),
                "path": asset.path(),
                "sha256": asset.sha256(),
                "byte_len": asset.byte_len(),
                "channels": metadata.channels,
                "sample_rate": metadata.sample_rate,
                "frames": metadata.frames,
                "sample_format": format!("{:?}", metadata.sample_format).to_lowercase(),
                "bits_per_sample": metadata.bits_per_sample,
                "usages": declaration.map(|item| &item.usages),
                "wavetable": declaration.and_then(|item| item.wavetable.as_ref()),
                "generated": declaration.and_then(|item| item.generated.as_ref()),
            })
        })
        .collect()
}

fn command_module(cli: &Cli, command: &ModuleCommand) -> Result<Success, Failure> {
    match command {
        ModuleCommand::List { search, tags } => {
            let library = instrument_library_dir()
                .map_err(|error| Failure::operational("module.list", "library_error", error))?;
            fs::create_dir_all(&library)
                .map_err(|error| Failure::operational("module.list", "io_error", error))?;
            let mut paths = fs::read_dir(&library)
                .map_err(|error| Failure::operational("module.list", "io_error", error))?
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let path = entry.path();
                    (path
                        .extension()
                        .is_some_and(|extension| extension == "crump"))
                    .then_some(path)
                })
                .collect::<Vec<_>>();
            paths.sort();
            let mut modules = Vec::with_capacity(paths.len());
            for path in paths {
                let name = path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .unwrap_or("invalid-name");
                let bytes = read_module_file(&path, "module.list")?;
                let source = String::from_utf8_lossy(&bytes);
                let entry = catalog_entry(name, &path, &source);
                if catalog_matches(&entry, search.as_deref(), tags) {
                    modules.push(entry);
                }
            }
            let human = if modules.is_empty() {
                "No matching personal Instrument Modules".to_owned()
            } else {
                modules
                    .iter()
                    .map(|module| {
                        let tags = if module.tags.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", module.tags.join(", "))
                        };
                        format!(
                            "{}{}{}",
                            module.name,
                            tags,
                            if module.valid { "" } else { " (invalid)" }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok(Success {
                command: "module.list",
                human,
                data: json!({
                    "library": library,
                    "search": search,
                    "required_tags": tags,
                    "modules": modules,
                }),
            })
        }
        ModuleCommand::Inspect { name } => {
            let path = library_module_path(name, "module.inspect")?;
            let bytes = read_module_file(&path, "module.inspect")?;
            let source = std::str::from_utf8(&bytes).map_err(|error| {
                Failure::blocked(
                    "module.inspect",
                    "invalid_utf8",
                    error.to_string(),
                    json!([]),
                )
            })?;
            let module = validate_module_source(&path, source).map_err(|diagnostics| {
                Failure::blocked(
                    "module.inspect",
                    "invalid_module",
                    "Instrument Module is invalid",
                    json!(diagnostics.as_slice()),
                )
            })?;
            Ok(Success {
                command: "module.inspect",
                human: format!(
                    "{}: {} ({})\nTags: {}\nDependencies: {}",
                    name,
                    module.instrument.name,
                    module.instrument.id,
                    if module.instrument.presentation.tags.is_empty() {
                        "none".to_owned()
                    } else {
                        module.instrument.presentation.tags.join(", ")
                    },
                    module.dependencies.len()
                ),
                data: json!({
                    "name": name,
                    "path": path,
                    "import": format!("library:{name}"),
                    "source_version": module.source_version,
                    "instruments": [module.instrument],
                    "dependencies": module.dependencies,
                    "diagnostics": [],
                }),
            })
        }
        ModuleCommand::Install {
            source,
            name,
            replace,
        } => {
            let bytes = read_module_file(source, "module.install")?;
            let text = std::str::from_utf8(&bytes).map_err(|error| {
                Failure::blocked(
                    "module.install",
                    "invalid_utf8",
                    error.to_string(),
                    json!([]),
                )
            })?;
            let module = validate_module_source(source, text).map_err(|diagnostics| {
                Failure::blocked(
                    "module.install",
                    "invalid_module",
                    "Instrument Module is invalid and was not installed",
                    json!(diagnostics.as_slice()),
                )
            })?;
            let fallback = source
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("instrument");
            let name = name.as_deref().unwrap_or(fallback);
            let path = library_module_path(name, "module.install")?;
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| Failure::operational("module.install", "io_error", error))?;
            }
            write_atomic_file(&path, &bytes, *replace)
                .map_err(|error| module_write_failure("module.install", error))?;
            Ok(Success {
                command: "module.install",
                human: format!(
                    "Installed {}\nAdd: import \"library:{}\"",
                    path.display(),
                    name
                ),
                data: json!({
                    "name": name,
                    "path": path,
                    "import": format!("library:{name}"),
                    "source_version": module.source_version,
                    "instrument_id": module.instrument.id,
                    "tags": module.instrument.presentation.tags,
                    "dependencies": module.dependencies,
                }),
            })
        }
        ModuleCommand::Export {
            instrument,
            name,
            replace,
        } => {
            let bundle = load(cli, "module.export")?;
            if bundle.diagnostics.has_errors() {
                return Err(Failure::blocked(
                    "module.export",
                    "invalid_candidate",
                    "Instrument export requires a valid Candidate",
                    json!(bundle.diagnostics.as_slice()),
                ));
            }
            let authored = bundle
                .project
                .as_ref()
                .and_then(|project| {
                    project
                        .song
                        .instruments
                        .iter()
                        .find(|item| item.id == *instrument)
                })
                .ok_or_else(|| {
                    Failure::blocked(
                        "module.export",
                        "unknown_instrument",
                        format!("unknown Instrument `{instrument}`"),
                        json!([]),
                    )
                })?;
            let source = bundle.sources.get(&authored.location.file).ok_or_else(|| {
                Failure::operational(
                    "module.export",
                    "missing_source",
                    format!("source {} is unavailable", authored.location.file.display()),
                )
            })?;
            let declaration = source
                .get(authored.location.start..authored.location.end)
                .ok_or_else(|| {
                    Failure::operational(
                        "module.export",
                        "invalid_source_range",
                        "Instrument source range is invalid",
                    )
                })?;
            let source_version = bundle
                .project
                .as_ref()
                .map_or(1, |project| project.source_version);
            let mut module_source = format!("crump-module {source_version}\n{declaration}\n");
            // Carry only the exact numerical bodies used by this Instrument. A library
            // Module is self-contained even when its Project kept data in separate imports.
            let authored = bundle.project.as_ref().expect("validated Project");
            let selected = authored
                .song
                .instruments
                .iter()
                .find(|i| i.id == *instrument)
                .expect("selected Instrument");
            let ids: std::collections::BTreeSet<_> = selected
                .graph
                .iter()
                .chain(selected.shared_graph.iter())
                .flat_map(|g| &g.nodes)
                .filter(|n| n.kind == crate::model::NodeKind::ModalBank)
                .filter_map(|n| match n.setting("profile") {
                    Some(crate::model::SettingValue::Text(id)) => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            for profile in authored
                .acoustic_profiles
                .iter()
                .filter(|p| ids.contains(p.id.as_str()))
            {
                module_source.push_str(&format!(
                    "profile {} {{\n  root {}hz\n",
                    profile.id, profile.body.root_hz
                ));
                for (i, m) in profile.body.modes.iter().enumerate() {
                    module_source.push_str(&format!("  mode m{i} frequency {}hz decay {}s gain {} after_decay {}s after_gain {}\n",m.frequency_hz,m.decay_seconds,m.gain,m.after_decay_seconds,m.after_gain));
                }
                module_source.push_str("}\n");
            }
            let module = validate_module_source(Path::new("export.crump"), &module_source)
                .map_err(|diagnostics| {
                    Failure::blocked(
                        "module.export",
                        "export_invalid",
                        "extracted Instrument did not form a valid module",
                        json!(diagnostics.as_slice()),
                    )
                })?;
            let name = name.as_deref().unwrap_or(instrument);
            let path = library_module_path(name, "module.export")?;
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| Failure::operational("module.export", "io_error", error))?;
            }
            write_atomic_file(&path, module_source.as_bytes(), *replace)
                .map_err(|error| module_write_failure("module.export", error))?;
            Ok(Success {
                command: "module.export",
                human: format!(
                    "Exported {}\nAdd: import \"library:{}\"",
                    path.display(),
                    name
                ),
                data: json!({
                    "name": name,
                    "path": path,
                    "import": format!("library:{name}"),
                    "source_version": module.source_version,
                    "instrument_id": module.instrument.id,
                    "tags": module.instrument.presentation.tags,
                    "dependencies": module.dependencies,
                }),
            })
        }
        ModuleCommand::Preview {
            name,
            output,
            replace,
        } => {
            let path = library_module_path(name, "module.preview")?;
            let bytes = read_module_file(&path, "module.preview")?;
            let source = std::str::from_utf8(&bytes).map_err(|error| {
                Failure::blocked(
                    "module.preview",
                    "invalid_utf8",
                    error.to_string(),
                    json!([]),
                )
            })?;
            let module = validate_module_source(&path, source).map_err(|diagnostics| {
                Failure::blocked(
                    "module.preview",
                    "invalid_module",
                    "Instrument Module is invalid",
                    json!(diagnostics.as_slice()),
                )
            })?;
            validate_module_preview_output(&cli.project, output)?;
            let (sample_rate, frames) = if module.dependencies.is_empty() {
                render_module_preview(&module, &[], &crate::media::AssetInventory::default())
            } else {
                let bundle = load(cli, "module.preview")?;
                if bundle.diagnostics.has_errors() {
                    return Err(Failure::blocked(
                        "module.preview",
                        "invalid_candidate",
                        "asset-backed Module preview requires a valid current Project",
                        json!(bundle.diagnostics.as_slice()),
                    ));
                }
                let assets = &bundle.project.as_ref().expect("valid Project").assets;
                render_module_preview(&module, assets, &bundle.assets)
            }
            .map_err(|error| {
                Failure::blocked("module.preview", "preview_compile_failed", error, json!([]))
            })?;
            let wav = encode_float_wav(&frames, sample_rate).map_err(|error| {
                Failure::operational("module.preview", "preview_encode_failed", error)
            })?;
            if let Some(parent) = output.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)
                    .map_err(|error| Failure::operational("module.preview", "io_error", error))?;
            }
            write_atomic_file(output, &wav, *replace)
                .map_err(|error| module_write_failure("module.preview", error))?;
            Ok(Success {
                command: "module.preview",
                human: format!("Rendered Module preview to {}", output.display()),
                data: json!({
                    "name": name,
                    "output": output,
                    "sample_rate": sample_rate,
                    "frames": frames.len(),
                    "format": "stereo_f32_wav",
                    "tags": module.instrument.presentation.tags,
                    "preview": module.instrument.presentation.preview,
                    "dependencies": module.dependencies,
                }),
            })
        }
        ModuleCommand::Copy {
            name,
            local_name,
            replace,
        } => {
            let source_path = library_module_path(name, "module.copy")?;
            let bytes = read_module_file(&source_path, "module.copy")?;
            let source = std::str::from_utf8(&bytes).map_err(|error| {
                Failure::blocked("module.copy", "invalid_utf8", error.to_string(), json!([]))
            })?;
            let module = validate_module_source(&source_path, source).map_err(|diagnostics| {
                Failure::blocked(
                    "module.copy",
                    "invalid_module",
                    "Instrument Module is invalid",
                    json!(diagnostics.as_slice()),
                )
            })?;
            let bundle = load(cli, "module.copy")?;
            if bundle.diagnostics.has_errors() {
                return Err(Failure::blocked(
                    "module.copy",
                    "invalid_candidate",
                    "Module copy requires a valid Candidate Project",
                    json!(bundle.diagnostics.as_slice()),
                ));
            }
            let local_name = local_name.as_deref().unwrap_or(name);
            if !valid_module_name(local_name) {
                return Err(Failure::blocked(
                    "module.copy",
                    "invalid_module_name",
                    "module name must use only ASCII letters, digits, `_`, or `-`",
                    json!([]),
                ));
            }
            let directory =
                secure_project_module_directory(&bundle.root, "instruments", "module.copy")?;
            let destination = directory.join(format!("{local_name}.crump"));
            write_atomic_file(&destination, &bytes, *replace)
                .map_err(|error| module_write_failure("module.copy", error))?;
            Ok(Success {
                command: "module.copy",
                human: format!(
                    "Copied {}\nAdd: import \"instruments/{}.crump\"",
                    destination.display(),
                    local_name
                ),
                data: json!({
                    "name": name,
                    "local_name": local_name,
                    "path": destination,
                    "import": format!("instruments/{local_name}.crump"),
                    "instrument_id": module.instrument.id,
                    "dependencies": module.dependencies,
                }),
            })
        }
        ModuleCommand::Collect => {
            let bundle = load(cli, "module.collect")?;
            if bundle.diagnostics.has_errors() {
                return Err(Failure::blocked(
                    "module.collect",
                    "invalid_candidate",
                    "Module collection requires a valid Candidate Project",
                    json!(bundle.diagnostics.as_slice()),
                ));
            }
            let imports = bundle
                .project
                .as_ref()
                .expect("valid Project")
                .imports
                .iter()
                .filter_map(|path| {
                    let relative = path.strip_prefix("library").ok()?;
                    (relative.components().count() == 1
                        && relative
                            .extension()
                            .is_some_and(|extension| extension == "crump"))
                    .then(|| {
                        relative
                            .file_stem()
                            .and_then(|name| name.to_str())
                            .map(str::to_owned)
                    })
                    .flatten()
                })
                .collect::<BTreeSet<_>>();
            let directory =
                secure_project_module_directory(&bundle.root, "library", "module.collect")?;
            let mut collected = Vec::new();
            let mut existing = Vec::new();
            for name in imports {
                if !valid_module_name(&name) {
                    return Err(Failure::blocked(
                        "module.collect",
                        "invalid_module_name",
                        format!("invalid library Module name `{name}`"),
                        json!([]),
                    ));
                }
                let display_path = PathBuf::from("library").join(format!("{name}.crump"));
                let source = bundle.sources.get(&display_path).ok_or_else(|| {
                    Failure::operational(
                        "module.collect",
                        "missing_source",
                        format!(
                            "resolved Module source {} is unavailable",
                            display_path.display()
                        ),
                    )
                })?;
                let destination = directory.join(format!("{name}.crump"));
                if destination.is_file() {
                    if fs::read(&destination).map_err(|error| {
                        Failure::operational("module.collect", "io_error", error)
                    })? != source.as_bytes()
                    {
                        return Err(Failure::conflict(
                            "module.collect",
                            "module_exists",
                            format!("{} contains different bytes", destination.display()),
                        ));
                    }
                    existing.push(display_path);
                } else {
                    write_atomic_file(&destination, source.as_bytes(), false)
                        .map_err(|error| module_write_failure("module.collect", error))?;
                    collected.push(display_path);
                }
            }
            Ok(Success {
                command: "module.collect",
                human: format!(
                    "Collected {} Module(s); {} already local",
                    collected.len(),
                    existing.len()
                ),
                data: json!({
                    "revision": bundle.revision,
                    "collected": collected,
                    "existing": existing,
                    "asset_collection": "run `crump asset collect` separately for declared media",
                }),
            })
        }
    }
}

fn command_doctor(cli: &Cli) -> Result<Success, Failure> {
    let pipewire = std::process::Command::new("pw-cli")
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
    let (project, project_error) = match load_project(&cli.project) {
        Ok(bundle) => (Some(bundle), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let compatible_platform = std::env::consts::OS == "linux" && std::env::consts::ARCH == "x86_64";
    let os_release = host_os_release_identity();
    let reference_environment =
        compatible_platform && os_release.as_deref() == Some("ubuntu/26.04");
    let pipewire_compiled = cfg!(feature = "pipewire");
    let project_valid = project
        .as_ref()
        .is_some_and(|bundle| !bundle.diagnostics.has_errors());
    let ready = reference_environment
        && pipewire_compiled
        && pipewire.is_some()
        && project.as_ref().is_none_or(|_| project_valid);
    Ok(Success {
        command: "doctor",
        human: format!(
            "Platform: {}-{} ({})\nOS release: {}\nPipeWire: {} (compiled support: {})\nProject: {}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            if reference_environment {
                "first-release reference"
            } else if compatible_platform {
                "compatible, not reference-certified"
            } else {
                "unsupported"
            },
            os_release.as_deref().unwrap_or("unknown"),
            pipewire.as_deref().unwrap_or("pw-cli not detected"),
            pipewire_compiled,
            project.as_ref().map_or("not loaded", |_| if project_valid {
                "valid"
            } else {
                "invalid"
            })
        ),
        data: json!({
            "ready": ready,
            "platform": {
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "os_release": os_release,
                "compatible": compatible_platform,
                "reference_environment": reference_environment,
                "supported": reference_environment,
            },
            "pipewire": {
                "available": pipewire.is_some(),
                "cli_available": pipewire.is_some(),
                "compiled_support": pipewire_compiled,
                "version": pipewire,
            },
            "project": project.as_ref().map(|bundle| json!({
                "root": bundle.root,
                "revision": bundle.revision,
                "valid": !bundle.diagnostics.has_errors(),
                "diagnostics": bundle.diagnostics.as_slice(),
            })),
            "project_error": project_error,
        }),
    })
}

fn host_os_release_identity() -> Option<String> {
    let source = fs::read_to_string("/etc/os-release").ok()?;
    let value = |key: &str| {
        source.lines().find_map(|line| {
            let (name, value) = line.split_once('=')?;
            (name == key).then(|| value.trim().trim_matches('"').to_owned())
        })
    };
    let id = value("ID")?;
    let version = value("VERSION_ID")
        .or_else(|| value("BUILD_ID"))
        .unwrap_or_default();
    Some(format!("{id}/{version}"))
}

fn load(cli: &Cli, command: &'static str) -> Result<ProjectBundle, Failure> {
    load_project(&cli.project).map_err(|error| Failure::operational(command, "project_io", error))
}

fn active_identity(
    bundle: &ProjectBundle,
    command: &'static str,
) -> Result<(Option<String>, Option<crate::project::RevisionId>), Failure> {
    let store = HistoryStore::open(&bundle.root)
        .map_err(|error| Failure::operational(command, "history_error", error))?;
    let state = store
        .active_state()
        .map_err(|error| Failure::operational(command, "history_error", error))?;
    Ok(state.map_or((None, None), |state| {
        (Some(state.active_entry), Some(state.active_revision))
    }))
}

fn valid_module_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

fn library_module_path(name: &str, command: &'static str) -> Result<PathBuf, Failure> {
    if !valid_module_name(name) {
        return Err(Failure::blocked(
            command,
            "invalid_module_name",
            "module name must use only ASCII letters, digits, `_`, or `-`",
            json!([]),
        ));
    }
    instrument_library_dir()
        .map(|directory| directory.join(format!("{name}.crump")))
        .map_err(|error| Failure::operational(command, "library_error", error))
}

fn secure_project_module_directory(
    root: &Path,
    name: &str,
    command: &'static str,
) -> Result<PathBuf, Failure> {
    let root = fs::canonicalize(root)
        .map_err(|error| Failure::operational(command, "project_io", error))?;
    let directory = root.join(name);
    if let Ok(metadata) = fs::symlink_metadata(&directory)
        && metadata.file_type().is_symlink()
    {
        return Err(Failure::blocked(
            command,
            "unsafe_module_directory",
            format!("{} must not be a symbolic link", directory.display()),
            json!([]),
        ));
    }
    fs::create_dir_all(&directory)
        .map_err(|error| Failure::operational(command, "io_error", error))?;
    let canonical = fs::canonicalize(&directory)
        .map_err(|error| Failure::operational(command, "io_error", error))?;
    if !canonical.starts_with(&root) {
        return Err(Failure::blocked(
            command,
            "unsafe_module_directory",
            format!("{} escapes the Project root", directory.display()),
            json!([]),
        ));
    }
    Ok(canonical)
}

fn validate_module_preview_output(project_root: &Path, output: &Path) -> Result<(), Failure> {
    if output
        .extension()
        .is_none_or(|extension| extension != "wav")
        || output
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(Failure::blocked(
            "module.preview",
            "invalid_preview_output",
            "Module preview output must be a normalized `.wav` path",
            json!([]),
        ));
    }
    let project_root = fs::canonicalize(project_root).ok();
    // Resolve through the nearest existing ancestor: an output whose parent does not exist yet
    // (the preview creates it) must still be checked against History and declared media.
    let output_parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .and_then(|parent| {
            parent.ancestors().find_map(|ancestor| {
                let existing = if ancestor.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    ancestor
                };
                let resolved = fs::canonicalize(existing).ok()?;
                let rest = parent.strip_prefix(ancestor).ok()?;
                Some(resolved.join(rest))
            })
        });
    if project_root.as_ref().is_some_and(|root| {
        output_parent.as_ref().is_some_and(|parent| {
            let storage = crate::history::history_directory(root);
            let storage = fs::canonicalize(&storage).unwrap_or(storage);
            parent.starts_with(root.join(".crump"))
                || parent.starts_with(root.join("media"))
                || parent.starts_with(storage)
        }) || output == root.join(crate::project::PROJECT_FILE)
    }) {
        return Err(Failure::blocked(
            "module.preview",
            "protected_preview_output",
            "Module preview cannot replace Project source, History, or declared-media locations",
            json!([]),
        ));
    }
    Ok(())
}

pub(super) fn serialize_response(response: &Value) -> String {
    match serde_json::to_string(response) {
        Ok(response) => response,
        Err(_) => "{\"schema_version\":1,\"ok\":false,\"command\":\"cli\",\"error\":{\"code\":\"serialization_failed\",\"message\":\"could not serialize CLI response\",\"diagnostics\":[]}}"
        .to_owned(),
    }
}

pub(super) fn emit_success(cli: &Cli, success: Success) {
    if cli.json {
        println!(
            "{}",
            serialize_response(&json!({
                "schema_version": COMMAND_SCHEMA,
                "ok": true,
                "command": success.command,
                "data": success.data,
            }))
        );
    } else {
        println!("{}", success.human);
    }
}

pub(super) fn emit_failure(cli: &Cli, failure: &Failure) {
    if cli.json {
        println!(
            "{}",
            serialize_response(&json!({
                "schema_version": COMMAND_SCHEMA,
                "ok": false,
                "command": failure.command,
                "error": {
                    "code": failure.code,
                    "message": failure.message,
                    "diagnostics": failure.diagnostics,
                },
            }))
        );
    } else {
        eprintln!("crump: {}: {}", failure.code, failure.message);
        if let Some(diagnostics) = failure.diagnostics.as_array() {
            for diagnostic in diagnostics {
                if let Ok(diagnostic) =
                    serde_json::from_value::<crate::diagnostic::Diagnostic>(diagnostic.clone())
                {
                    eprintln!("{diagnostic}");
                }
            }
        }
    }
}

fn diagnostics_human(bundle: &ProjectBundle, empty: &str) -> String {
    if bundle.diagnostics.is_empty() {
        format!("{empty}\nRevision: {}", bundle.revision)
    } else {
        bundle
            .diagnostics
            .as_slice()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub(super) fn blank_project_source(name: &str, id: &str) -> String {
    format!(
        "crump 1\nproject \"{name}\" {{\n  id {id}\n  seed 1\n  sample_rate 48000\n  render_tail 2s\n  song {{\n    tempo 120bpm\n    meter 4/4\n    end 16bar\n    instrument starter \"Starter Drums\" stock_drums {{\n      polyphony 8\n      parameter tone \"Tone\" ratio 0 1 0.5 0.5\n      faceplate {{\n        control tone \"Tone\" \"Percussion brightness\" maps tone\n      }}\n    }}\n    pattern empty 1bar {{\n    }}\n    track starter \"Starter\" instrument starter level -12db pan 0 {{\n    }}\n  }}\n}}\n"
    )
}

fn clean_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|character| !matches!(character, '"' | '\\' | '\n' | '\r'))
        .collect();
    if cleaned.trim().is_empty() {
        "Untitled".to_owned()
    } else {
        cleaned.trim().to_owned()
    }
}

pub(super) fn slug_id(name: &str) -> String {
    let mut id = String::new();
    for character in name.chars() {
        if character.is_ascii_alphanumeric() {
            id.push(character.to_ascii_lowercase());
        } else if !id.is_empty() && !id.ends_with('-') {
            id.push('-');
        }
    }
    while id.ends_with('-') {
        id.pop();
    }
    if id
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_alphabetic())
    {
        id
    } else {
        format!("project-{id}")
    }
}

fn valid_id(id: &str) -> bool {
    id.chars()
        .next()
        .is_some_and(|character| character.is_ascii_alphabetic())
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
}

fn read_module_file(path: &Path, command: &'static str) -> Result<Vec<u8>, Failure> {
    let metadata =
        fs::metadata(path).map_err(|error| Failure::operational(command, "io_error", error))?;
    if metadata.len() > MAX_SOURCE_BYTES {
        return Err(Failure::blocked(
            command,
            "module_too_large",
            format!(
                "Instrument Module is {} bytes; maximum is {MAX_SOURCE_BYTES}",
                metadata.len()
            ),
            json!([]),
        ));
    }
    fs::read(path).map_err(|error| Failure::operational(command, "io_error", error))
}

fn module_write_failure(command: &'static str, error: std::io::Error) -> Failure {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        Failure::conflict(command, "module_exists", error)
    } else {
        Failure::operational(command, "io_error", error)
    }
}

fn resolved_output_file(path: &Path) -> Result<PathBuf, std::io::Error> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    let name = normalized.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "qualification output requires a file name",
        )
    })?;
    let mut cursor = normalized.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "qualification output has no parent",
        )
    })?;
    let mut missing = Vec::new();
    while !cursor.exists() {
        let component = cursor.file_name().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "qualification output has no existing ancestor",
            )
        })?;
        missing.push(component.to_os_string());
        cursor = cursor.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "qualification output has no existing ancestor",
            )
        })?;
    }
    let mut resolved = fs::canonicalize(cursor)?;
    for component in missing.iter().rev() {
        resolved.push(component);
    }
    resolved.push(name);
    Ok(resolved)
}

fn inspect_qualification_output(
    candidate: &ProjectBundle,
    active: &ProjectBundle,
    history_dir: &Path,
    output: &Path,
) -> Result<PathBuf, std::io::Error> {
    let destination = resolved_output_file(output)?;
    let storage = fs::canonicalize(history_dir)?;
    for bundle in [candidate, active] {
        let root = fs::canonicalize(&bundle.root)?;
        let history = root.join(".crump");
        let overlaps_source = bundle
            .sources
            .keys()
            .map(|path| root.join(path))
            .any(|path| path.starts_with(&destination));
        let overlaps_declared_media = bundle
            .project
            .iter()
            .flat_map(|project| &project.assets)
            .map(|asset| root.join(&asset.path))
            .any(|path| path.starts_with(&destination));
        let overlaps_loaded_media = bundle
            .assets
            .iter()
            .map(|asset| root.join(asset.path()))
            .any(|path| path.starts_with(&destination));
        if root.starts_with(&destination)
            || destination.starts_with(&history)
            || destination.starts_with(&storage)
            || storage.starts_with(&destination)
            || overlaps_source
            || overlaps_declared_media
            || overlaps_loaded_media
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "qualification report destination {} overlaps Project source, media, or history",
                    destination.display()
                ),
            ));
        }
    }
    Ok(destination)
}

fn write_atomic_file(path: &Path, bytes: &[u8], replace: bool) -> Result<(), std::io::Error> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination has no parent",
        )
    })?;
    fs::create_dir_all(parent)?;
    let counter = MODULE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".{}.tmp-{}-{counter}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("crump"),
        std::process::id()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        if replace {
            fs::rename(&temporary, path)?;
        } else {
            fs::hard_link(&temporary, path)?;
            fs::remove_file(&temporary)?;
        }
        File::open(parent)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod preview_output_tests {
    use super::*;

    #[test]
    fn preview_output_under_a_missing_history_subdirectory_is_protected() {
        let project = tempfile::tempdir().expect("Project");
        let root = fs::canonicalize(project.path()).expect("canonical root");
        fs::create_dir_all(root.join(".crump")).expect("History directory");
        for output in [
            root.join(".crump/new-directory/preview.wav"),
            root.join("media/new-directory/deeper/preview.wav"),
        ] {
            let failure = validate_module_preview_output(&root, &output)
                .expect_err("protected location must be refused");
            assert!(format!("{failure:?}").contains("protected_preview_output"));
        }
        validate_module_preview_output(&root, &root.join("previews/new/preview.wav"))
            .expect("ordinary new directory is allowed");
    }
}
