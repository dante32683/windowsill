//! Shared bounded batch policy for the console and windowed callers.
use crate::{
    Conversion, Engine,
    media::Progress,
    plan::{Format, Preset},
};
use rayon::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

// Preserve the original console caller's two-decode memory bound.
const WORKERS: usize = 2;

/// Shared cooperative stop request. Completed undo transactions remain available.
#[derive(Clone, Debug, Default)]
pub struct Cancellation(Arc<AtomicBool>);

#[derive(Debug, Clone, Copy)]
pub struct Canceled;

impl std::fmt::Display for Canceled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("conversion canceled")
    }
}
impl std::error::Error for Canceled {}

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn is_canceled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    pub fn check(&self) -> anyhow::Result<()> {
        if self.is_canceled() {
            return Err(Canceled.into());
        }
        Ok(())
    }
}

pub fn convert(
    engine: &Engine,
    files: &[PathBuf],
    target: Option<Format>,
    preset: Preset,
    progress: &(dyn Fn(usize, Progress) + Sync),
    completed: &(dyn Fn(usize, bool) + Sync),
) -> anyhow::Result<Vec<anyhow::Result<Conversion>>> {
    convert_cancellable(
        engine,
        files,
        target,
        preset,
        progress,
        completed,
        &Cancellation::default(),
    )
}

pub fn convert_cancellable(
    engine: &Engine,
    files: &[PathBuf],
    target: Option<Format>,
    preset: Preset,
    progress: &(dyn Fn(usize, Progress) + Sync),
    completed: &(dyn Fn(usize, bool) + Sync),
    cancellation: &Cancellation,
) -> anyhow::Result<Vec<anyhow::Result<Conversion>>> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(WORKERS)
        .build()?;
    let mut preflight = Preflight {
        type_changes: crate::settings::load().settings.type_changes,
        ..Preflight::default()
    };
    let preflight: Vec<_> = files
        .iter()
        .map(|file| preflight.plan(engine, file, target, preset, cancellation))
        .collect();
    let mut results: Vec<_> = pool.install(|| {
        files
            .par_iter()
            .zip(preflight.into_par_iter())
            .enumerate()
            .map(|(index, (file, planned))| {
                let result = cancellation.check().and_then(|()| match planned {
                    Ok(to) => engine.convert_deferring_prune(
                        file,
                        to,
                        preset,
                        &|p| progress(index, p),
                        cancellation,
                    ),
                    Err(error) => Err(error),
                });
                completed(index, result.is_ok());
                result
            })
            .collect()
    });
    prune_once(engine, &mut results);
    Ok(results)
}

/// Prunes each undo store the batch wrote to, once, after every conversion is committed. A failure
/// becomes a warning on that store's last converted file. Pruning inside every commit would read the
/// whole journal once per file.
fn prune_once(engine: &Engine, results: &mut [anyhow::Result<Conversion>]) {
    let mut last_in_store: HashMap<PathBuf, usize> = HashMap::new();
    for (index, result) in results.iter().enumerate() {
        if let Ok(conversion) = result
            && !conversion.is_unchanged()
            && let Ok(root) = crate::undo::store_root(&conversion.result.output, &engine.store)
        {
            last_in_store.insert(root, index);
        }
    }
    for index in last_in_store.into_values() {
        if let Ok(conversion) = &mut results[index]
            && let Err(error) = crate::undo::prune(&conversion.result.output, &engine.store)
        {
            conversion
                .result
                .warnings
                .push(crate::undo::CommitWarning::pruning(&error));
        }
    }
}

/// Finish planning before any worker mutates an input. File IDs catch aliases. Two inputs that
/// plan the same output name are fine: each is published under the first free name when it commits
/// (`undo::commit`), one at a time under the store lock.
#[derive(Default)]
struct Preflight {
    inputs: HashSet<String>,
    /// The `typeChanges` setting, read once per batch: it decides the format "no loss" plans to write.
    type_changes: crate::settings::TypeChanges,
}

impl Preflight {
    fn plan(
        &mut self,
        engine: &Engine,
        file: &Path,
        target: Option<Format>,
        preset: Preset,
        cancellation: &Cancellation,
    ) -> anyhow::Result<Format> {
        cancellation.check()?;
        let to = match target {
            Some(to) => to,
            None if preset == Preset::Lossless => {
                crate::plan::plan_lossless(file, self.type_changes)?.1
            }
            None if preset == Preset::Sharing => crate::plan::plan_sharing(file)?.target,
            None => crate::plan::detect(file)?.source.parse()?,
        };
        engine.plan(file, to, preset)?;
        let id = crate::undo::identity(&std::fs::File::open(file)?)?;
        anyhow::ensure!(
            self.inputs.insert(id.0),
            "same file appears more than once in the batch"
        );
        Ok(to)
    }
}
