use super::{paths::log, registry::Key};
use std::{
    collections::HashSet,
    fs,
    io::{Read, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};
use windows::{
    Devices::{
        Enumeration::DeviceInformation,
        Sensors::Custom::{CustomSensor, CustomSensorReading, CustomSensorReadingChangedEventArgs},
    },
    Foundation::{IPropertyValue, TypedEventHandler},
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, WPARAM},
        System::{Diagnostics::ToolHelp::*, SystemInformation::GetTickCount},
        UI::{
            Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
            Shell::SHQueryUserNotificationState,
            WindowsAndMessaging::*,
        },
    },
    core::{GUID, HSTRING},
};

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryWnfStateData(
        name: *const u64,
        ty: usize,
        scope: usize,
        stamp: *mut u32,
        buffer: *mut u32,
        size: *mut u32,
    ) -> i32;
}
#[link(name = "powrprof")]
unsafe extern "system" {
    fn PowerRegisterSuspendResumeNotification(
        flags: u32,
        params: *const PowerParams,
        handle: *mut isize,
    ) -> u32;
    fn PowerUnregisterSuspendResumeNotification(handle: isize) -> u32;
}
#[repr(C)]
struct PowerParams {
    callback: unsafe extern "system" fn(isize, u32, isize) -> u32,
    context: isize,
}
// Win32 power-notification contract (powrprof.h).
const DEVICE_NOTIFY_CALLBACK: u32 = 2;
// FILETIME counts 100 ns ticks from 1601-01-01; Unix milliseconds start 11,644,473,600 s later.
const FILETIME_TICKS_PER_MS: u64 = 10_000;
const FILETIME_UNIX_EPOCH_MS: i64 = 11_644_473_600_000;
// The vendor presence sensor, from the C# port's Platform/PresenceSensor.cs:10-12.
const PRESENCE_SENSOR_NAME: &str = "AI-VPresence";
const PRESENCE_SENSOR_TYPE: u128 = 0x00000000_766d_4333_8262_27e82dd158b1;
const PRESENCE_DETECTED_PROPERTY: &str = "{C458F8A7-4AE8-4777-9607-2E9BDD65110A} 90";
// Presence::state values: no reading yet, a person detected, nobody detected.
const PRESENCE_UNKNOWN: u8 = 0;
const PRESENCE_DETECTED: u8 = 1;
const PRESENCE_ABSENT: u8 = 2;
// Capture probe periods from AGENTS.md's desktop integration contract.
const CAPTURE_VISIBLE_PERIOD_MS: i64 = 2_000;
const CAPTURE_EMPTY_PERIOD_MS: i64 = 15_000;
unsafe extern "system" fn power(context: isize, kind: u32, _: isize) -> u32 {
    if kind == PBT_APMRESUMEAUTOMATIC {
        unsafe {
            // Fails only when the controller is gone (shutdown) or its queue is full; the
            // next timer tick reads the clock fresh either way.
            let _ = PostMessageW(
                Some(HWND(context as *mut _)),
                super::messages::controller::RESUMED,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
    0
}
pub struct Resume {
    handle: isize,
    _params: Box<PowerParams>,
}
impl Resume {
    pub fn new(hwnd: HWND) -> Self {
        let params = Box::new(PowerParams {
            callback: power,
            context: hwnd.0 as isize,
        });
        let mut handle = 0;
        if unsafe {
            PowerRegisterSuspendResumeNotification(DEVICE_NOTIFY_CALLBACK, &*params, &mut handle)
        } != 0
        {
            log("resume notification unavailable");
        }
        Self {
            handle,
            _params: params,
        }
    }
}
impl Drop for Resume {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                PowerUnregisterSuspendResumeNotification(self.handle);
            }
        }
    }
}

