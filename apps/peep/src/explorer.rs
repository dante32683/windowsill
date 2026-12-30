//! Talks to one Explorer folder window: what's selected, moving the selection, opening a file the way
//! Explorer would, and where the selected item sits on screen.
//!
//! Opening goes through Explorer's own `ShellExecute`, so apps start as Explorer would start them.

use crate::hook::class_of;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, POINT, RECT, S_FALSE, S_OK},
        System::{
            Com::{CLSCTX_ALL, CLSCTX_INPROC_SERVER, CoCreateInstance, IBindCtx, IDispatch, IServiceProvider},
            Variant::VARIANT,
        },
        UI::{
            Accessibility::{
                CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, TreeScope_Descendants, UIA_ControlTypePropertyId,
                UIA_HasKeyboardFocusPropertyId, UIA_ListItemControlTypeId, UIA_SelectionItemIsSelectedPropertyId,
            },
            Input::KeyboardAndMouse::{VK_DOWN, VK_RIGHT, VK_UP},
            Shell::{
                IFolderView2, ILFindLastID, ILFree, IShellBrowser, IShellDispatch2, IShellFolderViewDual, IShellItem,
                IShellItemArray, IShellWindows, SHParseDisplayName, SID_STopLevelBrowser, SIGDN, SIGDN_FILESYSPATH,
                SIGDN_NORMALDISPLAY, SVGIO_ALLVIEW, SVGIO_BACKGROUND, SVGIO_FLAG_VIEWORDER, SVGIO_SELECTION, SVSI_DESELECTOTHERS,
                SVSI_ENSUREVISIBLE, SVSI_FOCUSED, SVSI_SELECT, SWC_DESKTOP, SWFO_NEEDDISPATCH, ShellWindows,
            },
            WindowsAndMessaging::GetParent,
        },
    },
    core::{BSTR, Interface, PCWSTR, Result},
};

#[derive(Clone)]
pub struct View {
    pub window: HWND,
    pub list: HWND,
    browser: IShellBrowser,
}

// Leave most of the 100 ms input budget for selection, icon lookup, and drawing.
const VIEW_LOOKUP_BUDGET: Duration = Duration::from_millis(30);
// One retry lets a newly opened Explorer tab register; leave two thirds of the budget for shell calls.
const VIEW_LOOKUP_ATTEMPTS: usize = 2;
const VIEW_LOOKUP_RETRY_DELAY: Duration = Duration::from_millis(10);
// A row scan should consume at most one display interval at 60 Hz.
const ROW_SCAN_BUDGET: Duration = Duration::from_millis(16);
// Shell item positions can vary by a few logical pixels within the same row.
const ROW_SLACK: i32 = 4;

/// The first item after `current` (before it when not `forward`), walking with `next` in the order the view shows
/// items, that sits in another row in the same column: the target of Down or Up.
fn row_target(
    current: i32,
    forward: bool,
    from: POINT,
    mut next: impl FnMut(i32) -> Option<i32>,
    mut position: impl FnMut(i32) -> Option<POINT>,
) -> Option<i32> {
    let started = Instant::now();
    let mut step = next(current);
    while let Some(i) = step
        && started.elapsed() < ROW_SCAN_BUDGET
    {
        if let Some(at) = position(i) {
            let below = at.y > from.y + ROW_SLACK && at.x >= from.x - ROW_SLACK;
            let above = at.y < from.y - ROW_SLACK && at.x <= from.x + ROW_SLACK;
            if forward && below || !forward && above {
                return Some(i);
            }
        }
        step = next(i);
    }
    None
}

/// The item shown just before or after `index` (`IFolderView2::GetVisibleItem`), or None at either end. Item
/// indices are not the order Explorer shows: an item it adds again, such as a file the preview card replaced, takes
/// the last index while it still shows in its sorted place, so stepping by index skipped or reversed the arrows.
fn visible_neighbor(view: &IFolderView2, index: i32, previous: bool, count: i32) -> Option<i32> {
    let mut found = -1;
    // GetVisibleItem returns S_FALSE past either end, which the wrapper's Result reads as success, so read the
    // HRESULT itself.
    // SAFETY: `view` is a live interface for the whole call, the vtable slot is GetVisibleItem's own signature, and
    // `found` outlives the call that writes it.
    let hr = unsafe { (Interface::vtable(view).GetVisibleItem)(Interface::as_raw(view), index, previous.into(), &mut found) };
    if hr == S_OK && (0..count).contains(&found) {
        Some(found)
    } else if hr == S_FALSE {
        None
    } else {
        index_neighbor(index, previous, count)
    }
}

