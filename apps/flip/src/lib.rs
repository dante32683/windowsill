/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `peep_viewer::style::UNHURRIED`.
#[cfg(test)]
pub(crate) const UNHURRIED: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(feature = "engine")]
pub mod batch;
#[cfg(feature = "presets")]
pub mod calibration;
pub mod chunks;
#[cfg(feature = "engine")]
mod encoding_temp;
#[cfg(feature = "engine")]
pub mod heif;
#[cfg(feature = "engine")]
pub mod images;
pub mod jpeg_quality;
#[cfg(feature = "presets")]
pub mod learned;
#[cfg(feature = "engine")]
mod lossless;
#[cfg(feature = "engine")]
pub mod media;
#[cfg(feature = "engine")]
pub mod metadata;
#[cfg(feature = "presets")]
pub mod metric;
#[cfg(feature = "presets")]
mod mozjpeg;
pub mod mpf;
pub mod plan;
#[cfg(feature = "engine")]
pub mod rotate;
#[cfg(feature = "presets")]
pub mod search;
pub mod settings;
#[cfg(feature = "engine")]
pub mod sharing;
#[cfg(feature = "presets")]
pub mod smallest;
#[cfg(feature = "presets")]
pub mod smallest_video;
#[cfg(feature = "engine")]
pub mod strip;
#[cfg(feature = "engine")]
pub mod text;
#[cfg(feature = "engine")]
pub mod tiff;
pub mod undo;

#[cfg(feature = "engine")]
mod engine {
    use super::*;
    use anyhow::{Context, Result, ensure};
    use plan::{Format, Kind, Plan, Preset};
    use serde::Serialize;
    use std::{
        fs::File,
        path::{Path, PathBuf},
        sync::{Mutex, TryLockError},
        time::Duration,
    };

    // A short polling interval keeps queued media jobs responsive without a busy wait.
    const MEDIA_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(20);

    // Heavy media jobs run one at a time, across engine instances.
    pub(crate) static MEDIA: Mutex<()> = Mutex::new(());

    /// Whether this plan runs through ffmpeg. An animated GIF becomes video through ffmpeg;
    /// only "more" plans do that.
    fn uses_media(plan: &Plan) -> bool {
        matches!(plan.detection.kind, Kind::Video | Kind::Audio)
            || (plan.more && plan.detection.kind == Kind::Image)
    }

