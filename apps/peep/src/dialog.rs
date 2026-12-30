//! Reads the selection in a common Open or Save file dialog (the Windows 11 "Open" window that
//! Edge, Claude, and most apps show). These dialogs run inside the calling app, so `IShellWindows` doesn't
//! list them; this module finds the selection through UI Automation instead, and the folder from the
//! address bar.
//!
//! Every step fails safe: when the folder or an item's path can't be worked out, `selection` gives
//! nothing and Peep leaves Space to the dialog.
//!
//! The same reader serves an Explorer window that `IShellWindows` doesn't list (it can come up empty for a few
//! seconds around an Explorer restart): there the folder comes from the tab window's text instead
//! (`DialogView::explorer`).

use crate::{
    explorer::{Selection, display_name},
    hook::class_of,
};
use std::{
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        System::{Com::CLSCTX_INPROC_SERVER, Variant::VARIANT},
        UI::{
            Accessibility::{
                CUIAutomation, IUIAutomation, IUIAutomationCondition, IUIAutomationElement, IUIAutomationElementArray,
                TreeScope_Descendants, UIA_ControlTypePropertyId, UIA_HasKeyboardFocusPropertyId, UIA_ListItemControlTypeId,
                UIA_PROPERTY_ID, UIA_SelectionItemIsSelectedPropertyId,
            },
            Shell::{
                FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_DocumentsLibrary, FOLDERID_Downloads, FOLDERID_Music,
                FOLDERID_MusicLibrary, FOLDERID_Pictures, FOLDERID_PicturesLibrary, FOLDERID_Profile, FOLDERID_Videos,
                FOLDERID_VideosLibrary, IShellItem, KF_FLAG_DEFAULT, SHGetKnownFolderItem, SIGDN_FILESYSPATH,
                SIGDN_NORMALDISPLAY,
            },
            WindowsAndMessaging::{EnumChildWindows, FindWindowExW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_GETTEXT},
        },
    },
    core::{BOOL, GUID, PCWSTR, Result, w},
};

/// The window that holds the address bar's toolbar. Both class names were measured on Edge's and Claude's dialogs.
const ADDRESS_PARENT_CLASS: &str = "Breadcrumb Parent";
/// The address bar's toolbar; its window text is `Address: <location>`.
const ADDRESS_TOOLBAR_CLASS: PCWSTR = w!("ToolbarWindow32");
/// Separates the localized "Address" label from the location in the toolbar's text.
const ADDRESS_LABEL_END: &str = ": ";
/// A path can run to 32,767 UTF-16 units; leave room for that plus the label.
const ADDRESS_TEXT_UNITS: usize = 33_000;
/// How long a cross-process text read may block the preview before Peep gives up on the dialog.
const TEXT_READ_TIMEOUT_MS: u32 = 100;
/// How long the dialog's file-system lookups (the folder check and finding each selected name) may take before
/// Peep gives up and leaves Space to the dialog. A chosen budget: on a local disk they take well under a
/// millisecond; on a dead network share one can block for tens of seconds, and the UI thread must not.
const LOOKUP_BUDGET: Duration = Duration::from_millis(250);

/// A known folder and, for the four with one, its library: the address bar shows these by display name.
const KNOWN_FOLDERS: [(GUID, Option<GUID>); 7] = [
    (FOLDERID_Profile, None),
    (FOLDERID_Desktop, None),
    (FOLDERID_Documents, Some(FOLDERID_DocumentsLibrary)),
    (FOLDERID_Downloads, None),
    (FOLDERID_Pictures, Some(FOLDERID_PicturesLibrary)),
    (FOLDERID_Music, Some(FOLDERID_MusicLibrary)),
    (FOLDERID_Videos, Some(FOLDERID_VideosLibrary)),
];

// ---- pure parts ----

/// The location in the address bar's text: everything after the first ": ", so the localized label doesn't matter.
fn parse_address(text: &str) -> Option<&str> {
    let (_, location) = text.split_once(ADDRESS_LABEL_END)?;
    let location = location.trim();
    (!location.is_empty()).then_some(location)
}

/// The folder whose display name is `name`. Library names resolve to the library's folder. Case is ignored;
/// two different folders with one name give nothing.
fn choose_known_folder(name: &str, known: &[(String, PathBuf)]) -> Option<PathBuf> {
    let mut found: Option<&PathBuf> = None;
    for (display, path) in known {
        if display.to_lowercase() == name.to_lowercase() {
            match found {
                Some(other) if other != path => return None,
                _ => found = Some(path),
            }
        }
    }
    found.cloned()
}