#[derive(Default, PartialEq, Debug)]
pub struct Selection {
    /// Selected files and folders, in the order the view shows them.
    pub items: Vec<PathBuf>,
    /// Shell names that differ from the storage filename (for example, Recycle Bin `$R…` items).
    pub names: BTreeMap<PathBuf, String>,
    /// The item with the focus rectangle, where arrows move from.
    pub focused: Option<PathBuf>,
}

impl Selection {
    /// Adds a selected shell item, with its shell name when that differs from its file name; an item without a file
    /// path is left out.
    fn add(&mut self, item: &IShellItem) {
        let Some(path) = path_of(item) else { return };
        if let Some(name) = display_name(item, SIGDN_NORMALDISPLAY)
            .map(|shown| preview_name(&shown))
            .filter(|name| !name.is_empty() && *name != preview_card::name_of(&path))
        {
            self.names.insert(path.clone(), name);
        }
        self.items.push(path);
    }
}

/// Where an arrow moves Explorer's selection (`View::target`).
pub struct Target {
    /// The item's index in the folder view, for `View::select`.
    pub index: i32,
    /// The selection once the move is made; None when the item has no file path.
    pub selection: Option<Selection>,
}

/// The shell item's name in the form `kind` asks for (a file system path, a display name), if it has one.
pub fn display_name(item: &IShellItem, kind: SIGDN) -> Option<String> {
    unsafe {
        let name = item.GetDisplayName(kind).ok()?;
        let text = name.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(name.0 as *const _));
        text
    }
}

fn path_of(item: &IShellItem) -> Option<PathBuf> {
    display_name(item, SIGDN_FILESYSPATH).map(PathBuf::from)
}

/// Some namespace views return the full original path as their normal display name (Recycle Bin on Windows 11).
/// The title still names just the file or folder; a normal label, including a drive's friendly name, stays intact.
fn preview_name(shown: &str) -> String {
    let path = std::path::Path::new(shown);
    if path.is_absolute() { preview_card::name_of(path) } else { shown.to_owned() }
}

/// The tab that holds `list`: Explorer's tabs each have a ShellTabWindowClass window.
pub fn tab_of(list: HWND) -> Option<HWND> {
    let mut at = list;
    for _ in 0..8 {
        at = unsafe { GetParent(at).ok()? };
        if class_of(at) == "ShellTabWindowClass" {
            return Some(at);
        }
    }
    None
}

