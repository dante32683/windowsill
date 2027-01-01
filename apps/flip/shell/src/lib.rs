//! Explorer only inspects lightweight engine policy and launches the card process.
//! No codec, conversion, UI, or process waiting runs inside this DLL.
#![cfg(windows)]
#![allow(non_snake_case)]

use flip::{
    plan::{self, Availability, Format, SAMPLE_LIMIT, intersect},
    undo::{self, StoreOptions},
};
use std::{
    cell::{Cell, RefCell},
    ffi::{OsString, c_void},
    os::windows::{ffi::OsStringExt, process::CommandExt},
    path::PathBuf,
    process::Command as Process,
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{
            CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, CloseHandle, E_FAIL, E_INVALIDARG,
            E_NOTIMPL, E_POINTER, FreeLibrary, HMODULE, S_FALSE, S_OK,
        },
        System::{
            Com::{
                COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx,
                IClassFactory, IClassFactory_Impl,
            },
            LibraryLoader::{
                FreeLibraryAndExitThread, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
                GetModuleHandleExW,
            },
            Ole::{IObjectWithSite, IObjectWithSite_Impl, IOleWindow},
            SystemServices::{SFGAO_FILESYSTEM, SFGAO_FOLDER},
            Threading::{CREATE_NO_WINDOW, CreateThread, THREAD_CREATION_FLAGS},
        },
        UI::{
            Shell::{
                ECF_DEFAULT, ECF_HASSUBCOMMANDS, ECF_SEPARATORBEFORE, ECS_ENABLED, ECS_HIDDEN,
                IEnumExplorerCommand, IEnumExplorerCommand_Impl, IExplorerCommand,
                IExplorerCommand_Impl, IShellItemArray, IUnknown_GetWindow, IUnknown_QueryService,
                SHStrDupW, SIATTRIBFLAGS_ALLITEMS, SIATTRIBFLAGS_OR, SID_STopLevelBrowser,
                SIGDN_FILESYSPATH,
            },
            WindowsAndMessaging::GetForegroundWindow,
        },
    },
    core::{
        AgileReference, BOOL, Error, GUID, HRESULT, IUnknown, Interface, PCWSTR, PWSTR, Ref,
        Result, implement,
    },
};

pub const CONVERT_CLSID: GUID = GUID::from_u128(0x2a58d248_1c54_4f95_991b_b60954ca4221);
/// Undo is a child of the Flip menu now, not a registered verb; this stays as its canonical-name identity.
pub const UNDO_CLSID: GUID = GUID::from_u128(0x9c668e78_06b6_4b45_8b2a_5976eaa3fa39);
// Leave most of the 50 ms menu budget for Shell selection extraction and dispatch.
const PROBE_WAIT: Duration = Duration::from_millis(20);
// Windows extended paths allow 32,767 UTF-16 code units; reserve one more for NUL.
const MODULE_PATH_BUFFER_CHARS: usize = 32_768;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static LOCKS: AtomicUsize = AtomicUsize::new(0);