    /// Waits for the media lock when the plan needs ffmpeg, checking for cancellation while it waits.
    fn media_lock(
        plan: &Plan,
        cancellation: &batch::Cancellation,
    ) -> Result<Option<std::sync::MutexGuard<'static, ()>>> {
        if !uses_media(plan) {
            return Ok(None);
        }
        loop {
            cancellation.check()?;
            match MEDIA.try_lock() {
                Ok(guard) => return Ok(Some(guard)),
                Err(TryLockError::WouldBlock) => std::thread::sleep(MEDIA_LOCK_POLL_INTERVAL),
                Err(TryLockError::Poisoned(_)) => anyhow::bail!("media worker lock poisoned"),
            }
        }
    }

    /// The move "Smaller, no loss" makes for `plan`'s file. The plan's target must be the format that move
    /// writes (`plan::plan_lossless` gives it), so a caller can't ask for a PNG as a JPEG at this preset.
    fn lossless_move_for(plan: &Plan, settings: &settings::Settings) -> Result<plan::Move> {
        let found = plan::choose_lossless(&plan.input, &plan.detection, settings.type_changes);
        let source: Format = plan.detection.source.parse()?;
        ensure!(
            plan.target == found.format(source),
            "the lossless preset writes {} for this file, not {}",
            found.format(source).extension(),
            plan.target.extension()
        );
        Ok(found)
    }

    /// The result for a preset that kept the original (see `Unchanged`).
    fn unchanged_conversion(mut plan: Plan, id: undo::Identity, reason: String) -> Conversion {
        plan.output.clone_from(&plan.input);
        Conversion {
            result: undo::CommitResult {
                output: plan.input.clone(),
                undo_id: id,
                warnings: Vec::new(),
            },
            plan,
            unchanged: Some(Unchanged { reason }),
            smallest: None,
            sharing: None,
            video: None,
        }
    }

    /// An empty temporary output in `dir`, deleted on drop unless it is renamed away.
    fn temp_output(
        dir: &Path,
        target: Format,
        journal: Option<(&Path, &undo::StoreOptions)>,
    ) -> Result<encoding_temp::Output> {
        encoding_temp::Output::new(dir, target.extension(), journal)
    }

    /// What the encode step produced.
    struct Encoded {
        /// The format `temp` holds. A size preset may pick a type the plan didn't name (a PNG photo
        /// becomes a WebP), and then the output name follows it.
        target: Format,
        /// The original is kept: `temp` holds nothing worth publishing and the reason says why.
        unchanged: Option<String>,
        /// The "Smallest" search's rounds, for the JSON result.
        smallest: Option<SmallestReport>,
        sharing: Option<sharing::Report>,
        video: Option<VideoReport>,
    }
    impl Encoded {
        fn written(target: Format) -> Self {
            Self {
                target,
                unchanged: None,
                smallest: None,
                sharing: None,
                video: None,
            }
        }
    }
    #[cfg(feature = "presets")]
    pub type SmallestReport = smallest::Report;
    /// Without the `presets` feature nothing produces a report; the type keeps `Conversion` the same.
    #[cfg(not(feature = "presets"))]
    pub type SmallestReport = serde_json::Value;
    #[cfg(feature = "presets")]
    pub type VideoReport = smallest_video::Report;
    #[cfg(not(feature = "presets"))]
    pub type VideoReport = serde_json::Value;

    /// Runs the "Smallest" preset, which needs the `presets` feature's metric.
    #[cfg(feature = "presets")]
    fn encode_smallest(
        plan: &Plan,
        temp: &Path,
        progress: &(dyn Fn(media::Progress) + Sync),
        cancellation: &batch::Cancellation,
    ) -> Result<Encoded> {
        Ok(
            match smallest::convert_cancellable(plan, temp, progress, cancellation)? {
                smallest::Outcome::Written { target, report } => Encoded {
                    target,
                    unchanged: None,
                    smallest: Some(report),
                    sharing: None,
                    video: None,
                },
                smallest::Outcome::Unchanged { reason, report } => Encoded {
                    target: plan.target,
                    unchanged: Some(reason),
                    smallest: Some(report),
                    sharing: None,
                    video: None,
                },
            },
        )
    }
    #[cfg(not(feature = "presets"))]
    fn encode_smallest(
        _plan: &Plan,
        _temp: &Path,
        _progress: &(dyn Fn(media::Progress) + Sync),
        _cancellation: &batch::Cancellation,
    ) -> Result<Encoded> {
        anyhow::bail!("the Smallest preset needs Flip built with the presets feature")
    }

    /// Writes the converted file for `plan` to `temp`: the encode step both entry points share.
    fn encode(
        plan: &Plan,
        temp: &Path,
        progress: &(dyn Fn(media::Progress) + Sync),
        cancellation: &batch::Cancellation,
    ) -> Result<Encoded> {
        if plan.preset == Preset::Sharing && !plan.more {
            return Ok(
                match sharing::convert(
                    plan,
                    temp,
                    settings::load().settings.sharing_bytes(),
                    progress,
                    cancellation,
                )? {
                    sharing::Outcome::Written { report } => Encoded {
                        target: plan.target,
                        unchanged: None,
                        smallest: None,
                        sharing: Some(report),
                        video: None,
                    },
                    sharing::Outcome::Unchanged { reason } => Encoded {
                        target: plan.target,
                        unchanged: Some(reason),
                        smallest: None,
                        sharing: None,
                        video: None,
                    },
                },
            );
        }
        if plan.preset == Preset::Smallest && !plan.more {
            if plan.detection.kind == Kind::Image {
                return encode_smallest(plan, temp, progress, cancellation);
            }
            #[cfg(feature = "presets")]
            if plan.detection.kind == Kind::Video {
                return Ok(
                    match smallest_video::convert_cancellable(plan, temp, progress, cancellation)? {
                        smallest_video::Outcome::Written { target, report } => Encoded {
                            target,
                            unchanged: None,
                            smallest: None,
                            sharing: None,
                            video: Some(report),
                        },
                        smallest_video::Outcome::Unchanged { reason, report } => Encoded {
                            target: plan.target,
                            unchanged: Some(reason),
                            smallest: None,
                            sharing: None,
                            video: Some(report),
                        },
                    },
                );
            }
            // HEIC and text have no move; audio's proven lossless move is handled separately.
            return Ok(Encoded {
                target: plan.target,
                unchanged: Some(format!(
                    "no move for {} in this build",
                    plan.detection.source
                )),
                smallest: None,
                sharing: None,
                video: None,
            });
        }
        match plan.detection.kind {
            Kind::Image | Kind::Heic if !uses_media(plan) => images::convert(plan, temp)?,
            Kind::Image | Kind::Heic | Kind::Video | Kind::Audio => {
                media::convert_cancellable(plan, temp, progress, cancellation)?;
            }
            Kind::Text | Kind::Markdown => {
                let source =
                    std::fs::read_to_string(&plan.input).context("text input must be UTF-8")?;
                text::write_validated(source.trim_start_matches('\u{feff}'), plan.target, temp)?;
            }
        }
        Ok(Encoded::written(plan.target))
    }

    /// Which of the encoders' native dependencies are here: libheif for AVIF, and ffmpeg with ffprobe for video
    /// and audio; every other target needs nothing. `found()` looks for them by file existence (beside the exe, on
    /// PATH, and in WinGet's folders), which can stall on an unreachable network folder on PATH. `Default` is
    /// nothing found, the safe answer before a search has run. Callers that don't ship them (Stash) use this to
    /// hide targets that would fail.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Encoders {
        pub heif: bool,
        pub media: bool,
    }
    impl Encoders {
        pub fn found() -> Self {
            Self {
                heif: heif::library_found(),
                media: media::tools_found(),
            }
        }
        pub fn can_encode(self, target: Format) -> bool {
            if target == Format::Avif {
                self.heif
            } else if target.is_video() || target.is_audio() {
                self.media
            } else {
                true
            }
        }
    }
    /// Reusable engine. Heavy media jobs are serialized across engine instances;
    /// callers can run a bounded number of image/text jobs in parallel.
    #[derive(Default)]
    pub struct Engine {
        pub store: undo::StoreOptions,
    }
    /// Why a preset left a file alone: "Already as small as it gets". Nothing was written, no journal exists,
    /// and there is nothing to undo.
    #[derive(Debug, Clone, Serialize)]
    pub struct Unchanged {
        pub reason: String,
    }
    /// A finished conversion. When `unchanged` is set, the original was left as it was: `result.output` is
    /// the original's own path, `result.undo_id` is its file identity (not a journal), and callers must not
    /// offer Undo or count it as converted.
    #[derive(Debug, Clone, Serialize)]
    pub struct Conversion {
        pub plan: Plan,
        /// For an unchanged result, `output` is the untouched input and there is no journal to undo.
        pub result: undo::CommitResult,
        /// "Already as small as it gets", with the reason: a size preset kept the original. Not a
        /// failure (design: "Results a preset can have").
        #[serde(skip_serializing_if = "Option::is_none")]
        pub unchanged: Option<Unchanged>,
        /// The "Smallest" search's rounds (quality, score, bytes), for the fixture harness.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub smallest: Option<SmallestReport>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub sharing: Option<sharing::Report>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub video: Option<VideoReport>,
    }
    impl Conversion {
        /// The preset kept the original: see `unchanged`.
        pub fn is_unchanged(&self) -> bool {
            self.unchanged.is_some()
        }
    }
    impl Engine {
        pub fn targets(&self, input: &Path) -> Result<Vec<Format>> {
            Ok(plan::targets(&plan::detect(input)?))
        }
        /// "More formats" targets: possible but lossy, saved beside the original.
        pub fn more_targets(&self, input: &Path) -> Result<Vec<Format>> {
            Ok(plan::more_targets(&plan::detect(input)?))
        }
        pub fn plan(&self, input: &Path, target: Format, preset: Preset) -> Result<Plan> {
            plan::plan(input, target, preset)
        }
        /// The size presets that act on `input`, each marked experimental while its by-eye check is
        /// pending (`plan::presets`). Running one needs the `presets` feature.
        pub fn presets(&self, input: &Path) -> Result<Vec<plan::PresetInfo>> {
            Ok(plan::presets(&plan::detect(input)?))
        }
        pub fn convert(
            &self,
            input: &Path,
            target: Format,
            preset: Preset,
            progress: &(dyn Fn(media::Progress) + Sync),
        ) -> Result<Conversion> {
            self.convert_cancellable(
                input,
                target,
                preset,
                progress,
                &batch::Cancellation::default(),
            )
        }
        /// One conversion, then one undo prune. A batch calls `convert_deferring_prune` instead and
        /// prunes once at its end (`batch::convert_cancellable`).
        pub fn convert_cancellable(
            &self,
            input: &Path,
            target: Format,
            preset: Preset,
            progress: &(dyn Fn(media::Progress) + Sync),
            cancellation: &batch::Cancellation,
        ) -> Result<Conversion> {
            let mut conversion =
                self.convert_deferring_prune(input, target, preset, progress, cancellation)?;
            if conversion.is_unchanged() {
                return Ok(conversion);
            }
            if let Err(error) = undo::prune(&conversion.result.output, &self.store) {
                conversion
                    .result
                    .warnings
                    .push(undo::CommitWarning::pruning(&error));
            }
            Ok(conversion)
        }
        /// `convert_cancellable` without the prune: the undo journal grows until the caller runs
        /// `undo::prune`. `Conversion::plan.output` is the name the file was published under, which
        /// differs from the planned one when that name was taken (`plan::numbered_name`).
        pub(crate) fn convert_deferring_prune(
            &self,
            input: &Path,
            target: Format,
            preset: Preset,
            progress: &(dyn Fn(media::Progress) + Sync),
            cancellation: &batch::Cancellation,
        ) -> Result<Conversion> {
            cancellation.check()?;
            // Reject links before canonicalizing, which would hide a symlink.
            let original = File::open(input)?;
            undo::check_source(input, &original)?;
            let mut plan = self.plan(input, target, preset)?;
            let _media = media_lock(&plan, cancellation)?;
            cancellation.check()?;
            let guard = undo::read_guard(&plan.input)
                .context("source is in use by a writer or another conversion")?;
            undo::check_source(&plan.input, &guard)?;
            let id = undo::identity(&guard)?;
            ensure!(
                undo::identity(&original)? == id,
                "source changed while planning"
            );
            let before = undo::stamp(&guard)?;
            // Chosen only now, with the lock and guard held and the stamp taken, so an edit made while
            // this job waited can't slip past the eligibility rules; one made after is caught by the
            // stamp comparison below.
            let lossless = if preset == Preset::Lossless {
                Some(lossless_move_for(&plan, &settings::load().settings)?)
            } else {
                None
            };
            let temp = temp_output(
                plan.input.parent().context("input has no parent")?,
                target,
                Some((&plan.input, &self.store)),
            )?;
            let encoded = if preset == Preset::Strip {
                match strip::write(&plan.input, &temp)? {
                    strip::Outcome::Written => Encoded::written(plan.target),
                    strip::Outcome::Unchanged(reason) => {
                        return Ok(unchanged_conversion(plan, id, reason.into()));
                    }
                }
            } else if preset == Preset::Mute {
                if !media::lossless::without_audio(&plan, &temp, progress, cancellation)? {
                    return Ok(unchanged_conversion(plan, id, "No audio to remove".into()));
                }
                Encoded::written(plan.target)
            } else if let Some(found) = lossless {
                match lossless::run(&plan, found, &temp, progress, cancellation)? {
                    lossless::Candidate::Ready => Encoded::written(plan.target),
                    // The original, the undo store, and the journal are untouched; `temp` is deleted on drop.
                    lossless::Candidate::Unchanged(reason) => {
                        return Ok(unchanged_conversion(plan, id, reason));
                    }
                }
            } else {
                encode(&plan, &temp, progress, cancellation)?
            };
            cancellation.check()?;
            let after = undo::stamp(&guard)?;
            ensure!(before == after, "source changed during conversion");
            if let Some(reason) = encoded.unchanged {
                // The original stays: no replacement, no journal, no Undo. `temp` is deleted on drop.
                let result = undo::CommitResult {
                    output: plan.input.clone(),
                    undo_id: id,
                    warnings: Vec::new(),
                };
                return Ok(Conversion {
                    plan,
                    result,
                    unchanged: Some(Unchanged { reason }),
                    smallest: encoded.smallest,
                    sharing: encoded.sharing,
                    video: encoded.video,
                });
            }
            if encoded.target != plan.target {
                // A preset chose another type, so the name follows it; a taken name is numbered at commit.
                plan.target = encoded.target;
                plan.output = plan.input.with_extension(encoded.target.extension());
            }
            std::fs::OpenOptions::new()
                .write(true)
                .open(&temp)?
                .sync_all()
                .context("flushing validated output")?;
            drop(guard);
            drop(original);
            if plan.more || plan.preset.saves_beside() {
                // The input stays untouched, so there is nothing to protect or move.
                cancellation.check()?;
                let (temp, _ownership) = temp.into_parts();
                let result = undo::commit_added_cancellable(
                    &plan.input,
                    &plan.output,
                    temp,
                    &self.store,
                    &|| cancellation.check(),
                )?;
                plan.output.clone_from(&result.output);
                return Ok(Conversion {
                    plan,
                    result,
                    unchanged: None,
                    smallest: encoded.smallest,
                    sharing: encoded.sharing,
                    video: encoded.video,
                });
            }
            let guard = undo::protected(&plan.input)?;
            ensure!(
                undo::stamp(&guard)? == before,
                "source changed before replacement"
            );
            // A request before this boundary, or before undo's first rename (`undo::commit` asks again once it
            // holds the store lock), discards the temporary output. Once replacement starts, let undo's
            // transaction finish or recover fully.
            cancellation.check()?;
            let (temp, _ownership) = temp.into_parts();
            let result =
                undo::commit(&plan.input, &plan.output, temp, guard, &self.store, &|| {
                    cancellation.check()
                })?;
            plan.output.clone_from(&result.output);
            Ok(Conversion {
                plan,
                result,
                unchanged: None,
                smallest: encoded.smallest,
                sharing: encoded.sharing,
                video: encoded.video,
            })
        }
        /// Converts a copy of `input` into `out_dir` as `<input stem>.<target>` and returns
        /// that path. The input is never changed: no undo journal, no replacement, nothing
        /// written beside it. Paste as in Stash uses it for a temporary copy to paste.
        /// `out_dir` must exist; a name already there fails, leaving both files as they were.
        /// A source that changes during the conversion still fails, as in `convert_cancellable`.
        pub fn convert_copy(
            &self,
            input: &Path,
            target: Format,
            preset: Preset,
            out_dir: &Path,
            progress: &(dyn Fn(media::Progress) + Sync),
            cancellation: &batch::Cancellation,
        ) -> Result<PathBuf> {
            ensure!(
                !matches!(preset, Preset::Lossless | Preset::Strip),
                "this preset replaces a file in place; it can't write a copy"
            );
            cancellation.check()?;
            // Reject links before canonicalizing, which would hide a symlink.
            let original = File::open(input)?;
            undo::check_source(input, &original)?;
            let plan = plan::plan_copy(input, target, preset, out_dir)?;
            let _media = media_lock(&plan, cancellation)?;
            cancellation.check()?;
            let guard = undo::read_guard(&plan.input)
                .context("source is in use by a writer or another conversion")?;
            undo::check_source(&plan.input, &guard)?;
            let id = undo::identity(&guard)?;
            ensure!(
                undo::identity(&original)? == id,
                "source changed while planning"
            );
            let before = undo::stamp(&guard)?;
            let temp = temp_output(out_dir, target, None)?;
            let encoded = encode(&plan, &temp, progress, cancellation)?;
            // A copy has no "keep the original" answer: Paste as wants a file, and the input isn't in
            // the copy folder. The size presets are for conversions in place.
            ensure!(
                encoded.unchanged.is_none() && encoded.target == plan.target,
                "{}; use Normal for a copy",
                encoded.unchanged.map_or_else(
                    || "the preset chose another type".into(),
                    |reason| format!("Already as small as it gets: {reason}")
                )
            );
            cancellation.check()?;
            ensure!(
                undo::stamp(&guard)? == before,
                "source changed during conversion"
            );
            std::fs::OpenOptions::new()
                .write(true)
                .open(&temp)?
                .sync_all()
                .context("flushing validated output")?;
            drop(guard);
            drop(original);
            // The last chance to stop: after the rename the copy exists.
            cancellation.check()?;
            // A plain rename that refuses to replace: a name that appeared since planning fails.
            let (temp, _ownership) = temp.into_parts();
            temp.persist_noclobber(&plan.output)
                .map_err(|e| e.error)
                .with_context(|| format!("saving {}", plan.output.display()))?;
            Ok(plan.output)
        }
        /// Saves a new version of `input` over it through the undo journal, as a conversion to the same format
        /// does: `write(input, temp)` fills a temporary file beside the input, the source is checked not to have
        /// changed meanwhile, and the temporary file is published over the input with the original kept in the
        /// undo store (`undo::commit`), so `undo` takes the change back. Rotate (`rotate`) and the preview card's
        /// edits save through it.
        pub fn replace_with(
            &self,
            input: &Path,
            write: impl FnOnce(&Path, &Path) -> Result<()>,
        ) -> Result<undo::CommitResult> {
            self.replace_checked(input, None, &batch::Cancellation::default(), write)
        }
        /// `replace_with` for an edit that started earlier (the preview card's Markup, while its editor was
        /// open): `opened` is `undo::stamp_path(input)` from when it started, and if the file has changed, been
        /// replaced, or gone since, nothing is written and the error is `undo::SourceChanged`.
        pub fn replace_with_since(
            &self,
            input: &Path,
            opened: &undo::SourceStamp,
            write: impl FnOnce(&Path, &Path) -> Result<()>,
        ) -> Result<undo::CommitResult> {
            self.replace_checked(input, Some(opened), &batch::Cancellation::default(), write)
        }
        /// `replace_with_since` for an edit the user can cancel (Trim's Save): once `cancellation` is set, nothing
        /// is published, even when it comes after `write` returned, while the engine waits for the volume's undo
        /// lock, up to the first rename of the original (`undo::commit`). The error is then `batch::Canceled`
        /// and the file is untouched.
        pub fn replace_with_since_cancellable(
            &self,
            input: &Path,
            opened: &undo::SourceStamp,
            cancellation: &batch::Cancellation,
            write: impl FnOnce(&Path, &Path) -> Result<()>,
        ) -> Result<undo::CommitResult> {
            self.replace_checked(input, Some(opened), cancellation, write)
        }
        fn replace_checked(
            &self,
            input: &Path,
            opened: Option<&undo::SourceStamp>,
            cancellation: &batch::Cancellation,
            write: impl FnOnce(&Path, &Path) -> Result<()>,
        ) -> Result<undo::CommitResult> {
            cancellation.check()?;
            // Reject links before anything is written beside the file.
            let original = match File::open(input) {
                Err(error) if opened.is_some() && error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(undo::SourceChanged.into());
                }
                other => other?,
            };
            undo::check_source(input, &original)?;
            let guard = undo::read_guard(input)
                .context("source is in use by a writer or another conversion")?;
            undo::check_source(input, &guard)?;
            ensure!(
                undo::identity(&original)? == undo::identity(&guard)?,
                "source changed while opening"
            );
            let before = undo::stamp(&guard)?;
            if opened.is_some_and(|opened| *opened != before) {
                return Err(undo::SourceChanged.into());
            }
            let extension = input
                .extension()
                .and_then(|x| x.to_str())
                .context("input has no extension")?
                .to_ascii_lowercase();
            let temp = encoding_temp::Output::new(
                input.parent().context("input has no parent")?,
                &extension,
                Some((input, &self.store)),
            )?;
            write(input, &temp)?;
            ensure!(
                undo::stamp(&guard)? == before,
                "source changed while it was being rewritten"
            );
            std::fs::OpenOptions::new()
                .write(true)
                .open(&temp)?
                .sync_all()
                .context("flushing the new file")?;
            drop(guard);
            drop(original);
            cancellation.check()?;
            let guard = undo::protected(input)?;
            ensure!(
                undo::stamp(&guard)? == before,
                "source changed before replacement"
            );
            let (temp, _ownership) = temp.into_parts();
            let mut result = undo::commit(input, input, temp, guard, &self.store, &|| {
                cancellation.check()
            })?;
            if let Err(error) = undo::prune(&result.output, &self.store) {
                result.warnings.push(undo::CommitWarning::pruning(&error));
            }
            Ok(result)
        }
        /// Turns `input` a quarter turn and saves it over itself without loss (`rotate`), undoably.
        pub fn rotate(&self, input: &Path, turn: rotate::Turn) -> Result<undo::CommitResult> {
            self.replace_with(input, |input, temp| {
                rotate::write_rotated(input, temp, turn)
            })
        }
        /// `rotate`, only if `input` is still the file `opened` stamped (`replace_with_since`): the markup
        /// editor's Save of a turn alone, which must not turn a file that changed since the edit began.
        pub fn rotate_since(
            &self,
            input: &Path,
            opened: &undo::SourceStamp,
            turn: rotate::Turn,
        ) -> Result<undo::CommitResult> {
            self.replace_with_since(input, opened, |input, temp| {
                rotate::write_rotated(input, temp, turn)
            })
        }
        /// Whether `target` can be produced here (`Encoders`). It looks on disk each time; a UI thread should
        /// keep an `Encoders::found()` taken off the thread instead (the preview card does).
        pub fn can_encode(&self, target: Format) -> bool {
            Encoders::found().can_encode(target)
        }
        pub fn recovery_status(&self, path: &Path) -> Result<Vec<undo::RecoveryNotice>> {
            undo::recovery_status(path, &self.store)
        }
        pub fn can_undo(&self, path: &Path) -> Result<bool> {
            undo::can_undo(path, &self.store)
        }
        pub fn undo_report(&self, path: &Path) -> Result<undo::UndoResult> {
            undo::undo_report(path, &self.store)
        }
        pub fn undo(&self, path: &Path) -> Result<std::path::PathBuf> {
            undo::undo(path, &self.store)
        }
    }
}
#[cfg(feature = "engine")]
pub use encoding_temp::isolate_registry_for_tests;
#[cfg(feature = "engine")]
pub use engine::*;