impl View {
    /// Finds the folder view that owns `list` inside Explorer window `window`.
    pub fn find(window: HWND, list: HWND) -> Result<View> {
        let tab = tab_of(list).unwrap_or(window);
        let mut seen = String::new();
        unsafe {
            let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)?;
            let started = Instant::now();
            for attempt in 0..VIEW_LOOKUP_ATTEMPTS {
                if attempt > 0 {
                    if started.elapsed() + VIEW_LOOKUP_RETRY_DELAY >= VIEW_LOOKUP_BUDGET {
                        break;
                    }
                    std::thread::sleep(VIEW_LOOKUP_RETRY_DELAY);
                }
                if started.elapsed() >= VIEW_LOOKUP_BUDGET {
                    break;
                }
                seen.clear();
                for i in 0..windows.Count()? {
                    if started.elapsed() >= VIEW_LOOKUP_BUDGET {
                        break;
                    }
                    let Ok(item) = windows.Item(&VARIANT::from(i)) else { continue };
                    let Ok(provider) = item.cast::<IServiceProvider>() else { continue };
                    let Ok(browser) = provider.QueryService::<IShellBrowser>(&SID_STopLevelBrowser) else { continue };
                    let Ok(h) = browser.GetWindow() else { continue };
                    seen.push_str(&format!(" {:x}", h.0 as isize));
                    if h == tab || h == window && tab == window {
                        return Ok(View { window, list, browser });
                    }
                }
            }
        }
        crate::app::log(&format!("no browser for tab {:x} window {:x}; browsers:{seen}", tab.0 as isize, window.0 as isize));
        Err(windows::core::Error::empty())
    }

    fn folder_view(&self) -> Result<IFolderView2> {
        unsafe { self.browser.QueryActiveShellView()?.cast() }
    }

    pub fn selection(&self) -> Result<Selection> {
        unsafe {
            let view = self.folder_view()?;
            let mut selection = Selection::default();
            if let Ok(items) = view.Items::<IShellItemArray>(SVGIO_SELECTION | SVGIO_FLAG_VIEWORDER) {
                for i in 0..items.GetCount()? {
                    let Ok(item) = items.GetItemAt(i) else { continue };
                    selection.add(&item);
                }
            }
            if let Ok(index) = view.GetFocusedItem()
                && index >= 0
            {
                selection.focused = view.GetItem::<IShellItem>(index).ok().as_ref().and_then(path_of);
            }
            Ok(selection)
        }
    }

    /// Where an arrow would move Explorer's selection, without moving it: Left and Right step one item; Up and Down
    /// jump to the next row in the same column (found from the items' positions), which is the next item in a details
    /// list. None at either end of the folder. Explorer ignores arrow keys posted to its list, so the card selects
    /// the target through the folder view (`select`) without touching the keyboard focus, so the preview keeps it.
    /// Only reads, so the card can step first: once `SelectItem` has run, Explorer's thread is busy repainting, and
    /// reading the selection back then took 12 to 22 ms on a desktop PC (2026-11-18).
    pub fn target(&self, vk: u16) -> Result<Option<Target>> {
        unsafe {
            let view = self.folder_view()?;
            let count = view.ItemCount(SVGIO_ALLVIEW)?;
            // An empty folder has no arrow target, including while Explorer is removing its last item.
            if count <= 0 {
                return Ok(None);
            }
            let focused = view.GetFocusedItem().ok().filter(|&i| i >= 0);
            let current = focused.map_or(0, |i| i.min(count - 1));
            let forward = vk == VK_RIGHT.0 || vk == VK_DOWN.0;
            let next = |i: i32| visible_neighbor(&view, i, !forward, count);
            let position = |i: i32| -> Option<windows::Win32::Foundation::POINT> {
                let pidl = view.Item(i).ok()?;
                let at = view.GetItemPosition(pidl).ok();
                ILFree(Some(pidl));
                at
            };
            let vertical = vk == VK_UP.0 || vk == VK_DOWN.0;
            let target = match position(current).filter(|_| vertical) {
                // Past the last row: stay where it is, as Explorer does.
                Some(from) => row_target(current, forward, from, next, position).unwrap_or(current),
                None => next(current).unwrap_or(current),
            };
            if target == current && focused.is_some() {
                return Ok(None);
            }
            // The selection the move will leave: the target alone, focused. None for an item without a file path,
            // which the card then reads back once Explorer has it.
            let selection = view.GetItem::<IShellItem>(target).ok().and_then(|item| {
                let mut selection = Selection::default();
                selection.add(&item);
                selection.focused = selection.items.first().cloned();
                selection.focused.is_some().then_some(selection)
            });
            Ok(Some(Target { index: target, selection }))
        }
    }

    /// Selects the item at `index` alone and focuses it, as the arrow `target` found it would.
    pub fn select(&self, index: i32) -> Result<()> {
        unsafe {
            let view = self.folder_view()?;
            view.SelectItem(index, (SVSI_SELECT.0 | SVSI_DESELECTOTHERS.0 | SVSI_FOCUSED.0 | SVSI_ENSUREVISIBLE.0) as u32)
        }
    }

    /// The items Right and Left would select next from the item at `around` (None: the focused one), in that order,
    /// where there are any (a namespace item without a file path is skipped). In a details list Down and Up select the
    /// same ones; in an icon grid they jump a row, which these don't cover.
    pub fn neighbors(&self, around: Option<i32>) -> Result<Vec<PathBuf>> {
        unsafe {
            let view = self.folder_view()?;
            let count = view.ItemCount(SVGIO_ALLVIEW)?;
            let current = match around {
                Some(index) => index,
                None => view.GetFocusedItem().unwrap_or(-1),
            };
            if count <= 0 || current < 0 {
                return Ok(Vec::new());
            }
            let path_at = |i: i32| view.GetItem::<IShellItem>(i).ok().as_ref().and_then(path_of);
            Ok([false, true]
                .into_iter()
                .filter_map(|previous| visible_neighbor(&view, current, previous, count))
                .filter_map(path_at)
                .collect())
        }
    }

    /// Selects `path` alone and focuses it, found by path through the shell. Fails while the folder view doesn't
    /// have the item yet (right after a rename), which the caller retries.
    pub fn select_path(&self, path: &std::path::Path) -> Result<()> {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        unsafe {
            let view = self.folder_view()?;
            let mut full = std::ptr::null_mut();
            SHParseDisplayName(PCWSTR(wide.as_ptr()), None::<&IBindCtx>, &mut full, 0, None)?;
            // The view's items are relative to its folder, so select by the last part of the full item ID.
            let child = ILFindLastID(full) as *const _;
            let flags = (SVSI_SELECT.0 | SVSI_DESELECTOTHERS.0 | SVSI_FOCUSED.0 | SVSI_ENSUREVISIBLE.0) as u32;
            let selected = view.SelectAndPositionItems(1, &child, None, flags);
            ILFree(Some(full));
            selected
        }
    }

    /// Opens `path` in its default app, launched by Explorer so it runs without admin rights.
    pub fn open(&self, path: &std::path::Path) -> Result<()> {
        open_in_browser(&self.browser, path)
    }
}