struct Lifetime;
impl Lifetime {
    fn new() -> Self {
        LIVE.fetch_add(1, Ordering::SeqCst);
        Self
    }
}
impl Drop for Lifetime {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

struct ProbeJob {
    module: HMODULE,
    task: Box<dyn FnOnce() + Send>,
}
type ProbeTask = Box<dyn FnOnce() + Send>;

/// One probe in flight per command: a newer selection replaces any probe still waiting its turn
/// (its work is for a selection nobody will read), and the single worker thread runs what is left.
/// The probe already running can't be stopped, so it finishes first.
#[derive(Default)]
struct ProbeQueue {
    state: Mutex<ProbeQueueState>,
}
#[derive(Default)]
struct ProbeQueueState {
    worker_running: bool,
    waiting: Option<ProbeTask>,
}
impl ProbeQueue {
    /// Queues `task`, dropping an older waiting one, and calls `start_worker` with the drain loop when no
    /// worker is running. If the worker can't start, the queue is left empty and the error is returned.
    fn submit<E>(
        self: &Arc<Self>,
        task: ProbeTask,
        start_worker: impl FnOnce(ProbeTask) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let (superseded, must_start) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let superseded = state.waiting.replace(task);
            let must_start = !state.worker_running;
            state.worker_running = true;
            (superseded, must_start)
        };
        // Dropped outside the lock: a task owns an `AgileReference` whose release can take time.
        drop(superseded);
        if !must_start {
            return Ok(());
        }
        let queue = self.clone();
        let started = start_worker(Box::new(move || queue.drain()));
        if started.is_err() {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.worker_running = false;
            state.waiting = None;
        }
        started
    }
    /// Runs waiting tasks, newest only, until none is left.
    fn drain(&self) {
        loop {
            let task = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                match state.waiting.take() {
                    Some(task) => task,
                    None => {
                        state.worker_running = false;
                        return;
                    }
                }
            };
            // A panicking task must not leave `worker_running` set forever.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
        }
    }
}

struct Apartment;
impl Apartment {
    fn new() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}