#[cfg(all(test, feature = "engine"))]
mod lock_order_tests {
    use super::*;
    use plan::{Format, Preset};

    /// A one-second 16-bit mono WAV; `bext` adds the broadcast chunk FLAC has no place for.
    fn wav(bext: bool) -> Vec<u8> {
        let (rate, samples) = (8_000u32, 8_000u32);
        let data: Vec<u8> = (0..samples)
            .flat_map(|n| (((n * 37) % 2_000) as i16 - 1_000).to_le_bytes())
            .collect();
        let mut fmt = Vec::new();
        for field in [1u16, 1] {
            fmt.extend(field.to_le_bytes());
        }
        fmt.extend(rate.to_le_bytes());
        fmt.extend((rate * 2).to_le_bytes());
        fmt.extend(2u16.to_le_bytes());
        fmt.extend(16u16.to_le_bytes());
        let mut body = b"WAVE".to_vec();
        let mut chunk = |kind: &[u8; 4], payload: &[u8]| {
            body.extend(kind);
            body.extend((payload.len() as u32).to_le_bytes());
            body.extend(payload);
        };
        chunk(b"fmt ", &fmt);
        if bext {
            chunk(b"bext", &[0; 602]);
        }
        chunk(b"data", &data);
        let mut file = b"RIFF".to_vec();
        file.extend((body.len() as u32).to_le_bytes());
        file.extend(body);
        file
    }