/// The item one index before or after `index`, for a view that can't say what it shows next to it; None at either end.
fn index_neighbor(index: i32, previous: bool, count: i32) -> Option<i32> {
    let i = if previous { index.saturating_sub(1) } else { index.saturating_add(1) };
    (0..count).contains(&i).then_some(i)
}

/// Standalone previews have no folder view. Use the desktop's Explorer broker so apps start as
/// Explorer would start them.
pub fn open_from_desktop(path: &std::path::Path) -> Result<()> {
    unsafe {
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)?;
        let mut hwnd = 0;
        let desktop =
            windows.FindWindowSW(&VARIANT::default(), &VARIANT::default(), SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)?;
        let provider: IServiceProvider = desktop.cast()?;
        let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
        open_in_browser(&browser, path)
    }
}

fn open_in_browser(browser: &IShellBrowser, path: &std::path::Path) -> Result<()> {
    unsafe {
        let view = browser.QueryActiveShellView()?;
        let dual: IShellFolderViewDual = view.GetItemObject::<IDispatch>(SVGIO_BACKGROUND)?.cast()?;
        let shell: IShellDispatch2 = dual.Application()?.cast()?;
        let file = BSTR::from(path.to_string_lossy().as_ref());
        let empty = VARIANT::from("");
        sill::launch::allow_explorer_foreground();
        shell.ShellExecute(&file, &empty, &empty, &VARIANT::from("open"), &VARIANT::from(1i32))
    }
}

/// How long one look for the selected item's icon may take before the card opens (or closes) without it, growing
/// from the center instead. The look answers in 2 to 37 ms on a desktop PC and in the VM, idle or under build; twice in
/// about 160 opens on a desktop PC (2026-11-17 and 18, once idle) it took 3.9 and 4.5 s, about two of UI Automation's
/// 2 s connection timeouts (`IUIAutomation2::ConnectionTimeout`; its transaction timeout is 20 s), one for each of
/// the look's two searches, and the Space seemed to do nothing (docs/performance.md, Interaction latency). Both
/// timeouts are set to this, which bounds each UI Automation call: the look makes up to three (the list's element,
/// a search, the item's rectangle; the second search is skipped once the look has used this much), so it takes
/// 750 ms at worst. A chosen bound, several times the slowest normal look.
const ICON_LOOKUP_TIMEOUT_MS: u32 = 250;

/// Finds where things are on screen through UI Automation.
pub struct Locator {
    automation: IUIAutomation,
}