unsafe extern "system" fn run_probe(raw: *mut c_void) -> u32 {
    let ProbeJob { module, task } = *unsafe { Box::from_raw(raw.cast::<ProbeJob>()) };
    // Keep the module loaded through the native thread's final instruction.
    // Dropping a Rust thread closure's counter alone would leave an unload race
    // in its return/cleanup code after DllCanUnloadNow observes zero workers.
    // Contain task panics at the Explorer DLL boundary; they have no caller to report to.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
    unsafe { FreeLibraryAndExitThread(module, 0) }
}
fn spawn_probe(task: impl FnOnce() + Send + 'static) -> Result<()> {
    let mut module = HMODULE::default();
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            PCWSTR(DllGetClassObject as *const () as *const u16),
            &mut module,
        )?;
    }
    let job = Box::into_raw(Box::new(ProbeJob {
        module,
        task: Box::new(task),
    }));
    match unsafe {
        CreateThread(
            None,
            0,
            Some(run_probe),
            Some(job.cast()),
            THREAD_CREATION_FLAGS(0),
            None,
        )
    } {
        Ok(thread) => {
            unsafe {
                CloseHandle(thread)?;
            }
            Ok(())
        }
        Err(error) => {
            unsafe {
                drop(Box::from_raw(job));
                // A failed spawn has no worker to own this module reference; a
                // failed release may leak it, but cannot unload active code.
                let _ = FreeLibrary(module);
            }
            Err(error)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Menu,
    Convert(Format),
    Smaller,
    /// "Remove location and camera info": rewrites a JPEG, PNG, or WebP in place without re-encoding it.
    StripInfo,
    /// "Remove audio": saves a copy of a video without its sound beside it, without re-encoding.
    RemoveAudio,
    /// A lossy target from `Availability::more`, listed after the normal formats under a label that says
    /// what it drops (`lossy_title`).
    ConvertMore(Format),
    Undo,
}

/// What each lossy target drops, shown in its label ("MP3 (audio only)"). One entry per format that
/// `plan::more_targets` can return: the audio targets drop the picture, GIF drops the sound, and an
/// animated GIF's video targets turn a loop into a video. Explorer allows one submenu level under Flip
/// (Microsoft Learn, IExplorerCommand::EnumSubCommands), so these sit in Flip's own flyout.
const LOSSY_DROPS: &[(Format, &str)] = &[
    (Format::Mp3, "audio only"),
    (Format::Wav, "audio only"),
    (Format::Flac, "audio only"),
    (Format::Gif, "no sound"),
    (Format::Mp4, "video"),
    (Format::Webm, "video"),
];

fn title(action: Action) -> String {
    match action {
        Action::Menu => "Flip".into(),
        Action::Convert(f) => f.extension().to_ascii_uppercase(),
        Action::ConvertMore(f) => lossy_title(f),
        Action::Smaller => "Smaller".into(),
        Action::StripInfo => "Remove location and camera info".into(),
        Action::RemoveAudio => "Remove audio".into(),
        Action::Undo => "Undo conversion".into(),
    }
}

/// "MP3 (audio only)"; a format missing from `LOSSY_DROPS` gets its bare name.
fn lossy_title(format: Format) -> String {
    let name = format.extension().to_ascii_uppercase();
    match LOSSY_DROPS.iter().find(|(f, _)| *f == format) {
        Some((_, drops)) => format!("{name} ({drops})"),
        None => name,
    }
}

/// What Flip's flyout lists for `a`, in menu order: the formats, the labeled lossy targets, Smaller, Remove
/// location and camera info (photos) or Remove audio (videos), then Undo; an empty list hides Flip. Nothing about Flip itself is listed: a context
/// menu's items apply to the clicked object (Microsoft Learn, Win32 "Menus"), so the About card opens from the
/// Start menu's "Flip" shortcut instead (`scripts/install.ps1`).
fn submenu_actions(a: &Availability) -> Vec<Action> {
    let mut actions: Vec<_> = a.targets.iter().copied().map(Action::Convert).collect();
    actions.extend(a.more.iter().copied().map(Action::ConvertMore));
    if a.smaller {
        actions.push(Action::Smaller);
    }
    if a.strip {
        actions.push(Action::StripInfo);
    }
    if a.mute {
        actions.push(Action::RemoveAudio);
    }
    if a.undo {
        actions.push(Action::Undo);
    }
    actions
}

/// The Flip item's state. While the probe is pending it falls back to the extension guess, so a
/// selection with nothing to offer never gets an empty "Flip" flyout.
fn menu_state(availability: Option<&Availability>, paths: &[PathBuf]) -> u32 {
    match availability {
        Some(a) => command_state(Action::Menu, Some(a)),
        None => command_state(Action::Menu, Some(&plan::guess(paths))),
    }
}

// A pending probe is distinct from a completed, unavailable selection.
fn command_state(action: Action, availability: Option<&Availability>) -> u32 {
    let Some(a) = availability else {
        return ECS_ENABLED.0 as u32;
    };
    let available = match action {
        Action::Menu => !submenu_actions(a).is_empty(),
        Action::Undo => a.undo,
        Action::Convert(f) => a.targets.contains(&f),
        Action::ConvertMore(f) => a.more.contains(&f),
        Action::Smaller => a.smaller,
        Action::StripInfo => a.strip,
        Action::RemoveAudio => a.mute,
    };
    if available { ECS_ENABLED } else { ECS_HIDDEN }.0 as u32
}

struct Probe {
    paths: Vec<PathBuf>,
    selection: Option<IShellItemArray>,
    value: Arc<Mutex<Option<Availability>>>,
}

#[implement(IExplorerCommand, IObjectWithSite)]
struct ShellCommand {
    action: Action,
    selection: RefCell<Option<IShellItemArray>>,
    owner: Cell<usize>,
    site: RefCell<Option<IUnknown>>,
    probe: RefCell<Option<Probe>>,
    probes: Arc<ProbeQueue>,
    /// Set on the items of a flyout: what the parent listed them from. An item is only ever created for
    /// something on that list, so it stays enabled instead of re-reading a probe that may have finished
    /// differently since (which left empty submenus).
    listed: Option<Availability>,
    _life: Lifetime,
}
impl ShellCommand {
    /// Whether `format` is the first labeled lossy item of a flyout that also lists normal formats.
    fn starts_labeled_group(&self, format: Format) -> bool {
        self.listed
            .as_ref()
            .is_some_and(|a| !a.targets.is_empty() && a.more.first() == Some(&format))
    }
    fn new(action: Action, selection: Option<IShellItemArray>, owner: usize) -> Self {
        Self {
            action,
            selection: RefCell::new(selection),
            owner: Cell::new(owner),
            site: RefCell::new(None),
            probe: RefCell::new(None),
            probes: Arc::default(),
            listed: None,
            _life: Lifetime::new(),
        }
    }
    fn availability(
        &self,
        paths: &[PathBuf],
        items: Option<&IShellItemArray>,
    ) -> Option<Availability> {
        let stale = self.probe.borrow().as_ref().is_none_or(|p| {
            p.paths != paths
                || (items.is_some()
                    && p.selection.as_ref().map(Interface::as_raw) != items.map(Interface::as_raw))
        });
        if stale {
            let value = Arc::new(Mutex::new(None));
            let output = value.clone();
            let sample: Vec<_> = paths.iter().take(SAMPLE_LIMIT).cloned().collect();
            let more_expected = items
                .is_some_and(|i| unsafe { i.GetCount().is_ok_and(|n| n as usize > SAMPLE_LIMIT) });
            // AgileReference owns marshaling and releases it correctly if thread
            // creation, apartment initialization, or interface resolution fails.
            let more = if more_expected {
                items.and_then(|i| AgileReference::new(i).ok())
            } else {
                None
            };
            let (done, ready) = std::sync::mpsc::sync_channel(1);
            let life = Lifetime::new();
            let task: ProbeTask = Box::new(move || {
                let _life = life;
                let options = StoreOptions {
                    root: std::env::var_os("FLIP_UNDO_ROOT").map(PathBuf::from),
                    ..Default::default()
                };
                // GetAttributes may sample unless ALLITEMS is set. Validate
                // the rest of a large selection on this worker, with the same
                // bounded UI wait as detection and undo lookup.
                let apartment = if more_expected {
                    Apartment::new().ok()
                } else {
                    None
                };
                let full = if apartment.is_some() {
                    more.as_ref().and_then(|m| m.resolve().ok())
                } else {
                    None
                };
                let valid = !more_expected
                    || full.as_ref().is_some_and(|items| unsafe {
                        items
                            .GetAttributes(SIATTRIBFLAGS_OR | SIATTRIBFLAGS_ALLITEMS, SFGAO_FOLDER)
                            .is_ok_and(|attributes| attributes.0 & SFGAO_FOLDER.0 == 0)
                    });
                let mut result = if valid {
                    intersect(sample.iter().map(|path| {
                        plan::detect(path)
                            .map(plan::availability)
                            .unwrap_or_default()
                    }))
                } else {
                    Availability::default()
                };
                // Target policy samples 32 files; undo visibility considers
                // every selected file without blocking Explorer on the scan.
                if valid {
                    result.undo = sample
                        .iter()
                        .any(|p| undo::can_undo(p, &options).unwrap_or(false));
                }
                if valid && !result.undo && more_expected {
                    result.undo = full
                        .as_ref()
                        .and_then(|items| selected(Some(items), u32::MAX as usize).ok())
                        .is_some_and(|paths| {
                            paths
                                .iter()
                                .skip(SAMPLE_LIMIT)
                                .any(|p| undo::can_undo(p, &options).unwrap_or(false))
                        });
                }
                // Release all marshaled references before shutting down the worker apartment.
                drop(full);
                drop(more);
                drop(apartment);
                if let Ok(mut out) = output.lock() {
                    *out = Some(result);
                }
                // The UI may have stopped waiting; the availability result is already stored.
                let _ = done.send(());
            });
            let spawned = self.probes.submit(task, spawn_probe);
            if spawned.is_err() {
                *value.lock().unwrap() = Some(Availability::default());
            }
            *self.probe.borrow_mut() = Some(Probe {
                paths: paths.to_vec(),
                selection: items.cloned(),
                value,
            });
            // Local files normally complete immediately. Only the first query waits,
            // with a hard 20 ms budget; later menu methods only read the result.
            if spawned.is_ok() {
                // Timeout or disconnect leaves the optimistic pending menu state intact.
                let _ = ready.recv_timeout(PROBE_WAIT);
            }
        }
        self.probe
            .borrow()
            .as_ref()
            .and_then(|p| p.value.lock().ok()?.clone())
    }
    fn remember(&self, items: Option<&IShellItemArray>) -> Option<IShellItemArray> {
        if let Some(items) = items {
            *self.selection.borrow_mut() = Some(items.clone());
        }
        self.selection.borrow().clone()
    }
}

fn selected(items: Option<&IShellItemArray>, limit: usize) -> Result<Vec<PathBuf>> {
    let Some(items) = items else {
        return Ok(Vec::new());
    };
    let mut paths = Vec::new();
    unsafe {
        let count = items.GetCount()?;
        // A full attribute scan of a larger selection runs on the probe worker.
        let flags = if count as usize <= limit {
            SIATTRIBFLAGS_OR | SIATTRIBFLAGS_ALLITEMS
        } else {
            SIATTRIBFLAGS_OR
        };
        let attributes = items.GetAttributes(flags, SFGAO_FOLDER)?;
        if attributes.0 & SFGAO_FOLDER.0 != 0 {
            return Ok(paths);
        }
        for i in 0..count.min(limit as u32) {
            let item = items.GetItemAt(i)?;
            let flags = item.GetAttributes(SFGAO_FOLDER | SFGAO_FILESYSTEM)?;
            // A mixed selection containing a folder hides the entire command.
            if flags.0 & SFGAO_FOLDER.0 != 0 || flags.0 & SFGAO_FILESYSTEM.0 == 0 {
                return Ok(Vec::new());
            }
            let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = PathBuf::from(OsString::from_wide(name.as_wide()));
            CoTaskMemFree(Some(name.0.cast()));
            paths.push(path);
        }
    }
    Ok(paths)
}

fn text(value: &str) -> Result<PWSTR> {
    let value: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    unsafe { SHStrDupW(PCWSTR(value.as_ptr())) }
}

// These offsets are published identities and must never change.
fn canonical_offset(format: Format) -> u128 {
    match format {
        Format::Webp => 0,
        Format::Jpg => 1,
        Format::Png => 2,
        Format::Avif => 3,
        Format::Gif => 4,
        Format::Mp4 => 5,
        Format::Mov => 6,
        Format::Webm => 7,
        Format::Mkv => 8,
        Format::Mp3 => 9,
        Format::M4a => 10,
        Format::Wav => 11,
        Format::Flac => 12,
        Format::Opus => 13,
        Format::Txt => 14,
        Format::Html => 15,
        Format::Md => 16,
    }
}

impl IExplorerCommand_Impl for ShellCommand_Impl {
    fn GetTitle(&self, items: Ref<IShellItemArray>) -> Result<PWSTR> {
        self.remember(items.as_ref());
        text(&title(self.action))
    }
    fn GetIcon(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        // Only the top-level Flip entry gets the logo, like other apps' menus; its items stay text.
        // The shell reads "path,index": the first icon resource embedded in flipw.exe by gui/build.rs.
        match self.action {
            Action::Menu => text(&format!("{},0", card_path()?.display())),
            _ => Err(E_NOTIMPL.into()),
        }
    }
    fn GetToolTip(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(match self.action {
            Action::Menu => CONVERT_CLSID,
            Action::Undo => UNDO_CLSID,
            Action::Convert(f) => {
                GUID::from_u128(0x2a58d248_1c54_4f95_991b_b60954ca4300 + canonical_offset(f))
            }
            Action::Smaller => GUID::from_u128(0x2a58d248_1c54_4f95_991b_b60954ca4400),
            Action::StripInfo => GUID::from_u128(0x2a58d248_1c54_4f95_991b_b60954ca4500),
            Action::RemoveAudio => GUID::from_u128(0x2a58d248_1c54_4f95_991b_b60954ca4800),
            // ...ca4700 was "About Flip…", which left the menu; it stays retired so no other item reuses it.
            Action::ConvertMore(f) => {
                GUID::from_u128(0x2a58d248_1c54_4f95_991b_b60954ca4600 + canonical_offset(f))
            }
        })
    }
    fn GetState(&self, items: Ref<IShellItemArray>, _: BOOL) -> Result<u32> {
        if self.listed.is_some() {
            return Ok(ECS_ENABLED.0 as u32);
        }
        let items = self.remember(items.as_ref());
        let paths = selected(items.as_ref(), SAMPLE_LIMIT)?;
        if paths.is_empty() {
            return Ok(ECS_HIDDEN.0 as u32);
        }
        let a = self.availability(&paths, items.as_ref());
        Ok(menu_state(a.as_ref(), &paths))
    }

    fn Invoke(&self, items: Ref<IShellItemArray>, _: Ref<IBindCtx>) -> Result<()> {
        let items = self.remember(items.as_ref());
        let paths = selected(items.as_ref(), u32::MAX as usize)?;
        if paths.is_empty() {
            return Err(E_INVALIDARG.into());
        }
        // The card validates the full selection. Never start another probe here:
        // a slow disk must not turn an enabled menu click into a silent failure.
        let mut process = Process::new(card_path()?);
        match self.action {
            // The card decides from the file whether a target is a normal or a "more" one.
            Action::Convert(f) | Action::ConvertMore(f) => {
                process.args(["convert", "--to", f.extension()]);
            }
            Action::Smaller => {
                process.args(["convert", "--to", "same", "--smaller"]);
            }
            Action::StripInfo => {
                process.args(["convert", "--to", "same", "--strip"]);
            }
            Action::RemoveAudio => {
                process.args(["convert", "--to", "same", "--no-audio"]);
            }
            Action::Undo => {
                process.arg("undo");
            }
            _ => return Err(E_NOTIMPL.into()),
        }
        let owner = if self.owner.get() == 0 {
            unsafe { GetForegroundWindow().0 as usize }
        } else {
            self.owner.get()
        };
        if owner != 0 {
            process.arg("--owner").arg(owner.to_string());
        }
        process
            .arg("--")
            .args(paths)
            .creation_flags(CREATE_NO_WINDOW.0);
        process.spawn().map_err(Error::from)?;
        Ok(())
    }
    fn GetFlags(&self) -> Result<u32> {
        Ok(match self.action {
            Action::Menu => ECF_HASSUBCOMMANDS,
            Action::Smaller | Action::StripInfo | Action::RemoveAudio | Action::Undo => {
                ECF_SEPARATORBEFORE
            }
            // A rule between the normal formats and the first labeled one.
            Action::ConvertMore(f) if self.starts_labeled_group(f) => ECF_SEPARATORBEFORE,
            _ => ECF_DEFAULT,
        }
        .0 as u32)
    }
    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        if self.action != Action::Menu {
            return Err(E_NOTIMPL.into());
        }
        let selection = self.selection.borrow().clone();
        let paths = selected(selection.as_ref(), SAMPLE_LIMIT)?;
        let a = self
            .availability(&paths, selection.as_ref())
            .unwrap_or_else(|| plan::guess(&paths));
        let actions = submenu_actions(&a);
        let commands = actions
            .into_iter()
            .map(|action| {
                let mut command = ShellCommand::new(action, selection.clone(), self.owner.get());
                command.listed = Some(a.clone());
                command.into()
            })
            .collect();
        Ok(Commands {
            commands,
            position: Cell::new(0),
            _life: Lifetime::new(),
        }
        .into())
    }
}
impl IObjectWithSite_Impl for ShellCommand_Impl {
    fn SetSite(&self, site: Ref<IUnknown>) -> Result<()> {
        self.owner.set(
            site.as_ref()
                .and_then(|s| unsafe {
                    IUnknown_GetWindow(s).ok().or_else(|| {
                        IUnknown_QueryService::<_, IOleWindow>(s, &SID_STopLevelBrowser)
                            .and_then(|browser| browser.GetWindow())
                            .ok()
                    })
                })
                .map_or(0, |h| h.0 as usize),
        );
        *self.site.borrow_mut() = site.as_ref().cloned();
        Ok(())
    }
    fn GetSite(&self, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if iid.is_null() || out.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *out = ptr::null_mut();
        }
        match self.site.borrow().as_ref() {
            Some(site) => unsafe { site.query(iid, out).ok() },
            None => Err(E_FAIL.into()),
        }
    }
}

