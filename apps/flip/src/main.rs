use clap::{Parser, Subcommand};
use flip::{
    Engine,
    plan::{Format, Preset},
};
use serde::Serialize;
use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

#[derive(Serialize)]
struct ConversionRow {
    input: PathBuf,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    conversion: Option<flip::Conversion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn conversion_rows(
    files: &[PathBuf],
    converted: Vec<anyhow::Result<flip::Conversion>>,
) -> Vec<ConversionRow> {
    files
        .iter()
        .cloned()
        .zip(converted)
        .map(|(input, result)| match result {
            Ok(conversion) => ConversionRow {
                input,
                ok: true,
                conversion: Some(conversion),
                error: None,
            },
            Err(error) => ConversionRow {
                input,
                ok: false,
                conversion: None,
                error: Some(format!("{error:#}")),
            },
        })
        .collect()
}

fn render_human(
    rows: &[ConversionRow],
    out: &mut impl Write,
    errors: &mut impl Write,
) -> io::Result<()> {
    for row in rows {
        if let Some(conversion) = &row.conversion {
            if let Some(unchanged) = &conversion.unchanged {
                if matches!(
                    conversion.plan.preset,
                    Preset::Sharing | Preset::Strip | Preset::Mute
                ) {
                    writeln!(out, "{}: {}", unchanged.reason, row.input.display())?;
                    continue;
                }
                writeln!(
                    out,
                    "Already as small as it gets: {} ({})",
                    row.input.display(),
                    unchanged.reason
                )?;
                continue;
            }
            let action = match conversion.plan.preset {
                Preset::Sharing | Preset::Mute => "Saved",
                Preset::Strip => "Removed location and camera info from",
                _ => "Converted",
            };
            writeln!(out, "{action} {}", conversion.result.output.display())?;
            for warning in &conversion.result.warnings {
                writeln!(errors, "{}", warning.message)?;
            }
        } else if let Some(error) = &row.error {
            writeln!(errors, "{}: {error}", row.input.display())?;
        }
    }
    Ok(())
}

#[derive(Parser)]
#[command(version, about = "Convert files in place, with undo")]
struct Cli {
    #[arg(
        long,
        global = true,
        help = "Print machine-readable results; progress goes to stderr"
    )]
    json: bool,
    #[command(subcommand)]
    command: Action,
}
/// The presets `--preset` names. "Smaller" stays `--smaller` until the menu replaces it.
#[derive(Clone, Copy, clap::ValueEnum)]
enum PresetArg {
    /// Smaller with the pixels or samples identical and nothing the file carried dropped. The file keeps
    /// its type unless it can safely change to a smaller one (see the `typeChanges` setting).
    Lossless,
    /// "Smallest, near-identical": the most savings that pass the perceptual check, GPS removed, nothing
    /// resized. Experimental until its by-eye check is recorded.
    Smallest,
    /// A 2048 px JPEG or a size-budgeted MP4, saved beside the original, with GPS removed.
    Sharing,
    /// Remove location and camera info from a JPEG, PNG, or WebP in place, without re-encoding. A file with
    /// none is reported as unchanged.
    RemoveInfo,
    /// Save a copy of a video without its sound beside the original, without re-encoding. A video with no
    /// audio is reported as unchanged.
    RemoveAudio,
}

