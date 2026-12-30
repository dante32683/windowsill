use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NativeState {
    pub show_banner: Option<i32>,
    pub sound_file: Option<String>,
}
impl NativeState {
    pub fn quiet() -> Self {
        Self {
            show_banner: Some(0),
            sound_file: Some(String::new()),
        }
    }
    /// What Windows should hold once Banners lets go, when it holds `self` now and held `original` before: each value
    /// Banners silenced goes back, and one that no longer reads as Banners wrote it was changed since, by the user,
    /// and stays.
    fn restored(self, original: &Self) -> Self {
        let quiet = Self::quiet();
        Self {
            show_banner: if self.show_banner == quiet.show_banner {
                original.show_banner
            } else {
                self.show_banner
            },
            sound_file: if self.sound_file == quiet.sound_file {
                original.sound_file.clone()
            } else {
                self.sound_file
            },
        }
    }
    pub fn absent() -> Self {
        Self {
            show_banner: None,
            sound_file: None,
        }
    }
}
pub type Leases = BTreeMap<String, NativeState>;
/// First wait before a failed reconcile is tried again. Windows sometimes denies a write to a
/// notifier's settings key for a moment ("Access is denied" right after a quitting instance
/// restored it, though the key grants the user full control), and without a retry the app's
/// own banner stays on beside Banners' card until the settings change or Banners restarts.
pub const RETRY_FIRST_MS: i64 = 2_000;
/// Longest wait between retries, so a lasting failure costs one log line per five minutes.
pub const RETRY_MAX_MS: i64 = 300_000;
/// When to try a failed reconcile again: the wait doubles after each failure, up to the cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retry {
    pub at: i64,
    pub delay_ms: i64,
}
impl Retry {
    pub fn after_failure(previous: Option<Retry>, now: i64) -> Self {
        let delay_ms = previous.map_or(RETRY_FIRST_MS, |r| (r.delay_ms * 2).min(RETRY_MAX_MS));
        Self {
            at: now + delay_ms,
            delay_ms,
        }
    }
}
pub trait NativeSettingsStore {
    fn read(&mut self, notifier: &str) -> Result<NativeState, String>;
    fn write(&mut self, notifier: &str, state: &NativeState) -> Result<(), String>;
}
pub trait LeaseJournal {
    fn load(&mut self) -> Result<Leases, String>;
    fn save(&mut self, leases: &Leases) -> Result<(), String>;
}
#[derive(Clone, Debug, Default)]
pub struct BannerLease {
    pub leases: Leases,
}
impl BannerLease {
    pub fn load(journal: &mut impl LeaseJournal) -> Result<Self, String> {
        let mut leases = Leases::new();
        for (k, v) in journal.load()? {
            if let Some(old) = leases.keys().find(|p| p.eq_ignore_ascii_case(&k)).cloned() {
                return Err(format!("Duplicate notifier identity '{old}'."));
            }
            leases.insert(k, v);
        }
        Ok(Self { leases })
    }
    fn key(&self, n: &str) -> Option<String> {
        self.leases
            .keys()
            .find(|k| k.eq_ignore_ascii_case(n))
            .cloned()
    }
    pub fn handle(
        &mut self,
        n: &str,
        store: &mut impl NativeSettingsStore,
        journal: &mut impl LeaseJournal,
    ) -> Result<(), String> {
        let now = store.read(n)?;
        let held = self.key(n);
        let prior = match &held {
            Some(key) => now.clone().restored(&self.leases[key]),
            None => now.clone(),
        };
        let key = held.unwrap_or_else(|| n.into());
        if self.leases.get(&key) != Some(&prior) {
            let mut next = self.leases.clone();
            next.insert(key, prior);
            journal.save(&next)?;
            self.leases = next;
        }
        if now != NativeState::quiet() {
            store.write(n, &NativeState::quiet())?
        }
        Ok(())
    }
    /// Restores the notifier's native setting, then removes its journal entry, in that order.
    /// If the journal save fails after the write, the entry stays and the next start finds the
    /// original already there, so it only removes the entry. The reverse order would remove the
    /// entry first and leave Windows silenced with nothing to restore it if the write then failed.
    pub fn release(
        &mut self,
        n: &str,
        store: &mut impl NativeSettingsStore,
        journal: &mut impl LeaseJournal,
    ) -> Result<(), String> {
        if let Some(k) = self.key(n) {
            let now = store.read(n)?;
            let restored = now.clone().restored(&self.leases[&k]);
            if restored != now {
                store.write(n, &restored)?;
            }
            let mut next = self.leases.clone();
            next.remove(&k);
            journal.save(&next)?;
            self.leases.remove(&k);
        }
        Ok(())
    }
    pub fn release_all(
        &mut self,
        store: &mut impl NativeSettingsStore,
        journal: &mut impl LeaseJournal,
    ) -> Result<(), String> {
        let mut errors = Vec::new();
        for n in self.leases.keys().cloned().collect::<Vec<_>>() {
            if let Err(error) = self.release(&n, store, journal) {
                errors.push(format!("{n}: {error}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
    /// Restores what the journal lists, for a caller without the running app's own copy: the sign-out, which can't
    /// wait for the app's state while a menu holds it, and the supervisor, after the app died.
    pub fn restore(
        store: &mut impl NativeSettingsStore,
        journal: &mut impl LeaseJournal,
    ) -> Result<(), String> {
        Self::load(journal)?.release_all(store, journal)
    }
    pub fn reconcile(
        &mut self,
        handled: &[String],
        store: &mut impl NativeSettingsStore,
        journal: &mut impl LeaseJournal,
    ) -> Result<(), String> {
        let mut errors = Vec::new();
        for k in self.leases.keys().cloned().collect::<Vec<_>>() {
            if !handled.iter().any(|n| n.eq_ignore_ascii_case(&k))
                && let Err(error) = self.release(&k, store, journal)
            {
                errors.push(format!("{k}: {error}"));
            }
        }
        let mut unique = BTreeMap::new();
        for n in handled {
            unique.insert(n.to_lowercase(), n);
        }
        for n in unique.into_values() {
            if let Err(error) = self.handle(n, store, journal) {
                errors.push(format!("{n}: {error}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}
pub struct JsonLeaseJournal {
    pub path: PathBuf,
}
impl JsonLeaseJournal {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().into(),
        }
    }
}
impl LeaseJournal for JsonLeaseJournal {
    fn load(&mut self) -> Result<Leases, String> {
        let content = match fs::read_to_string(&self.path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Leases::new()),
            Err(e) => return Err(e.to_string()),
        };
        let map: Leases = serde_json::from_str(&content).map_err(|e| e.to_string())?;
        if map.keys().any(|k| k.trim().is_empty()) {
            return Err("The lease journal contains an invalid entry.".into());
        }
        Ok(map)
    }
    fn save(&mut self, leases: &Leases) -> Result<(), String> {
        if let Some(p) = self.path.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?
        }
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let temp = self
            .path
            .with_extension(format!("json.{}.{serial}.tmp", std::process::id()));
        let content = serde_json::to_vec_pretty(leases).map_err(|e| e.to_string())?;
        // create_new prevents stale or concurrent writers from sharing a temp file.
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        let result = (|| {
            file.write_all(&content).map_err(|e| e.to_string())?;
            file.sync_all().map_err(|e| e.to_string())?;
            drop(file);
            replace_journal(&temp, &self.path)
        })();
        if result.is_err() {
            // Best-effort tidy-up: the save error is what the caller reports, and each
            // attempt uses a fresh process-and-serial temp name, so a leftover never collides.
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

#[cfg(windows)]
fn replace_journal(temp: &Path, target: &Path) -> Result<(), String> {
    crate::lease_file::replace(temp, target)
}
#[cfg(not(windows))]
fn replace_journal(temp: &Path, target: &Path) -> Result<(), String> {
    fs::rename(temp, target).map_err(|e| e.to_string())?;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::File::open(parent)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())
}
