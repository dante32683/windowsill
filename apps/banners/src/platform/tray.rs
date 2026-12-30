use std::{
    mem::size_of,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi},
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_NOSOUND, NIM_ADD,
                NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, DestroyIcon, DestroyMenu, EndMenu, GetCursorPos,
                HICON, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, MENU_ITEM_FLAGS, MF_CHECKED,
                MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, PostMessageW, RegisterWindowMessageW,
                SM_CXSMICON, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
                TrackPopupMenu, WM_NULL,
            },
        },
    },
    core::{Error, PCWSTR, Result, w},
};

use super::registry;
use banners::placement::ShowOn;

pub use super::messages::controller::TRAY as MESSAGE;

// Private TrackPopupMenu command IDs. Dynamic app actions use separate 1,000-ID
// bands so the selected ID can be decoded back to its action and list index.
const MENU_PAUSE: usize = 1;
const MENU_SETTINGS: usize = 2;
const MENU_ALL: usize = 3;
const MENU_QUIT: usize = 4;
const MENU_START: usize = 5;
const MENU_OPEN_LOG: usize = 6;
const MENU_COPY_DIAGNOSTICS: usize = 7;
const MENU_UPDATES: usize = 8;
/// "Show on" items: this plus the index in `ShowOn::ALL`.
const SHOW_ON_BASE: usize = 10;
const APP_BASE: usize = 1000;
const RESUME_BASE: usize = 2000;
const UNMUTE_BASE: usize = 3000;
const AUTO_PAUSE_BASE: usize = 4000;
const MAX_TIP_UNITS: usize = 127; // NOTIFYICONDATAW::szTip has 128 UTF-16 units including NUL.