#[derive(Subcommand)]
enum Action {
    /// Check this PC's video encoders and remember their availability and speed.
    #[cfg(feature = "presets")]
    Calibrate {
        /// Rerun even when the stored machine facts match.
        #[arg(long)]
        force: bool,
        /// Write calibration here instead of the machine-local Flip folder.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Time a 3–20 second video clip instead of the generated grain pattern.
        #[arg(long)]
        clip: Option<PathBuf>,
        /// Keep all subprocess scratch files in this directory.
        #[arg(long)]
        temp: Option<PathBuf>,
    },
    /// List supported target formats and size presets without starting codecs.
    Targets { file: PathBuf },
    /// Replace files after conversion and validation, retaining originals for undo.
    /// "More formats" targets (see `targets`) instead save a new file beside the original.
    /// A size preset needs no --to: it keeps the file's type unless the preset changes it.
    Convert {
        #[arg(required=true,num_args=1..)]
        files: Vec<PathBuf>,
        /// The target format. Required unless `--preset` chooses it.
        #[arg(long, value_enum, required_unless_present = "preset")]
        to: Option<Format>,
        #[arg(long, conflicts_with = "preset")]
        smaller: bool,
        /// Make files smaller by a named preset. A file a preset can't improve is reported as unchanged
        /// ("unchanged" and its reason in the JSON) and is left alone.
        #[arg(long, value_enum)]
        preset: Option<PresetArg>,
    },
    /// Restore the original beside the current file, using its current name.
    Undo { file: PathBuf },
    /// Print true or false; both answers have exit status 0.
    CanUndo { file: PathBuf },
    /// Recover interrupted transactions and list unresolved journals on this volume.
    UndoStatus { file: PathBuf },
}
fn emit(value: &impl Serialize) -> anyhow::Result<()> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    serde_json::to_writer(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}
fn run(cli: &Cli) -> anyhow::Result<bool> {
    let engine = Engine {
        store: flip::undo::StoreOptions {
            root: std::env::var_os("FLIP_UNDO_ROOT").map(PathBuf::from),
            ..Default::default()
        },
    };
    match &cli.command {
        #[cfg(feature = "presets")]
        Action::Calibrate {
            force,
            out,
            clip,
            temp,
        } => {
            let options = flip::calibration::Options {
                force: *force,
                out: out.clone(),
                clip: clip.clone(),
                temp: temp.clone(),
            };
            let report = flip::calibration::calibrate(
                &options,
                &flip::batch::Cancellation::default(),
                &|p| {
                    let stderr = io::stderr();
                    let mut diagnostic = stderr.lock();
                    if cli.json {
                        let _ = serde_json::to_writer(
                            &mut diagnostic,
                            &serde_json::json!({
                                "event": "calibration", "completed": p.completed, "total": p.total, "encoder": p.encoder,
                            }),
                        );
                        let _ = writeln!(diagnostic);
                    } else {
                        let _ = writeln!(
                            diagnostic,
                            "Checking this PC's encoders: {} of {} ({})",
                            p.completed, p.total, p.encoder
                        );
                    }
                },
            )?;
            if cli.json {
                emit(
                    &serde_json::json!({ "ok": true, "reused": report.reused, "path": report.path,
                    "elapsed_seconds": report.elapsed.as_secs_f64(), "calibration": report.calibration }),
                )?;
            } else {
                println!(
                    "{} ({:.2} s)",
                    if report.reused {
                        "Using saved calibration"
                    } else {
                        "Checked this PC's encoders"
                    },
                    report.elapsed.as_secs_f64()
                );
                for vendor in ["NVIDIA", "Intel", "AMD", "Software"] {
                    for encoder in &report.calibration.encoders {
                        let Some(candidate) = flip::calibration::candidate(&encoder.name)
                            .filter(|candidate| candidate.vendor == vendor)
                        else {
                            continue;
                        };
                        if encoder.works {
                            println!(
                                "{vendor} {} ({}): {:.1} fps",
                                candidate.codec,
                                encoder.name,
                                encoder.fps.unwrap_or_default()
                            );
                        } else {
                            println!(
                                "{vendor} {} ({}): unavailable: {}",
                                candidate.codec,
                                encoder.name,
                                encoder.reason.as_deref().unwrap_or("encoder unavailable")
                            );
                        }
                    }
                }
                println!("Calibration: {}", report.path.display());
            }
        }
        Action::Targets { file } => {
            let targets = engine.targets(file)?;
            // "More formats": possible but lossy, saved beside the original.
            let more_targets = engine.more_targets(file)?;
            let presets = engine.presets(file)?;
            if cli.json {
                emit(&serde_json::json!({
                    "file": file,
                    "targets": targets,
                    "more_targets": more_targets,
                    "presets": presets,
                }))?;
            } else {
                for target in targets {
                    println!("{}", target.extension());
                }
                for target in more_targets {
                    println!("{} (more)", target.extension());
                }
                for preset in presets {
                    let name = serde_json::to_value(preset.preset)?;
                    let name = name.as_str().unwrap_or_default();
                    if preset.experimental {
                        println!("{name} (preset, experimental)");
                    } else {
                        println!("{name} (preset)");
                    }
                }
            }
        }
        Action::UndoStatus { file } => {
            let notices = engine.recovery_status(file)?;
            if cli.json {
                emit(&serde_json::json!({"file": file, "recovery": notices}))?;
            } else {
                for notice in notices {
                    println!(
                        "{:?}: {} (journal: {})",
                        notice.status,
                        notice
                            .original
                            .as_deref()
                            .unwrap_or(std::path::Path::new("unknown original"))
                            .display(),
                        notice.journal.display()
                    );
                }
            }
        }
        Action::CanUndo { file } => {
            let available = engine.can_undo(file)?;
            if cli.json {
                emit(&serde_json::json!({"file":file,"can_undo":available}))?;
            } else {
                println!("{available}");
            }
        }
        Action::Undo { file } => {
            let result = engine.undo_report(file)?;
            let restored = result.restored;
            if cli.json {
                emit(&serde_json::json!({
                    "restored": restored,
                    "removed": result.removed,
                    "kept": result.kept,
                    "warnings": result.warnings
                }))?;
            } else if result.removed {
                // A "More formats" file was deleted; the original was never touched.
                println!("Removed {}", file.display());
            } else {
                println!("Restored {}", restored.display());
                if let Some(kept) = result.kept {
                    println!("Kept the edited {}", kept.display());
                }
                for warning in result.warnings {
                    eprintln!("{warning}");
                }
            }
        }
        Action::Convert {
            files,
            to,
            smaller,
            preset,
        } => {
            let preset = match preset {
                Some(PresetArg::Lossless) => Preset::Lossless,
                Some(PresetArg::Smallest) => Preset::Smallest,
                Some(PresetArg::Sharing) => Preset::Sharing,
                Some(PresetArg::RemoveInfo) => Preset::Strip,
                Some(PresetArg::RemoveAudio) => Preset::Mute,
                None if *smaller => Preset::Smaller,
                None => Preset::Normal,
            };
            let converted = flip::batch::convert(
                &engine,
                files,
                *to,
                preset,
                &|index, p| {
                    let file = &files[index];
                    if cli.json {
                        let stderr = io::stderr();
                        let mut out = stderr.lock();
                        // Progress is advisory. A closed diagnostic stream must
                        // not interrupt a conversion or its undo transaction.
                        let _ = serde_json::to_writer(
                            &mut out,
                            &serde_json::json!({"event":"progress","file":file,"progress":p}),
                        );
                        let _ = writeln!(out);
                    } else if let Some(fraction) = p.fraction {
                        // As with JSON progress, a closed advisory stream must
                        // not interrupt the conversion's transaction.
                        let _ = writeln!(
                            io::stderr().lock(),
                            "{}: {:.0}%",
                            file.display(),
                            fraction * 100.
                        );
                    }
                },
                &|_, _| {},
            )?;
            let results = conversion_rows(files, converted);
            let success = results.iter().all(|row| row.ok);
            if cli.json {
                emit(&serde_json::json!({"ok":success,"results":results}))?;
            } else {
                render_human(&results, &mut io::stdout().lock(), &mut io::stderr().lock())?;
            }
            return Ok(success);
        }
    }
    Ok(true)
}
fn main() -> ExitCode {
    let json = std::env::args_os().any(|x| x == "--json");
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            if error.use_stderr() && json {
                // Already exiting with the parse error; a closed output stream
                // cannot be reported through the same stream.
                let _ = emit(&serde_json::json!({"ok":false,"error":error.to_string()}));
            } else {
                // Preserve clap's exit status even when its diagnostic stream is closed.
                let _ = error.print();
            }
            return ExitCode::from(if error.use_stderr() { 2 } else { 0 });
        }
    };
    match run(&cli) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            if cli.json {
                // Reporting the terminal error is best effort if stdout is closed.
                let _ = emit(&serde_json::json!({"ok":false,"error":format!("{e:#}")}));
            } else {
                eprintln!("flip: {e:#}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_renderer_writes_warning_messages_and_propagates_io_failure() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("note.txt");
        std::fs::write(&input, "original").unwrap();
        let engine = Engine {
            store: flip::undo::StoreOptions {
                root: Some(temp.path().join("undo")),
                ..Default::default()
            },
        };
        let mut converted = engine
            .convert(&input, Format::Md, Preset::Normal, &|_| {})
            .unwrap();
        converted.result.warnings.push(flip::undo::CommitWarning {
            kind: flip::undo::CommitWarningKind::Pruning,
            message: "Saved; couldn't prune earlier Undo data".into(),
        });
        let output = converted.result.output.clone();
        let rows = conversion_rows(&[input], vec![Ok(converted)]);
        let (mut out, mut errors) = (Vec::new(), Vec::new());
        render_human(&rows, &mut out, &mut errors).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Converted {}\n", output.display())
        );
        assert_eq!(
            String::from_utf8(errors).unwrap(),
            "Saved; couldn't prune earlier Undo data\n"
        );
        let json = serde_json::to_value(&rows).unwrap();
        assert_eq!(
            json[0]["conversion"]["result"]["warnings"][0],
            "Saved; couldn't prune earlier Undo data"
        );
        let error = render_human(
            &rows,
            &mut io::Cursor::new(&mut [0u8; 0][..]),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
    }
}