impl Locator {
    pub fn new() -> Result<Locator> {
        // SAFETY: plain COM creation and property sets on the new object.
        unsafe {
            // CUIAutomation8 (Windows 8 on) carries the timeouts; the older object is the fallback.
            if let Ok(automation) = CoCreateInstance::<_, IUIAutomation2>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) {
                let bounded = automation
                    .SetConnectionTimeout(ICON_LOOKUP_TIMEOUT_MS)
                    .and(automation.SetTransactionTimeout(ICON_LOOKUP_TIMEOUT_MS));
                if let Err(error) = bounded {
                    crate::app::log(&format!("icon lookup: couldn't bound its wait: {error}"));
                }
                return Ok(Locator { automation: automation.cast()? });
            }
            Ok(Locator { automation: CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)? })
        }
    }

    /// The screen rectangle of the icon of the focused item in `list` (the one the preview shows), or of the first
    /// selected one, if it's on screen. In a list with one item per row the item spans the whole row, so only its
    /// left end, a square as tall as the row, counts as the icon.
    pub fn selected_item(&self, list: HWND) -> Option<RECT> {
        unsafe {
            let started = Instant::now();
            let root = self.automation.ElementFromHandle(list).ok()?;
            let item = self
                .automation
                .CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ListItemControlTypeId.0))
                .ok()?;
            let find = |property| {
                let flag = self.automation.CreatePropertyCondition(property, &VARIANT::from(true)).ok()?;
                let both = self.automation.CreateAndCondition(&item, &flag).ok()?;
                root.FindFirst(TreeScope_Descendants, &both).ok()
            };
            let found = find(UIA_HasKeyboardFocusPropertyId).or_else(|| {
                // A look that has used its time on the list's element and a first search makes no second search.
                (started.elapsed() < Duration::from_millis(ICON_LOOKUP_TIMEOUT_MS.into()))
                    .then(|| find(UIA_SelectionItemIsSelectedPropertyId))
                    .flatten()
            })?;
            let mut r = found.CurrentBoundingRectangle().ok()?;
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            if w > 3 * h {
                r.right = r.left + h;
            }
            (r.right > r.left && r.bottom > r.top).then_some(r)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_display_paths_contribute_only_the_original_name() {
        for (shown, expected) in [
            (r"D:\old folder\Original.txt", "Original.txt"),
            (r"D:\old folder\Original folder", "Original folder"),
            (r"\\server\share\Original.txt", "Original.txt"),
            ("Original.txt", "Original.txt"),
            ("Games (D:)", "Games (D:)"),
            (r"D:\", r"D:\"),
        ] {
            assert_eq!(preview_name(shown), expected);
        }
    }

    #[test]
    fn row_scan_finds_the_same_column_in_either_direction() {
        let positions = [POINT { x: 0, y: 0 }, POINT { x: 80, y: 0 }, POINT { x: 0, y: 80 }, POINT { x: 80, y: 80 }];
        let at = |i: i32| positions.get(i as usize).copied();
        let down = |i: i32| index_neighbor(i, false, 4);
        let up = |i: i32| index_neighbor(i, true, 4);
        assert_eq!(row_target(1, true, positions[1], down, at), Some(3));
        assert_eq!(row_target(2, false, positions[2], up, at), Some(0));
        assert_eq!(row_target(3, true, positions[3], down, at), None);
    }

    #[test]
    fn row_scan_walks_the_shown_order_not_the_indices() {
        // Item 0 was added again, so it has the last place in the index list but shows second, under item 2.
        let positions = [POINT { x: 0, y: 80 }, POINT { x: 0, y: 0 }, POINT { x: 80, y: 0 }, POINT { x: 80, y: 80 }];
        let shown = [1, 2, 0, 3];
        let place = |i: i32| shown.iter().position(|&s| s == i).unwrap();
        let down = |i: i32| shown.get(place(i) + 1).copied();
        let at = |i: i32| positions.get(i as usize).copied();
        assert_eq!(row_target(1, true, positions[1], down, at), Some(0));
    }

    #[test]
    fn row_scan_stops_after_a_slow_shell_call() {
        let mut calls = 0;
        assert_eq!(
            row_target(
                0,
                true,
                POINT::default(),
                |i| index_neighbor(i, false, 2000),
                |_| {
                    calls += 1;
                    std::thread::sleep(ROW_SCAN_BUDGET * 2);
                    None
                }
            ),
            None
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn index_steps_have_no_target_in_an_empty_folder() {
        for count in [0, -1] {
            for previous in [true, false] {
                assert_eq!(index_neighbor(0, previous, count), None);
            }
        }
    }

    #[test]
    fn index_steps_stay_within_the_items() {
        assert_eq!(index_neighbor(0, true, 3), None);
        assert_eq!(index_neighbor(0, false, 3), Some(1));
        assert_eq!(index_neighbor(2, false, 3), None);
        assert_eq!(index_neighbor(1, true, 3), Some(0));
    }
}