/// The `GetTickCount` time of the user's last keyboard or mouse input, or None if Windows can't say.
pub fn last_input_tick() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetLastInputInfo(&mut info).as_bool().then_some(info.dwTime) }
}
/// How far a tick may be ahead of `now` and still count as now rather than 49.7 days old. A tick can be a little
/// newer than `now` when another thread read the clock just after it (the away hook's tick) or Windows recorded
/// input between two reads; `GetTickCount` moves in 10 to 16 ms steps, so a second is far more than that needs,
/// and far less than any real input age near the wrap.
const FUTURE_TICK_SLACK_MS: u32 = 1_000;
/// Milliseconds from `tick` to `now`, both `GetTickCount` values. The tick wraps every 49.7 days, so the wrapping
/// difference is the true age for any input in the last 49.7 days, less the slack. (Comparing two ticks by their
/// signed difference instead misorders a pair more than 24.9 days apart.) A tick up to `FUTURE_TICK_SLACK_MS`
/// ahead of `now` is 0 ms old.
fn tick_age_ms(now: u32, tick: u32) -> u32 {
    if tick.wrapping_sub(now) <= FUTURE_TICK_SLACK_MS {
        return 0;
    }
    now.wrapping_sub(tick)
}
/// Milliseconds since the newer of two input ticks, either of which may be unknown; None when both are.
fn idle_ms(now: u32, last_input: Option<u32>, hook_tick: Option<u32>) -> Option<u32> {
    [last_input, hook_tick]
        .into_iter()
        .flatten()
        .map(|tick| tick_age_ms(now, tick))
        .min()
}
/// One read of the input clock, so a privacy check judges idle and the next wake from the same moment.
#[derive(Clone, Copy)]
pub struct InputSnapshot {
    now: u32,
    last_input: Option<u32>,
}
impl InputSnapshot {
    pub fn take() -> Self {
        // The last input first, then the clock, so input recorded between the two reads isn't ahead of `now`.
        let last_input = last_input_tick();
        let now = unsafe { GetTickCount() };
        Self { now, last_input }
    }
    /// Seconds since the user's last input: the newer of `GetLastInputInfo` and `hook_tick`, the tick the away hook
    /// reported (`away_input.rs`). The hook runs before Windows processes the event, so `GetLastInputInfo` may not
    /// have moved yet when its message is handled; taking the newer of the two doesn't depend on that order. 0 when
    /// neither is known.
    ///
    /// First drops `hook_tick` once it's no longer needed (`hook_tick_kept`), so an expired tick never decides
    /// this check.
    pub fn idle_seconds(self, hook_tick: &mut Option<u32>) -> f64 {
        if hook_tick.is_some_and(|tick| !hook_tick_kept(self.now, self.last_input, tick)) {
            *hook_tick = None;
        }
        idle_ms(self.now, self.last_input, *hook_tick).map_or(0., |ms| ms as f64 / 1000.)
    }
}
/// Whether the away hook's tick still says more than `GetLastInputInfo` does: Windows hasn't recorded that input
/// yet (or a later hook delays it), and the tick is younger than the shortest away threshold. Dropping it sooner
/// would let a privacy check right after the return (a toast's) read the old input time and put Banners back to
/// away.
fn hook_tick_kept(now: u32, last_input: Option<u32>, hook_tick: u32) -> bool {
    const KEEP_MS: u32 = (banners::rules::AWAY_SENSOR_IDLE_SECONDS * 1000.) as u32;
    let hook_age = tick_age_ms(now, hook_tick);
    let windows_behind = last_input.is_none_or(|last| tick_age_ms(now, last) > hook_age);
    windows_behind && hook_age < KEEP_MS
}
fn focus() -> Option<i32> {
    // Undocumented Windows WNF state name, taken from the C# port's
    // Platform/SystemEvents.cs:10-12; the DWORD is the active Focus Assist profile.
    const WNF_SHEL_QUIETHOURS_ACTIVE_PROFILE_CHANGED: u64 = 0x0d83063ea3bf1c75;
    let name = WNF_SHEL_QUIETHOURS_ACTIVE_PROFILE_CHANGED;
    let mut value = 0;
    let mut size = std::mem::size_of_val(&value) as u32;
    let mut stamp = 0;
    (unsafe { NtQueryWnfStateData(&name, 0, 0, &mut stamp, &mut value, &mut size) } == 0
        && size >= std::mem::size_of_val(&value) as u32)
        .then_some(value as i32)
}
/// Why cards going to `target` (`cards::Host::target_monitor`) are held, if they are. Do Not Disturb, pause,
/// and sharing hold every monitor; a full screen app holds only cards on its own monitor.
pub fn reason(
    paused: bool,
    sharing: bool,
    target: windows::Win32::Graphics::Gdi::HMONITOR,
) -> Option<&'static str> {
    let state = unsafe { SHQueryUserNotificationState().ok().map(|s| s.0) };
    let state = banners::rules::state_for_card_monitor(
        state,
        state.is_some() && super::monitor::full_screen_elsewhere(target),
    );
    banners::rules::quiet_reason(paused, focus(), state, sharing)
}

