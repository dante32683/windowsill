//! App-private window messages. Values may overlap only across destinations.
//! Unless documented below, both parameters are zero; payloads stay in owned queues.
use windows::Win32::UI::WindowsAndMessaging::WM_APP;

pub mod controller {
    use super::WM_APP;
    /// Legacy shell tray callback: WPARAM is the icon id; LPARAM is the event code.
    pub const TRAY: u32 = WM_APP + 1;
    /// Drain the listener's owned mpsc event queue.
    pub const LISTENER: u32 = WM_APP + 2;
    pub const WATCH: u32 = WM_APP + 4;
    pub const RESUMED: u32 = WM_APP + 5;
    /// Drain the card host's owned input/action queues.
    pub const ACTIONS: u32 = WM_APP + 6;
    pub const FRAME: u32 = WM_APP + 7;
    /// WPARAM is the new hover flag; LPARAM is zero.
    pub const HOVER: u32 = WM_APP + 8;
    pub const PRESENCE: u32 = WM_APP + 9;
    pub const PUMP: u32 = WM_APP + 10;
    pub const ICONS_READY: u32 = WM_APP + 11;
    /// The first keyboard or mouse event while away (`away_input.rs`): WPARAM is its `GetTickCount` time.
    pub const AWAY_INPUT: u32 = WM_APP + 12;
}

pub mod card {
    use super::WM_APP;
    /// UIA invoke: WPARAM is the slot generation; LPARAM is accessibility::Invocation.
    pub const INVOKE: u32 = WM_APP + 11;
}