#[implement(IEnumExplorerCommand)]
struct Commands {
    commands: Vec<IExplorerCommand>,
    position: Cell<usize>,
    _life: Lifetime,
}
impl IEnumExplorerCommand_Impl for Commands_Impl {
    fn Next(&self, count: u32, out: *mut Option<IExplorerCommand>, fetched: *mut u32) -> HRESULT {
        if out.is_null() || (count != 1 && fetched.is_null()) {
            return E_POINTER;
        }
        let start = self.position.get();
        let n = (count as usize).min(self.commands.len().saturating_sub(start));
        unsafe {
            for i in 0..count as usize {
                ptr::write(
                    out.add(i),
                    if i < n {
                        Some(self.commands[start + i].clone())
                    } else {
                        None
                    },
                );
            }
            if !fetched.is_null() {
                *fetched = n as u32;
            }
        }
        self.position.set(start + n);
        if n == count as usize { S_OK } else { S_FALSE }
    }
    fn Skip(&self, count: u32) -> Result<()> {
        let available = self.commands.len().saturating_sub(self.position.get());
        self.position
            .set(self.position.get() + available.min(count as usize));
        if count as usize <= available {
            Ok(())
        } else {
            Err(Error::from_hresult(S_FALSE))
        }
    }
    fn Reset(&self) -> Result<()> {
        self.position.set(0);
        Ok(())
    }
    fn Clone(&self) -> Result<IEnumExplorerCommand> {
        Ok(Commands {
            commands: self.commands.clone(),
            position: Cell::new(self.position.get()),
            _life: Lifetime::new(),
        }
        .into())
    }
}