/// The entry `name` stands for: an exact match, else the only entry whose file stem equals it (the dialog hides
/// extensions). Zero or several stem matches give nothing. Windows names ignore case.
fn resolve_name(name: &str, entries: &[String]) -> Option<String> {
    let same = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
    if let Some(exact) = entries.iter().find(|entry| same(entry, name)) {
        return Some(exact.clone());
    }
    let mut stems =
        entries.iter().filter(|entry| Path::new(entry).file_stem().is_some_and(|stem| same(&stem.to_string_lossy(), name)));
    let only = stems.next()?;
    stems.next().is_none().then(|| only.clone())
}

/// The location an Explorer tab window's text names: on Windows 11 it is the folder's path, or a known folder's
/// display name (measured on a desktop PC, 2026-11-16: `ShellTabWindowClass` reads `D:\windowsill\gui\samples`).
fn parse_tab_text(text: &str) -> Option<&str> {
    let location = text.trim();
    (!location.is_empty()).then_some(location)
}

/// The folder a location shows: a real path, or a known folder's display name. Anything else (a bare folder name,
/// "This PC") gives nothing.
fn location_folder<'a>(location: &str, known: impl FnOnce() -> &'a [(String, PathBuf)]) -> Option<PathBuf> {
    let path = Path::new(location);
    if path.is_absolute() {
        return path.is_dir().then(|| path.to_path_buf());
    }
    choose_known_folder(location, known())
}

/// The file in `folder` that a dialog item named `name` stands for.
fn locate(folder: &Path, name: &str) -> Option<PathBuf> {
    let direct = folder.join(name);
    if direct.exists() {
        return Some(direct);
    }
    let entries: Vec<String> =
        std::fs::read_dir(folder).ok()?.filter_map(|entry| entry.ok()?.file_name().into_string().ok()).collect();
    resolve_name(name, &entries).map(|entry| folder.join(entry))
}

/// The selection in the `location` folder, from the names the list shows. Touches the file system, so it runs on a
/// worker (`lookup_off_ui_thread`). None when the location isn't a folder Peep can read.
fn resolve(location: &str, selected: &[String], focused: Option<&str>, known: &'static [(String, PathBuf)]) -> Option<Selection> {
    let folder = location_folder(location, || known)?;
    let mut selection = Selection::default();
    selection.items.extend(selected.iter().filter_map(|name| locate(&folder, name)));
    selection.focused = focused.and_then(|name| locate(&folder, name));
    Some(selection)
}

/// True while a lookup's worker is still running. A worker stuck on a dead share can't be cancelled, so a new
/// lookup fails at once instead of starting another thread behind it.
static LOOKUP_RUNNING: AtomicBool = AtomicBool::new(false);

/// Runs `job` on a worker and waits up to `LOOKUP_BUDGET` for it. None if it timed out, couldn't start, or the
/// previous lookup is still stuck: the caller then leaves Space to the dialog, as for any dialog it can't read.
fn lookup_off_ui_thread(job: impl FnOnce() -> Option<Selection> + Send + 'static) -> Option<Selection> {
    if LOOKUP_RUNNING.swap(true, Ordering::AcqRel) {
        return None;
    }
    let (send, receive) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("peep-dialog-lookup".into()).spawn(move || {
        let found = job();
        LOOKUP_RUNNING.store(false, Ordering::Release);
        // The receiver is gone when the lookup timed out; the result is no longer wanted.
        let _ = send.send(found);
    });
    if spawned.is_err() {
        LOOKUP_RUNNING.store(false, Ordering::Release);
        return None;
    }
    receive.recv_timeout(LOOKUP_BUDGET).ok().flatten()
}

// ---- Win32 wrappers ----

/// `WM_GETTEXT` of a window in another process. A plain `GetWindowText` doesn't read other apps' controls.
fn window_text(hwnd: HWND) -> Option<String> {
    let mut buffer = vec![0u16; ADDRESS_TEXT_UNITS];
    let mut copied = 0usize;
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_GETTEXT,
            WPARAM(buffer.len()),
            LPARAM(buffer.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG,
            TEXT_READ_TIMEOUT_MS,
            Some(&mut copied),
        )
    };
    (sent.0 != 0).then(|| String::from_utf16_lossy(&buffer[..copied.min(buffer.len())]))
}