#[derive(Default)]
pub struct Capture {
    pub sharing: bool,
    pub next: i64,
    fresh: i64,
    obs: Option<std::path::PathBuf>,
    position: u64,
    pending: Vec<u8>,
    outputs: [bool; 3],
}
impl Capture {
    pub fn refresh(&mut self, now: i64, watching: bool, arrival: bool) {
        if watching {
            self.next = self.next.min(now + CAPTURE_VISIBLE_PERIOD_MS);
        }
        if (arrival && now < self.fresh) || (!arrival && now < self.next) {
            return;
        }
        self.sharing = self.probe();
        self.fresh = now + CAPTURE_VISIBLE_PERIOD_MS;
        self.next = now
            + if watching {
                CAPTURE_VISIBLE_PERIOD_MS
            } else {
                CAPTURE_EMPTY_PERIOD_MS
            };
    }
    fn probe(&mut self) -> bool {
        let mut running = HashSet::new();
        let mut obs_started: Option<i64> = None;
        unsafe {
            // One process walk, shared by WGC and OBS checks.
            if let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
                let mut entry = PROCESSENTRY32W {
                    dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                    ..Default::default()
                };
                let mut result = Process32FirstW(snapshot, &mut entry);
                while result.is_ok() {
                    let len = entry
                        .szExeFile
                        .iter()
                        .position(|c| *c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
                    if name == "obs64.exe" {
                        use windows::Win32::{
                            Foundation::FILETIME,
                            System::Threading::{
                                GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
                            },
                        };
                        if let Ok(process) = OpenProcess(
                            PROCESS_QUERY_LIMITED_INFORMATION,
                            false,
                            entry.th32ProcessID,
                        ) {
                            let (mut created, mut exited, mut kernel, mut user) = (
                                FILETIME::default(),
                                FILETIME::default(),
                                FILETIME::default(),
                                FILETIME::default(),
                            );
                            if GetProcessTimes(
                                process,
                                &mut created,
                                &mut exited,
                                &mut kernel,
                                &mut user,
                            )
                            .is_ok()
                            {
                                let ticks = ((created.dwHighDateTime as u64) << 32)
                                    | created.dwLowDateTime as u64;
                                let time =
                                    (ticks / FILETIME_TICKS_PER_MS) as i64 - FILETIME_UNIX_EPOCH_MS;
                                obs_started = Some(obs_started.map_or(time, |old| old.min(time)));
                            }
                            // Query-only handle; a failed close can only leak it.
                            let _ = CloseHandle(process);
                        }
                    }
                    running.insert(name);
                    result = Process32NextW(snapshot, &mut entry);
                }
                // The walk is done; a failed close can only leak the snapshot.
                let _ = CloseHandle(snapshot);
            }
        }
        let mut active = false;
        let root = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\graphicsCaptureProgrammatic\NonPackaged";
        if let Ok(Some(capture)) = Key::open(root) {
            for name in capture.names() {
                let exe = name.rsplit('#').next().unwrap_or(&name).to_lowercase();
                if !["zoom.exe", "vesktop.exe", "obs64.exe", "obs32.exe"].contains(&exe.as_str())
                    || !running.contains(&exe)
                {
                    continue;
                }
                if let Ok(Some(k)) = Key::open(&format!(r"{root}\{name}")) {
                    active |= k.qword("LastUsedTimeStart").is_some_and(|t| t > 0)
                        && k.qword("LastUsedTimeStop") == Some(0);
                }
            }
        }
        unsafe {
            let mut after = None;
            while let Ok(hwnd) = FindWindowExW(
                None,
                after,
                windows::core::w!("ZPToolBarParentWndClass"),
                None,
            ) {
                if IsWindowVisible(hwnd).as_bool() {
                    active = true;
                    break;
                }
                after = Some(hwnd);
            }
        }
        if running.contains("obs64.exe") {
            let folder = std::path::PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default())
                .join(r"obs-studio\logs");
            let latest = fs::read_dir(folder)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|x| x == "txt"))
                .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
                .map(|e| e.path());
            let latest = latest.filter(|path| {
                obs_started.is_some_and(|start| {
                    fs::metadata(path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .is_some_and(|d| d.as_millis() as i64 >= start)
                })
            });
            if let Some(path) = latest
                && let Ok(mut file) = fs::File::open(&path)
            {
                let len = file.metadata().map(|m| m.len()).unwrap_or(0);
                if self.obs.as_ref() != Some(&path) || len < self.position {
                    self.position = 0;
                    self.pending.clear();
                    self.outputs = [false; 3];
                    self.obs = Some(path);
                }
                if file.seek(SeekFrom::Start(self.position)).is_ok() {
                    let mut bytes = Vec::new();
                    if file
                        .take(MAX_OBS_READ_BYTES)
                        .read_to_end(&mut bytes)
                        .is_ok()
                    {
                        self.position += bytes.len() as u64;
                        consume_obs_lines(&mut self.pending, &bytes, &mut self.outputs);
                    }
                }
                // Stay quiet until a bounded replay reaches the current end of the log.
                active |= self.position < len;
                active |= self.outputs.iter().any(|v| *v);
            }
        } else {
            self.obs = None;
            self.position = 0;
            self.pending.clear();
            self.outputs = [false; 3];
        }
        active
    }
}