// Native tray-menu tracking lifetime, distinct from app::MENU_OPEN's routing guard.
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppItem {
    pub key: String,
    pub name: String,
    pub handled: bool,
    pub can_toggle: bool,
    pub auto_pause: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Menu {
    pub apps: Vec<AppItem>,
    pub all_apps: bool,
    pub held: Vec<(String, String)>,
    pub muted: Vec<(String, String)>,
    /// The grayed version line of the About group, such as "Banners 0.1.0".
    pub about: String,
    pub show_on: ShowOn,
    /// Whether the daily update check is on (`sill::update`).
    pub check_for_updates: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Pause,
    Settings,
    All,
    Quit,
    Start,
    Updates,
    OpenLog,
    CopyDiagnostics,
    ShowOn(ShowOn),
    App(String),
    AutoPause(String),
    Resume(String),
    Unmute(String),
}

pub struct Tray {
    hwnd: HWND,
    paused: bool,
    added: bool,
    icon: HICON,
    /// The paused state and small-icon size the current icon was loaded for.
    icon_key: Option<(bool, i32)>,
    tip: String,
}

impl Tray {
    pub fn new(hwnd: HWND) -> Result<Self> {
        if hwnd == HWND::default() {
            return Err(Error::from_thread());
        }
        if Self::taskbar_created_message() == 0 {
            return Err(Error::from_thread());
        }
        let mut tray = Self {
            hwnd,
            paused: false,
            added: false,
            icon: HICON::default(),
            icon_key: None,
            tip: "Banners".into(),
        };
        // Banners runs at High (uiAccess) and Explorer at normal rights, so Windows drops Explorer's TaskbarCreated
        // broadcast unless the window lets it through; without it the icon never comes back after a restart.
        sill::uiaccess::allow_messages(hwnd, &[Self::taskbar_created_message()], super::paths::log);
        // Right after an Explorer restart the taskbar may not exist yet; TaskbarCreated adds the icon once it does.
        tray.add_or_log(false, "tray add");
        Ok(tray)
    }

    /// The host compares this registered message with its window messages and calls `readd` after Explorer restarts.
    pub fn taskbar_created_message() -> u32 {
        *TASKBAR_CREATED.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
    }

    /// Ends the open native menu when the user clicks the tray icon again.
    /// This is static so the nested menu message loop does not need another borrow of `Tray`.
    pub fn close_if_open() -> bool {
        if !MENU_OPEN.load(Ordering::Acquire) {
            return false;
        }
        unsafe {
            // Fails only when the menu already closed, which is the state we want.
            let _ = EndMenu();
        }
        true
    }

    pub fn set_status(&mut self, lines: &[String]) {
        let next = bounded_tip(lines);
        if self.tip == next {
            return;
        }
        self.tip = next;
        if self.added {
            self.add_or_log(true, "tray status");
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        self.add_or_log(true, "tray pause icon");
    }

    /// Reloads the icon if Windows changed its small-icon size.
    pub fn refresh_appearance(&mut self) {
        self.add_or_log(true, "tray appearance");
    }

    /// Adds the icon again after Explorer recreates its notification area.
    pub fn readd(&mut self) {
        self.added = false;
        self.add_or_log(false, "tray re-add");
    }

    /// Shows Windows' own notification from the tray icon. A click on it opens the tray menu
    /// (`app::is_tray_open_event`).
    pub fn notice(&self, title: &str, text: &str) {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_INFO,
            dwInfoFlags: NIIF_INFO | NIIF_NOSOUND,
            ..Default::default()
        };
        fill(&mut data.szInfoTitle, title);
        fill(&mut data.szInfo, text);
        let shown = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool();
        super::paths::log(&format!("tray notice (shown: {shown}): {title}"));
    }

    /// The icon keeps its last good state on failure, and the next status change,
    /// appearance change, or TaskbarCreated tries again; the log keeps the cause.
    fn add_or_log(&mut self, modify: bool, what: &str) {
        if let Err(error) = self.add(modify) {
            super::paths::log(&format!("{what}: {error}"));
        }
    }

    pub fn show_menu(&mut self, menu: Menu, status: &[String]) -> Result<Option<Action>> {
        if MENU_OPEN.swap(true, Ordering::AcqRel) {
            return Ok(None);
        }
        let _open = MenuOpenGuard;
        sill::menu::force_dark_menus();

        let root = PopupMenu::new()?;
        for line in status {
            append_text(root.0, MF_GRAYED | MF_STRING, 0, line)?;
        }
        if !status.is_empty() {
            append_separator(root.0)?;
        }

        for (index, (_, name)) in menu.held.iter().enumerate() {
            append_text(
                root.0,
                MF_STRING,
                RESUME_BASE + index,
                &banners::engine::hold_resume(name),
            )?;
        }
        for (index, (_, name)) in menu.muted.iter().enumerate() {
            append_text(
                root.0,
                MF_STRING,
                UNMUTE_BASE + index,
                &format!("Unmute {name}"),
            )?;
        }
        if !menu.held.is_empty() || !menu.muted.is_empty() {
            append_separator(root.0)?;
        }

        append_text(
            root.0,
            MF_STRING
                | if self.paused {
                    MF_CHECKED
                } else {
                    MENU_ITEM_FLAGS(0)
                },
            MENU_PAUSE,
            "Pause banners",
        )?;

        let apps = PopupMenu::new()?;
        for (index, app) in menu.apps.iter().enumerate() {
            let mut flags = MF_STRING;
            if app.handled {
                flags |= MF_CHECKED;
            }
            if !app.can_toggle {
                flags |= MF_GRAYED;
            }
            append_text(apps.0, flags, APP_BASE + index, &app.name)?;
        }
        attach_submenu(root.0, apps, "Apps shown by Banners")?;

        let auto_pause = PopupMenu::new()?;
        let handled: Vec<&AppItem> = menu.apps.iter().filter(|app| app.handled).collect();
        for (index, app) in handled.iter().enumerate() {
            let flags = MF_STRING
                | if app.auto_pause {
                    MENU_ITEM_FLAGS(0)
                } else {
                    MF_CHECKED
                };
            append_text(auto_pause.0, flags, AUTO_PAUSE_BASE + index, &app.name)?;
        }
        if handled.is_empty() {
            append_text(auto_pause.0, MF_GRAYED | MF_STRING, 0, "No apps")?;
        }
        attach_submenu(root.0, auto_pause, "Don't pause automatically")?;

        append_text(
            root.0,
            MF_STRING
                | if menu.all_apps {
                    MF_CHECKED
                } else {
                    MENU_ITEM_FLAGS(0)
                },
            MENU_ALL,
            "All apps",
        )?;
        let show_on = PopupMenu::new()?;
        for (index, choice) in ShowOn::ALL.into_iter().enumerate() {
            let flags = MF_STRING
                | if choice == menu.show_on {
                    MF_CHECKED
                } else {
                    MENU_ITEM_FLAGS(0)
                };
            append_text(show_on.0, flags, SHOW_ON_BASE + index, choice.label())?;
        }
        attach_submenu(root.0, show_on, "Show on")?;
        append_separator(root.0)?;
        // The suite's settings rows: the two toggles, then Edit settings… (`docs/design.md`, rule 10).
        append_text(
            root.0,
            MF_STRING
                | if registry::startup_enabled() {
                    MF_CHECKED
                } else {
                    MENU_ITEM_FLAGS(0)
                },
            MENU_START,
            "Start with Windows",
        )?;
        append_text(
            root.0,
            MF_STRING
                | if menu.check_for_updates {
                    MF_CHECKED
                } else {
                    MENU_ITEM_FLAGS(0)
                },
            MENU_UPDATES,
            sill::update::MENU_ITEM,
        )?;
        append_text(root.0, MF_STRING, MENU_SETTINGS, sill::about::EDIT_SETTINGS)?;
        append_text(root.0, MF_STRING, MENU_OPEN_LOG, sill::about::OPEN_LOG)?;
        append_text(
            root.0,
            MF_STRING,
            MENU_COPY_DIAGNOSTICS,
            sill::about::COPY_DIAGNOSTICS,
        )?;
        append_text(root.0, MF_GRAYED | MF_STRING, 0, &menu.about)?;
        append_separator(root.0)?;
        append_text(root.0, MF_STRING, MENU_QUIT, "Quit Banners")?;

        let mut point = POINT::default();
        unsafe {
            GetCursorPos(&mut point)?;
        }
        unsafe {
            // Best effort: without foreground the menu still opens but may not close on an
            // outside click (the documented TrackPopupMenu caveat).
            let _ = SetForegroundWindow(self.hwnd);
        }
        let chosen = unsafe {
            TrackPopupMenu(
                root.0,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                None,
                self.hwnd,
                None,
            )
        };
        unsafe {
            // The TrackPopupMenu remarks' WM_NULL nudge; a failed post only skips the nudge.
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        }
        let chosen = chosen.0 as usize;

        if chosen >= AUTO_PAUSE_BASE && chosen - AUTO_PAUSE_BASE < handled.len() {
            return Ok(Some(Action::AutoPause(
                handled[chosen - AUTO_PAUSE_BASE].key.clone(),
            )));
        }
        if chosen >= UNMUTE_BASE && chosen - UNMUTE_BASE < menu.muted.len() {
            return Ok(Some(Action::Unmute(
                menu.muted[chosen - UNMUTE_BASE].0.clone(),
            )));
        }
        if chosen >= RESUME_BASE && chosen - RESUME_BASE < menu.held.len() {
            return Ok(Some(Action::Resume(
                menu.held[chosen - RESUME_BASE].0.clone(),
            )));
        }
        if chosen >= SHOW_ON_BASE && chosen - SHOW_ON_BASE < ShowOn::ALL.len() {
            return Ok(Some(Action::ShowOn(ShowOn::ALL[chosen - SHOW_ON_BASE])));
        }
        if chosen >= APP_BASE && chosen - APP_BASE < menu.apps.len() {
            return Ok(Some(Action::App(menu.apps[chosen - APP_BASE].key.clone())));
        }
        Ok(match chosen {
            MENU_PAUSE => Some(Action::Pause),
            MENU_SETTINGS => Some(Action::Settings),
            MENU_ALL => Some(Action::All),
            MENU_START => Some(Action::Start),
            MENU_UPDATES => Some(Action::Updates),
            MENU_OPEN_LOG => Some(Action::OpenLog),
            MENU_COPY_DIAGNOSTICS => Some(Action::CopyDiagnostics),
            MENU_QUIT => Some(Action::Quit),
            _ => None,
        })
    }

    fn add(&mut self, modify: bool) -> Result<()> {
        let key = (self.paused, small_icon_size());
        if self.icon == HICON::default() || self.icon_key != Some(key) {
            let previous = self.icon;
            self.icon = create_icon(key.0, key.1)?;
            self.icon_key = Some(key);
            if previous != HICON::default() {
                unsafe {
                    // The new icon is in place; a failed destroy can only leak the old one.
                    let _ = DestroyIcon(previous);
                }
            }
        }

        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: MESSAGE,
            hIcon: self.icon,
            ..Default::default()
        };
        fill(&mut data.szTip, &self.tip);
        let operation = if modify && self.added {
            NIM_MODIFY
        } else {
            NIM_ADD
        };
        unsafe {
            Shell_NotifyIconW(operation, &data).ok()?;
        }
        self.added = true;
        Ok(())
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            let data = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: 1,
                ..Default::default()
            };
            // Drop has no caller to report to; Explorer removes a dead process's icon.
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            if self.icon != HICON::default() {
                let _ = DestroyIcon(self.icon);
            }
        }
    }
}