    /// A file edited while its job waits for the media lock is judged as it is when the job runs.
    #[test]
    fn the_move_is_chosen_after_the_media_lock_is_held() {
        if !media::tools_found() {
            return;
        }
        // SAFETY: the one test in this binary that touches the environment; it points the settings at
        // no file so the defaults apply.
        unsafe { std::env::set_var("FLIP_SETTINGS", "Z:\\flip-test-no-such-dir\\settings.json") };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("tone.wav");
        std::fs::write(&input, wav(false)).unwrap();
        let engine = Engine {
            store: undo::StoreOptions {
                root: Some(dir.path().join("undo")),
                ..Default::default()
            },
        };
        let cancellation = batch::Cancellation::default();
        let held = engine::MEDIA.lock().unwrap();
        let done = std::thread::scope(|scope| {
            let job = scope.spawn(|| {
                engine.convert_deferring_prune(
                    &input,
                    Format::Flac,
                    Preset::Lossless,
                    &|_| {},
                    &cancellation,
                )
            });
            // The job has planned and is polling for the lock; now the file stops being eligible.
            std::thread::sleep(std::time::Duration::from_millis(500));
            std::fs::write(&input, wav(true)).unwrap();
            drop(held);
            job.join().unwrap()
        });
        // The edited file has no move now, so the job that planned a WAV to FLAC move refuses.
        let error = done.expect_err("the stale plan must not convert the edited WAV");
        assert!(
            error.to_string().contains("the lossless preset writes wav"),
            "{error:#}"
        );
        assert_eq!(std::fs::read(&input).unwrap(), wav(true));
    }
}