// A probe runs at most once per two seconds while visible. Bound its I/O and
// retained partial line independently of how quickly OBS writes the log.
const MAX_OBS_READ_BYTES: u64 = 64 * 1024;
const MAX_OBS_LINE_BYTES: usize = 8 * 1024;
fn consume_obs_lines(pending: &mut Vec<u8>, bytes: &[u8], outputs: &mut [bool; 3]) {
    pending.extend_from_slice(bytes);
    if let Some(end) = pending.iter().rposition(|b| *b == b'\n') {
        let text = String::from_utf8_lossy(&pending[..=end]);
        for (i, output) in ["Recording", "Streaming", "Virtual Camera"]
            .iter()
            .enumerate()
        {
            let start = text.rfind(&format!("{output} Start"));
            let stop = text.rfind(&format!("{output} Stop"));
            if start.is_some() || stop.is_some() {
                outputs[i] = start > stop;
            }
        }
        pending.drain(..=end);
    }
    if pending.len() > MAX_OBS_LINE_BYTES {
        pending.drain(..pending.len() - MAX_OBS_LINE_BYTES);
    }
}

pub struct Presence {
    state: Arc<AtomicU8>,
    sensor: Option<CustomSensor>,
    token: Option<i64>,
    hwnd: HWND,
}
impl Presence {
    pub fn new(hwnd: HWND) -> Self {
        Self {
            state: Arc::new(AtomicU8::new(PRESENCE_UNKNOWN)),
            sensor: None,
            token: None,
            hwnd,
        }
    }
    pub fn detected(&self) -> Option<bool> {
        match self.state.load(Ordering::Relaxed) {
            PRESENCE_DETECTED => Some(true),
            PRESENCE_ABSENT => Some(false),
            _ => None,
        }
    }
    pub fn start(&mut self) -> windows::core::Result<()> {
        let selector = CustomSensor::GetDeviceSelector(GUID::from_u128(PRESENCE_SENSOR_TYPE))?;
        for device in DeviceInformation::FindAllAsyncAqsFilter(&selector)?.join()? {
            if device.Name()? != PRESENCE_SENSOR_NAME {
                continue;
            }
            let sensor = CustomSensor::FromIdAsync(&device.Id()?)?.join()?;
            let state = self.state.clone();
            let target = self.hwnd.0 as isize;
            fn update(reading: CustomSensorReading, state: &AtomicU8, target: isize) {
                if let Ok(value) = reading
                    .Properties()
                    .and_then(|p| p.Lookup(&HSTRING::from(PRESENCE_DETECTED_PROPERTY)))
                {
                    use windows::core::Interface;
                    if let Ok(value) = value.cast::<IPropertyValue>().and_then(|v| v.GetBoolean()) {
                        let next = if value {
                            PRESENCE_DETECTED
                        } else {
                            PRESENCE_ABSENT
                        };
                        if state.swap(next, Ordering::Relaxed) != next {
                            unsafe {
                                // Fails only at shutdown or with a full queue; the 200 ms
                                // privacy timer reads `state` directly anyway.
                                let _ = PostMessageW(
                                    Some(HWND(target as *mut _)),
                                    super::messages::controller::PRESENCE,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        }
                    }
                }
            }
            if let Ok(reading) = sensor.GetCurrentReading() {
                update(reading, &state, target);
            }
            let token = sensor.ReadingChanged(&TypedEventHandler::<
                CustomSensor,
                CustomSensorReadingChangedEventArgs,
            >::new(move |_, args| {
                if let Some(a) = args.as_ref() {
                    update(a.Reading()?, &state, target);
                }
                Ok(())
            }))?;
            self.sensor = Some(sensor);
            self.token = Some(token);
            log("presence sensor: listening");
            break;
        }
        Ok(())
    }
}
impl Drop for Presence {
    fn drop(&mut self) {
        if let (Some(sensor), Some(token)) = (&self.sensor, self.token) {
            // Drop has no caller to report to; the sensor goes away with the process.
            let _ = sensor.RemoveReadingChanged(token);
        }
    }
}

#[cfg(test)]
mod obs_tests {
    use super::*;
    #[test]
    fn log_chunks_preserve_partial_markers_and_split_utf8() {
        let mut pending = vec![];
        let mut outputs = [false; 3];
        consume_obs_lines(&mut pending, b"\xc3", &mut outputs);
        consume_obs_lines(&mut pending, b"\xa9 Recording Sta", &mut outputs);
        assert_eq!(outputs, [false; 3]);
        consume_obs_lines(
            &mut pending,
            b"rt\nStreaming Start\nRecording Stop\n",
            &mut outputs,
        );
        assert_eq!(outputs, [false, true, false]);
        consume_obs_lines(&mut pending, b"Streaming Stop\n", &mut outputs);
        assert_eq!(outputs, [false; 3]);
        assert!(pending.is_empty());
    }
    #[test]
    fn incomplete_log_lines_have_a_fixed_memory_bound() {
        let mut pending = vec![];
        let mut outputs = [false; 3];
        for _ in 0..3 {
            consume_obs_lines(
                &mut pending,
                &vec![b'x'; MAX_OBS_READ_BYTES as usize],
                &mut outputs,
            );
            assert!(pending.len() <= MAX_OBS_LINE_BYTES);
        }
        consume_obs_lines(&mut pending, b"Recording Start\n", &mut outputs);
        assert!(outputs[0]);
    }
    #[test]
    fn the_hook_tick_is_kept_until_windows_catches_up_or_it_ages_out() {
        let now = 100_000;
        // Windows still reports the input from before the user left.
        assert!(hook_tick_kept(now, Some(now - 90_000), now - 10));
        assert!(hook_tick_kept(now, None, now - 10));
        // Windows has recorded that input, or a later one.
        assert!(!hook_tick_kept(now, Some(now - 10), now - 10));
        assert!(!hook_tick_kept(now, Some(now - 5), now - 10));
        // Older than the 15 s sensor away threshold: the user may be away again.
        assert!(!hook_tick_kept(now, Some(now - 90_000), now - 15_000));
    }
    #[test]
    fn idle_counts_from_the_newer_of_the_two_input_ticks() {
        const DAY_MS: u32 = 86_400_000;
        let now = 100_000;
        assert_eq!(None, idle_ms(now, None, None));
        assert_eq!(Some(1_000), idle_ms(now, Some(now - 1_000), None));
        assert_eq!(Some(1_000), idle_ms(now, None, Some(now - 1_000)));
        // The hook saw a key that GetLastInputInfo hasn't recorded yet.
        assert_eq!(Some(50), idle_ms(now, Some(now - 70_000), Some(now - 50)));
        // A hook tick from earlier in this away period, with newer input since.
        assert_eq!(Some(50), idle_ms(now, Some(now - 50), Some(now - 70_000)));
        // Across the tick wrap: the last input before the wrap, the hook's just after it.
        let now = 200;
        assert_eq!(Some(100), idle_ms(now, Some(u32::MAX - 1_000), Some(100)));
        // Windows' last input 25 days old (over half the tick range) and a fresh hook tick: idle is the hook's
        // 0.1 s, which a signed difference of the two ticks got wrong.
        let now = 30 * DAY_MS;
        let stale = now.wrapping_sub(25 * DAY_MS);
        assert_eq!(Some(100), idle_ms(now, Some(stale), Some(now - 100)));
        let now: u32 = 5_000;
        let stale = now.wrapping_sub(25 * DAY_MS);
        assert_eq!(Some(100), idle_ms(now, Some(stale), Some(now - 100)));
    }
    #[test]
    fn an_expired_hook_tick_is_dropped_before_it_decides_idle() {
        let now: u32 = 100_000;
        let input = InputSnapshot {
            now,
            last_input: Some(now - 90_000),
        };
        // Fresh: kept, and idle is the hook's.
        let mut hook = Some(now - 1_000);
        assert_eq!(1., input.idle_seconds(&mut hook));
        assert_eq!(Some(now - 1_000), hook);
        // 15 s old: dropped first, so idle is Windows' 90 s.
        let mut hook = Some(now - 15_000);
        assert_eq!(90., input.idle_seconds(&mut hook));
        assert_eq!(None, hook);
        // Windows has caught up: dropped, and idle is the same input's age.
        let input = InputSnapshot {
            now,
            last_input: Some(now - 1_000),
        };
        let mut hook = Some(now - 1_000);
        assert_eq!(1., input.idle_seconds(&mut hook));
        assert_eq!(None, hook);
    }
    #[test]
    fn a_tick_just_ahead_of_now_is_zero_ms_old_not_49_days() {
        let now: u32 = 100_000;
        assert_eq!(0, tick_age_ms(now, now + 1));
        assert_eq!(0, tick_age_ms(now, now + FUTURE_TICK_SLACK_MS));
        assert_eq!(Some(0), idle_ms(now, Some(now + 1), None));
        assert_eq!(Some(0), idle_ms(now, Some(now - 90_000), Some(now + 1)));
        // Just ahead across the wrap.
        assert_eq!(0, tick_age_ms(u32::MAX, 0));
        // Further ahead than the slack: read as an input from almost 49.7 days ago, as before.
        assert_eq!(
            u32::MAX - FUTURE_TICK_SLACK_MS,
            tick_age_ms(now, now + FUTURE_TICK_SLACK_MS + 1)
        );
        // The hook's tick 1 ms ahead is kept while Windows lags.
        assert!(hook_tick_kept(now, Some(now - 90_000), now + 1));
    }
}