struct ClassSearch {
    class: &'static str,
    found: Option<HWND>,
}

unsafe extern "system" fn match_class(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // Safety: `lparam` is the `ClassSearch` that `find_descendant` keeps alive during the call.
    let search = unsafe { &mut *(lparam.0 as *mut ClassSearch) };
    if class_of(hwnd) == search.class {
        search.found = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

/// The first window of `class` anywhere below `root`.
fn find_descendant(root: HWND, class: &'static str) -> Option<HWND> {
    let mut search = ClassSearch { class, found: None };
    // EnumChildWindows reports false when the callback stops it early, so its result says nothing here.
    let _ = unsafe { EnumChildWindows(Some(root), Some(match_class), LPARAM(&mut search as *mut _ as isize)) };
    search.found
}

/// The address bar's text (`Address: <location>`) of the dialog `window`.
fn address_text(window: HWND) -> Option<String> {
    let parent = find_descendant(window, ADDRESS_PARENT_CLASS)?;
    let mut previous = None;
    while let Ok(toolbar) = unsafe { FindWindowExW(Some(parent), previous, ADDRESS_TOOLBAR_CLASS, PCWSTR::null()) } {
        if let Some(text) = window_text(toolbar).filter(|text| parse_address(text).is_some()) {
            return Some(text);
        }
        previous = Some(toolbar);
    }
    None
}

/// Display names and paths of the known folders, read once: they don't change while Peep runs.
fn known_folders() -> &'static [(String, PathBuf)] {
    static KNOWN: OnceLock<Vec<(String, PathBuf)>> = OnceLock::new();
    KNOWN.get_or_init(|| {
        let item = |id: &GUID| unsafe { SHGetKnownFolderItem::<IShellItem>(id, KF_FLAG_DEFAULT, None) }.ok();
        let mut known = Vec::new();
        for (folder, library) in &KNOWN_FOLDERS {
            let Some(folder) = item(folder) else { continue };
            let Some(path) = display_name(&folder, SIGDN_FILESYSPATH).map(PathBuf::from) else { continue };
            for shown in std::iter::once(Some(folder)).chain(library.iter().map(item)).flatten() {
                if let Some(name) = display_name(&shown, SIGDN_NORMALDISPLAY) {
                    known.push((name, path.clone()));
                }
            }
        }
        known
    })
}

// ---- the dialog ----

/// Where a list's folder is read from.
#[derive(Clone, Copy)]
enum Location {
    /// A file dialog's address bar.
    AddressBar,
    /// An Explorer tab window's own text, for a window `IShellWindows` doesn't list.
    ExplorerTab(HWND),
}

/// One Open or Save dialog's file list, or an Explorer folder read the same way.
#[derive(Clone)]
pub struct DialogView {
    pub window: HWND,
    pub list: HWND,
    location: Location,
    automation: IUIAutomation,
}

fn automation() -> Result<IUIAutomation> {
    unsafe { windows::Win32::System::Com::CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
}

impl DialogView {
    pub fn find(window: HWND, list: HWND) -> Result<DialogView> {
        Ok(DialogView { window, list, location: Location::AddressBar, automation: automation()? })
    }

    /// Explorer window `window` read through UI Automation, its folder from the tab window `tab` that holds `list`.
    pub fn explorer(window: HWND, list: HWND, tab: HWND) -> Result<DialogView> {
        Ok(DialogView { window, list, location: Location::ExplorerTab(tab), automation: automation()? })
    }

    /// The list's folder as text: a path or a known folder's display name.
    fn location_text(&self) -> Option<String> {
        match self.location {
            Location::AddressBar => address_text(self.window).and_then(|text| parse_address(&text).map(str::to_owned)),
            Location::ExplorerTab(tab) => window_text(tab).and_then(|text| parse_tab_text(&text).map(str::to_owned)),
        }
    }

    /// The folder came from an Explorer tab, not a file dialog's address bar.
    pub fn is_explorer(&self) -> bool {
        matches!(self.location, Location::ExplorerTab(_))
    }

    /// The list's items, or only those that also have `property` set.
    fn items_where(&self, property: Option<UIA_PROPERTY_ID>) -> Result<IUIAutomationCondition> {
        unsafe {
            let item = self
                .automation
                .CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ListItemControlTypeId.0))?;
            let Some(property) = property else { return Ok(item) };
            let flag = self.automation.CreatePropertyCondition(property, &VARIANT::from(true))?;
            self.automation.CreateAndCondition(&item, &flag)
        }
    }

    fn items(&self, property: Option<UIA_PROPERTY_ID>) -> Result<IUIAutomationElementArray> {
        unsafe {
            let root = self.automation.ElementFromHandle(self.list)?;
            root.FindAll(TreeScope_Descendants, &self.items_where(property)?)
        }
    }

    /// The selected items in the list's order, and the one with the focus rectangle. The list is virtualized, so
    /// only items near the view count; the selected and focused ones are always among them.
    ///
    /// The folder is read on every call (a dialog's user can change folders between previews). The UI Automation
    /// reads stay here, since their elements belong to this thread; the file-system lookups run on a worker.
    pub fn selection(&self) -> Result<Selection> {
        let Some(location) = self.location_text() else {
            crate::app::log("dialog: no folder text (address bar or Explorer tab)");
            return Err(windows::core::Error::empty());
        };
        let name_of = |item: &IUIAutomationElement| Some(unsafe { item.CurrentName() }.ok()?.to_string());
        let (selected, focused) = unsafe {
            let elements = self.items(Some(UIA_SelectionItemIsSelectedPropertyId))?;
            let mut selected = Vec::new();
            for i in 0..elements.Length()? {
                selected.extend(name_of(&elements.GetElement(i)?));
            }
            let focused = self.items(Some(UIA_HasKeyboardFocusPropertyId))?;
            let focused = if focused.Length()? > 0 { name_of(&focused.GetElement(0)?) } else { None };
            (selected, focused)
        };
        // Read here, where COM is set up: the worker only touches the file system.
        let known = known_folders();
        let lookup_location = location.clone();
        lookup_off_ui_thread(move || resolve(&lookup_location, &selected, focused.as_deref(), known)).ok_or_else(|| {
            crate::app::log(&format!("dialog: not a folder Peep can read, or reading it was too slow: {location}"));
            windows::core::Error::empty()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> Vec<(String, PathBuf)> {
        let entry = |name: &str, path: &str| (name.to_string(), PathBuf::from(path));
        vec![
            entry("Alex", r"C:\Users\alex"),
            entry("Documents", r"C:\Users\alex\Documents"),
            entry("Documents", r"C:\Users\alex\Documents"),
            entry("Downloads", r"C:\Users\alex\Downloads"),
        ]
    }

    #[test]
    fn address_text_gives_the_location_after_the_label() {
        assert_eq!(parse_address(r"Address: C:\Users\alex\dev\windowsill"), Some(r"C:\Users\alex\dev\windowsill"));
        assert_eq!(parse_address(r"Address: C:\"), Some(r"C:\"));
        assert_eq!(parse_address("Address: Downloads"), Some("Downloads"));
        // The label is localized; only the separator counts.
        assert_eq!(parse_address("Adresse : Documents"), Some("Documents"));
        assert_eq!(parse_address("Adresse: Documents"), Some("Documents"));
    }

    #[test]
    fn address_text_without_a_location_gives_nothing() {
        for text in ["", "Address", "Address:", "Address: ", "Address:   ", "No separator here"] {
            assert_eq!(parse_address(text), None, "{text:?}");
        }
    }

    #[test]
    fn known_folder_is_chosen_by_display_name_ignoring_case() {
        let known = known();
        assert_eq!(choose_known_folder("Downloads", &known), Some(PathBuf::from(r"C:\Users\alex\Downloads")));
        assert_eq!(choose_known_folder("aLeX", &known), Some(PathBuf::from(r"C:\Users\alex")));
        // A folder and its library share a name and a path: not ambiguous.
        assert_eq!(choose_known_folder("Documents", &known), Some(PathBuf::from(r"C:\Users\alex\Documents")));
    }

    #[test]
    fn unknown_or_ambiguous_known_folder_name_gives_nothing() {
        let mut known = known();
        assert_eq!(choose_known_folder("This PC", &known), None);
        assert_eq!(choose_known_folder("Quick access", &known), None);
        known.push(("Downloads".into(), PathBuf::from(r"D:\Downloads")));
        assert_eq!(choose_known_folder("Downloads", &known), None);
    }

    #[test]
    fn a_real_folder_path_is_used_as_it_is_and_a_missing_one_is_not() {
        let temp = std::env::temp_dir();
        let location = temp.display().to_string();
        assert_eq!(location_folder(&location, || panic!("a path needs no known folders")), Some(temp));
        assert_eq!(location_folder(r"C:\no\such\folder\peep-test", || &[]), None);
    }

    #[test]
    fn a_non_path_location_goes_through_the_known_folders() {
        let known = known();
        assert_eq!(location_folder("Downloads", || &known), Some(PathBuf::from(r"C:\Users\alex\Downloads")));
        assert_eq!(location_folder("This PC", || &known), None);
    }

    #[test]
    fn an_explorer_tab_text_is_its_location_and_only_a_path_or_known_folder_resolves() {
        let known = known();
        let temp = std::env::temp_dir();
        let text = format!("  {}  ", temp.display());
        assert_eq!(parse_tab_text(&text).and_then(|location| location_folder(location, || &known)), Some(temp));
        assert_eq!(
            parse_tab_text("Downloads").and_then(|location| location_folder(location, || &known)),
            Some(PathBuf::from(r"C:\Users\alex\Downloads"))
        );
        // A bare folder name (the title without the full-path option) can't be placed: Peep gives Space back.
        assert_eq!(parse_tab_text("samples").and_then(|location| location_folder(location, || &known)), None);
        for empty in ["", "   "] {
            assert_eq!(parse_tab_text(empty), None);
        }
    }

    fn entries(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn name_with_its_extension_matches_exactly() {
        let listing = entries(&["notes.txt", "notes.md", "plan.md"]);
        assert_eq!(resolve_name("notes.md", &listing), Some("notes.md".into()));
        assert_eq!(resolve_name("NOTES.MD", &listing), Some("notes.md".into()));
    }

    #[test]
    fn name_without_its_extension_matches_the_only_file_with_that_stem() {
        let listing = entries(&["notes.txt", "plan.md", "archive.tar.gz"]);
        assert_eq!(resolve_name("plan", &listing), Some("plan.md".into()));
        assert_eq!(resolve_name("archive.tar", &listing), Some("archive.tar.gz".into()));
    }

    #[test]
    fn name_shared_by_several_files_gives_nothing() {
        let listing = entries(&["notes.txt", "notes.md", "plan.md"]);
        assert_eq!(resolve_name("notes", &listing), None);
    }

    #[test]
    fn name_with_no_file_gives_nothing() {
        let listing = entries(&["notes.txt", "plan.md"]);
        assert_eq!(resolve_name("missing", &listing), None);
        assert_eq!(resolve_name("anything", &[]), None);
    }

    #[test]
    fn locate_finds_an_existing_name_and_a_hidden_extension_in_a_real_folder() {
        let folder = std::env::temp_dir().join(format!("peep-dialog-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("report.txt"), "").unwrap();
        std::fs::write(folder.join("memo.txt"), "").unwrap();
        std::fs::write(folder.join("memo.md"), "").unwrap();
        assert_eq!(locate(&folder, "report.txt"), Some(folder.join("report.txt")));
        assert_eq!(locate(&folder, "report"), Some(folder.join("report.txt")));
        assert_eq!(locate(&folder, "memo"), None);
        assert_eq!(locate(&folder, "nothing"), None);
        let names = ["report".to_string(), "nothing".to_string()];
        let known: &'static [(String, PathBuf)] = &[];
        let selection = resolve(&folder.display().to_string(), &names, Some("memo.md"), known).unwrap();
        assert_eq!(selection.items, vec![folder.join("report.txt")]);
        assert_eq!(selection.focused, Some(folder.join("memo.md")));
        assert!(resolve("nowhere", &names, None, known).is_none());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_slow_lookup_times_out_and_blocks_new_ones_until_it_ends() {
        let slow = lookup_off_ui_thread(|| {
            std::thread::sleep(LOOKUP_BUDGET * 3);
            Some(Selection::default())
        });
        assert!(slow.is_none(), "a lookup past the budget gives nothing");
        // The worker is still sleeping, so another lookup is refused without starting a thread.
        assert!(lookup_off_ui_thread(|| Some(Selection::default())).is_none());
        std::thread::sleep(LOOKUP_BUDGET * 4);
        assert!(lookup_off_ui_thread(|| Some(Selection::default())).is_some());
    }
}