pub(super) struct PopupMenu(pub(super) windows::Win32::UI::WindowsAndMessaging::HMENU);

impl PopupMenu {
    pub(super) fn new() -> Result<Self> {
        unsafe { CreatePopupMenu().map(Self) }
    }
}

impl Drop for PopupMenu {
    fn drop(&mut self) {
        if self.0 != windows::Win32::UI::WindowsAndMessaging::HMENU::default() {
            unsafe {
                // Drop has no caller to report to; a failed destroy can only leak the menu.
                let _ = DestroyMenu(self.0);
            }
        }
    }
}

/// Copies `text` into a zeroed fixed field, cut to leave its terminating zero.
fn fill(field: &mut [u16], text: &str) {
    let limit = field.len() - 1;
    for (slot, unit) in field.iter_mut().take(limit).zip(text.encode_utf16()) {
        *slot = unit;
    }
}

fn append_text(
    menu: windows::Win32::UI::WindowsAndMessaging::HMENU,
    flags: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS,
    id: usize,
    text: &str,
) -> Result<()> {
    let wide = menu_text(text);
    unsafe { AppendMenuW(menu, flags, id, PCWSTR(wide.as_ptr())) }
}

/// A menu item's text as `AppendMenuW` takes it. Banners' labels carry no mnemonics, and most hold outside text (app
/// names such as "Power & Battery", status lines), so each `&` is doubled to show as itself: a Win32 menu reads a
/// single `&` as the mark for the next letter's access key (Microsoft Learn, "About menus", Menu access keys).
fn menu_text(text: &str) -> Vec<u16> {
    text.replace('&', "&&")
        .encode_utf16()
        .chain(Some(0))
        .collect()
}