#[implement(IClassFactory)]
struct Factory {
    action: Action,
    _life: Lifetime,
}
impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        if iid.is_null() || out.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *out = ptr::null_mut();
        }
        if !outer.is_null() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let command: IExplorerCommand = ShellCommand::new(self.action, None, 0).into();
        unsafe { command.query(iid, out).ok() }
    }
    fn LockServer(&self, lock: BOOL) -> Result<()> {
        if lock.as_bool() {
            LOCKS.fetch_add(1, Ordering::SeqCst);
        } else {
            // A redundant unlock must not wrap the unload count below zero.
            let _ = LOCKS.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        }
        Ok(())
    }
}

fn card_path() -> Result<PathBuf> {
    let mut module = HMODULE::default();
    let mut path = vec![0u16; MODULE_PATH_BUFFER_CHARS];
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(DllGetClassObject as *const () as *const u16),
            &mut module,
        )?;
        let len = GetModuleFileNameW(Some(module), &mut path) as usize;
        if len == 0 || len >= path.len() {
            return Err(Error::from_thread());
        }
        Ok(PathBuf::from(OsString::from_wide(&path[..len])).with_file_name("flipw.exe"))
    }
}

/// # Safety
/// COM supplies readable GUIDs and a writable interface pointer.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if clsid.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    unsafe {
        *out = ptr::null_mut();
        let action = if *clsid == CONVERT_CLSID {
            Action::Menu
        } else {
            return CLASS_E_CLASSNOTAVAILABLE;
        };
        let factory: IClassFactory = Factory {
            action,
            _life: Lifetime::new(),
        }
        .into();
        factory.query(iid, out)
    }
}
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if LIVE.load(Ordering::SeqCst) == 0 && LOCKS.load(Ordering::SeqCst) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}
#[cfg(test)]
mod tests;