fn append_separator(menu: windows::Win32::UI::WindowsAndMessaging::HMENU) -> Result<()> {
    unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, None) }
}

fn attach_submenu(
    parent: windows::Win32::UI::WindowsAndMessaging::HMENU,
    submenu: PopupMenu,
    label: &str,
) -> Result<()> {
    let wide = menu_text(label);
    let result = unsafe {
        AppendMenuW(
            parent,
            MF_POPUP | MF_STRING,
            submenu.0.0 as usize,
            PCWSTR(wide.as_ptr()),
        )
    };
    result?;
    // AppendMenuW transfers submenu ownership to `parent`; DestroyMenu(parent) destroys it.
    std::mem::forget(submenu);
    Ok(())
}

fn bounded_tip(lines: &[String]) -> String {
    let mut text = String::from("Banners");
    for line in lines {
        text.push('\n');
        text.push_str(line);
    }
    let units: usize = text.encode_utf16().count();
    if units <= MAX_TIP_UNITS {
        return text;
    }
    let mut shortened = String::new();
    let mut count = 0;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if count + width > MAX_TIP_UNITS - 1 {
            break;
        }
        count += width;
        shortened.push(ch);
    }
    shortened.push('…');
    shortened
}

fn small_icon_size() -> i32 {
    let dpi = unsafe { GetDpiForSystem() };
    unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) }.max(1)
}

/// The tray shows the app's own logo, as every other app in the tray does: icon resource 1 is
/// the app icon (winresource's default ID) and 2 the same logo dimmed for the paused state
/// (both embedded by `build.rs`, drawn by `scripts/make-icon.py`).
const APP_ICON_ID: usize = 1;
const PAUSED_ICON_ID: usize = 2;
fn create_icon(paused: bool, size: i32) -> Result<HICON> {
    let id = if paused { PAUSED_ICON_ID } else { APP_ICON_ID };
    unsafe {
        let module = GetModuleHandleW(None)?;
        // An integer resource ID passed where a name is expected (MAKEINTRESOURCE).
        let icon = LoadImageW(
            Some(module.into()),
            PCWSTR(id as *const u16),
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR,
        )?;
        Ok(HICON(icon.0))
    }
}

struct MenuOpenGuard;

impl Drop for MenuOpenGuard {
    fn drop(&mut self) {
        MENU_OPEN.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::menu_text;

    fn shown(text: &str) -> String {
        let wide = menu_text(text);
        String::from_utf16(&wide[..wide.len() - 1]).unwrap()
    }

    #[test]
    fn an_ampersand_in_outside_text_is_doubled_so_the_menu_shows_it() {
        assert_eq!("Power && Battery", shown("Power & Battery"));
        assert_eq!("A&&&&B", shown("A&&B"));
        assert_eq!("Quit Banners", shown("Quit Banners"));
        assert_eq!(Some(&0), menu_text("x").last());
    }
}
