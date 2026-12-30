//! The editor started ahead of the click (`glimpse edit --standby <ready>`): the resident starts one when a
//! screenshot's corner card appears, so a click finds a process that is already loaded and warmed (`warm_up`) instead
//! of paying for process creation and loading, 100 to 400 ms of the click's 223 to 512 ms on a desktop PC and the VM
//! (`docs/performance.md`, Interaction latency). A click that finds none starts one and hands it over at once, so
//! every editor starts this way. The resident's end is [`Standby`]; the editor's end is [`wait`] and [`shown`].
//!
//! The hand-over is two messages on the standby's stdin, an anonymous pipe. Once the shot is saved, the resident
//! sends the editor's arguments (`Standby::prepare`), and the standby opens the card unshown, so its picture decodes
//! before the click; the click sends one byte (`Standby::show`), and the standby only shows the card. A card that
//! goes without a click just closes the pipe, and the standby, reading end of file, exits without
//! showing anything; a resident that crashes closes it too. The arguments go as a count of UTF-16 code units and the
//! units, each argument ended by a 0 unit, so any path Windows allows passes unchanged (`frame`).
//!
//! The resident prepares a standby as soon as the private copy is written, while the lossless WebP save may still
//! be writing for a second or more (`docs/decisions.md`, 2026-11-21): the shot's arguments then name the save's
//! target with `--from` the private copy, and the standby opens the copy in the file's place (`stand_in.rs`). When
//! the save lands, the resident sends one more message, `LANDED` and a frame with the saved path
//! (`Standby::land`, or `Landing::send` once the click has shown the editor, since the pipe then stays open for it),
//! and the editor's card takes the file over (`Card::take_over`). A save that fails sends nothing.
//!
//! `<ready>` is an inherited event the editor sets once its card shows its first complete frame ([`shown`]); the
//! corner card stays until then (cohesion rule 4). `WaitForInputIdle` can't say it for a standby: Windows reported
//! the standby input-idle while it was still waiting for its arguments (a desktop PC, 2026-11-18).
//!
//! The standby is started with `STARTF_FORCEOFFFEEDBACK`: Windows otherwise shows the "working in background" pointer
//! for up to 7 s after a process starts, until it goes idle, which after every screenshot would be a busy pointer
//! for nothing.

use std::{
    ffi::OsString,
    io::Read,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    sync::{
        atomic::{AtomicIsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows::Win32::UI::WindowsAndMessaging::{MsgWaitForMultipleObjects, QS_ALLINPUT};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation, WAIT_OBJECT_0},
        System::{
            Pipes::CreatePipe,
            Threading::{
                CreateEventW, CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
                InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                PROCESS_INFORMATION, STARTF_FORCEOFFFEEDBACK, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, SetEvent,
                UpdateProcThreadAttribute, WaitForMultipleObjects,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};

/// The command-line flag that makes `glimpse edit` a standby.
pub(crate) const FLAG: &str = "--standby";
/// The longest a standby waits for its arguments. The resident closes the pipe once the card is gone, which is
/// seconds after the shot unless the pointer rests on it; this only ends a standby whose resident hung.
const WAIT_AT_MOST: Duration = Duration::from_secs(30 * 60);
/// One path's most UTF-16 units, with its closing 0: Windows' long-path limit, 32,767.
const PATH_UNITS: usize = 32_768;
/// The most a hand-over may hold: two paths and a flag, with room to spare. More than that is not from the
/// resident, and the standby ignores it.
const MOST_UNITS: usize = 3 * PATH_UNITS;

/// The editor sets the ready event (`shown`) here once its card has shown; 0 when it has none.
static READY: AtomicIsize = AtomicIsize::new(0);

/// An editor process waiting for its arguments, owned by the resident.
pub(crate) struct Standby {
    editor: Editor,
    /// The write end of the standby's stdin. Dropping it without a hand-over ends the standby.
    input: std::fs::File,
    /// Whether `prepare` sent the shot. A standby belongs to one capture, so what it sent is what the click opens.
    prepared: bool,
}

/// The write end of a shown editor's stdin, kept while the shot's save is still writing; dropping it, as for a save
/// that failed, closes the pipe, and the editor stays on the private copy.
pub(crate) struct Landing(std::fs::File);

impl Landing {
    /// The save landed at `saved`: the editor's card takes it over. Closes the pipe.
    pub(crate) fn send(mut self, saved: &Path) -> std::io::Result<()> {
        write_landed(&mut self.0, saved)
    }
}

/// An editor process that has its arguments: what the card's click waits on.
pub(crate) struct Editor {
    process: OwnedHandle,
    pub pid: u32,
    /// Set by the editor once its card shows its first complete frame.
    ready: OwnedHandle,
}

/// How an editor's open ended, as far as the corner card cares.
#[derive(Debug, PartialEq)]
pub(crate) enum Opened {
    /// Its card is on screen.
    Shown,
    /// It exited before showing a card (a crash, or a file it couldn't open).
    Exited,
    /// Nothing within the wait.
    TimedOut,
}

impl Editor {
    /// Waits up to `timeout_ms` for the editor's card to show, or for the process to end first.
    pub(crate) fn wait_shown(&self, timeout_ms: u32) -> Opened {
        let handles = [HANDLE(self.ready.as_raw_handle()), HANDLE(self.process.as_raw_handle())];
        // SAFETY: a wait on two handles this struct owns.
        let woke = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
        match woke.0.wrapping_sub(WAIT_OBJECT_0.0) {
            0 => Opened::Shown,
            1 => Opened::Exited,
            _ => Opened::TimedOut,
        }
    }
}

impl Standby {
    /// Starts `exe edit --standby <ready>` (the front copy, `main::editor_exe`) with the pointer feedback off.
    pub(crate) fn start(exe: &Path) -> std::io::Result<Standby> {
        let (read, write) = pipe()?;
        // SAFETY: a plain event, manual-reset and unset, not inheritable; its handle is owned right after.
        let ready = unsafe { OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None)?.0) };
        let inherited = [HANDLE(read.as_raw_handle()), HANDLE(ready.as_raw_handle())];
        let attributes = HandleList::new(&inherited)?;
        let mut command_line: Vec<u16> = wide(&sill::uiaccess::join_arguments(&[
            exe.as_os_str().to_owned(),
            "edit".into(),
            FLAG.into(),
            (ready.as_raw_handle() as isize).to_string().into(),
        ]));
        command_line.push(0);
        let application: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
        let startup = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: size_of::<STARTUPINFOEXW>() as u32,
                dwFlags: STARTF_USESTDHANDLES | STARTF_FORCEOFFFEEDBACK,
                hStdInput: inherited[0],
                ..Default::default()
            },
            lpAttributeList: attributes.list,
        };
        let mut info = PROCESS_INFORMATION::default();
        // The two handles are inheritable only around this call, and the handle list keeps the child from inheriting
        // any other inheritable handle of this process (another standby's, a recorder's pipes). A process another
        // thread starts meanwhile may inherit these two as well, which is harmless: what keeps a standby waiting is
        // the pipe's write end, and that is never inheritable.
        set_inherit(&inherited, true)?;
        // SAFETY: every pointer refers to a local that outlives the call; the child gets this process's token
        // (`main::editor_exe`).
        let started = unsafe {
            CreateProcessW(
                PCWSTR(application.as_ptr()),
                Some(PWSTR(command_line.as_mut_ptr())),
                None,
                None,
                true,
                EXTENDED_STARTUPINFO_PRESENT,
                None,
                PCWSTR::null(),
                &startup.StartupInfo,
                &mut info,
            )
        };
        // A process another thread starts later must not inherit the event (the read end goes below).
        set_inherit(&inherited[1..], false)?;
        started?;
        // SAFETY: CreateProcessW returned these two handles for this process to own.
        let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess.0) };
        drop(unsafe { OwnedHandle::from_raw_handle(info.hThread.0) });
        // The child holds its own copy of the read end; this one goes, so the child alone can read the pipe.
        drop(read);
        Ok(Standby { editor: Editor { process, pid: info.dwProcessId, ready }, input: write.into(), prepared: false })
    }

    /// The standby's process ID, for `AllowSetForegroundWindow` before the click shows it.
    pub(crate) fn pid(&self) -> u32 {
        self.editor.pid
    }

    /// Hands the editor its arguments, so it opens the shot's card unshown and decodes the picture before the click.
    /// Fails when the standby has already gone (it crashed); a standby takes one shot.
    pub(crate) fn prepare(&mut self, arguments: &[OsString]) -> std::io::Result<()> {
        use std::io::Write;
        if self.prepared {
            return Err(std::io::Error::other("the standby already has its shot"));
        }
        // The pipe holds a whole frame (`pipe`), so this never waits on the standby's reader.
        self.input.write_all(&frame(arguments))?;
        self.prepared = true;
        Ok(())
    }

    /// Whether `prepare` has sent the shot.
    pub(crate) fn is_prepared(&self) -> bool {
        self.prepared
    }

    /// The save landed at `saved` before the click: the prepared editor, open on the private copy, takes the file
    /// over before it shows.
    pub(crate) fn land(&mut self, saved: &Path) -> std::io::Result<()> {
        write_landed(&mut self.input, saved)
    }

    /// The click: the prepared editor shows its card. The stdin's write end comes back as a `Landing`; drop it to
    /// close the pipe, or keep it while the save is still writing.
    pub(crate) fn show(mut self) -> std::io::Result<(Editor, Landing)> {
        use std::io::Write;
        self.input.write_all(&[SHOW])?;
        Ok((self.editor, Landing(self.input)))
    }

    /// `prepare` and `show` at once, for a click that found the standby without its shot.
    pub(crate) fn hand_over(mut self, arguments: &[OsString]) -> std::io::Result<(Editor, Landing)> {
        self.prepare(arguments)?;
        self.show()
    }
}

/// `LANDED` and the saved path's frame. The pipe holds it besides the shot (`PIPE_BYTES`), so this never waits.
fn write_landed(input: &mut std::fs::File, saved: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let mut bytes = vec![LANDED];
    bytes.extend(frame(&[saved.as_os_str().to_owned()]));
    input.write_all(&bytes)
}

/// The editor's end of `<ready>`: the handle value from the command line, kept for `shown`. False when `value`
/// isn't a handle value.
pub(crate) fn keep_ready(value: &std::ffi::OsStr) -> bool {
    match value.to_str().and_then(|v| v.parse::<isize>().ok()).filter(|&v| v != 0) {
        Some(handle) => {
            READY.store(handle, Ordering::Relaxed);
            true
        }
        None => false,
    }
}

/// The editor's card shows its first complete frame: tells the resident, once (`Editor::wait_shown`).
pub(crate) fn shown() {
    let handle = READY.swap(0, Ordering::Relaxed);
    if handle != 0 {
        // SAFETY: the event the resident made inheritable for this process, named on its command line; set once,
        // then closed. A failure leaves the resident's wait to its timeout.
        unsafe {
            let _ = SetEvent(HANDLE(handle as *mut _));
            let _ = CloseHandle(HANDLE(handle as *mut _));
        }
    }
}

/// What the resident sends on the standby's stdin.
#[derive(Debug, PartialEq)]
enum Message {
    /// The shot's arguments (`Standby::prepare`).
    Arguments(Vec<OsString>),
    /// The click (`Standby::show`).
    Show,
    /// The shot's save landed at this path (`Standby::land`, `Landing::send`).
    Landed(std::path::PathBuf),
    /// The pipe closed (the card went without a click, or the resident is gone), or what came isn't a hand-over.
    End,
}

/// The byte `Standby::show` sends after the arguments.
const SHOW: u8 = 1;
/// The byte before the saved path's frame (`write_landed`).
const LANDED: u8 = 2;

/// The arguments as one message: the count of UTF-16 units (u32, little-endian), then the units (`encode`).
fn frame(arguments: &[OsString]) -> Vec<u8> {
    let units = encode(arguments);
    let mut bytes = (units.len() as u32).to_le_bytes().to_vec();
    bytes.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
    bytes
}

/// Reads the arguments, then the click and the save's landing in either order, from `input`, handing each to
/// `send`; ends with `End` when the pipe closes or at the first thing that isn't a message.
fn read_messages(mut input: impl Read, mut send: impl FnMut(Message)) {
    let Some(arguments) = read_frame(&mut input, MOST_UNITS) else { return send(Message::End) };
    send(Message::Arguments(arguments));
    let mut tag = [0u8; 1];
    while input.read_exact(&mut tag).is_ok() {
        match tag[0] {
            SHOW => send(Message::Show),
            LANDED => match read_frame(&mut input, PATH_UNITS).as_deref() {
                Some([saved]) => send(Message::Landed(saved.into())),
                _ => break,
            },
            _ => break,
        }
    }
    send(Message::End)
}

/// One `frame` of at most `most` units, decoded; None when it's cut, too long, or malformed.
fn read_frame(input: &mut impl Read, most: usize) -> Option<Vec<OsString>> {
    let mut count = [0u8; 4];
    input.read_exact(&mut count).ok()?;
    let count = u32::from_le_bytes(count) as usize;
    if count > most {
        return None;
    }
    let mut bytes = vec![0u8; count * 2];
    input.read_exact(&mut bytes).ok()?;
    decode(&bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect::<Vec<_>>())
}

/// What the standby does next, after `Handover::poll`.
pub(crate) enum Next {
    /// Nothing yet: pump messages and `Handover::wait`.
    Wait,
    /// The shot's save landed here before the click: the unshown card takes it over.
    Landed(std::path::PathBuf),
    /// The click came: show the card.
    Show,
    /// The card went without a click, or the wait ran past `WAIT_AT_MOST`: end without showing anything.
    Cancel,
}

/// The editor's end of the hand-over: a thread reads stdin (`read_messages`) and wakes the UI thread for each
/// message, through an event and the `wake` given to `listen`, so the UI thread can pump its card's messages
/// meanwhile, and a landing that comes after the click reaches the shown editor's loop.
pub(crate) struct Handover {
    received: mpsc::Receiver<Message>,
    woke: std::sync::Arc<OwnedHandle>,
    until: Instant,
}

impl Handover {
    pub(crate) fn listen(wake_loop: fn()) -> windows::core::Result<Handover> {
        // SAFETY: a plain auto-reset event, unset, owned right after.
        let woke = std::sync::Arc::new(unsafe { OwnedHandle::from_raw_handle(CreateEventW(None, false, false, None)?.0) });
        let (sent, received) = mpsc::channel();
        let wake = woke.clone();
        // A read still blocked when the standby ends goes with the process.
        let _reader = std::thread::Builder::new().name("glimpse standby".into()).spawn(move || {
            read_messages(std::io::stdin().lock(), |message| {
                // The receiver is gone only once the standby is ending.
                let _ = sent.send(message);
                // SAFETY: sets the event this thread shares with the UI thread.
                let _ = unsafe { SetEvent(HANDLE(wake.as_raw_handle())) };
                wake_loop();
            });
        });
        Ok(Handover { received, woke, until: Instant::now() + WAIT_AT_MOST })
    }

    /// Waits for the shot's arguments; None when the card went without them or the wait ran out.
    pub(crate) fn arguments(&mut self) -> Option<Vec<OsString>> {
        match self.received.recv_timeout(self.until.saturating_duration_since(Instant::now())) {
            Ok(Message::Arguments(arguments)) => Some(arguments),
            _ => None,
        }
    }

    pub(crate) fn poll(&mut self) -> Next {
        match self.received.try_recv() {
            Ok(Message::Show) => Next::Show,
            Ok(Message::Landed(saved)) => Next::Landed(saved),
            Ok(_) | Err(mpsc::TryRecvError::Disconnected) => Next::Cancel,
            Err(mpsc::TryRecvError::Empty) if Instant::now() >= self.until => Next::Cancel,
            Err(mpsc::TryRecvError::Empty) => Next::Wait,
        }
    }

    /// After the click: where the shot's save landed, once the resident says. The pipe closing means it won't.
    pub(crate) fn landed(&mut self) -> Option<std::path::PathBuf> {
        match self.received.try_recv() {
            Ok(Message::Landed(saved)) => Some(saved),
            _ => None,
        }
    }

    /// Waits for a message on this thread or the next hand-over message, whichever comes first.
    pub(crate) fn wait(&self) {
        let left = self.until.saturating_duration_since(Instant::now()).as_millis().min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: a plain wait on this struct's event and the thread's message queue.
        unsafe {
            MsgWaitForMultipleObjects(Some(&[HANDLE(self.woke.as_raw_handle())]), false, left, QS_ALLINPUT);
        }
    }
}

/// What a standby loads before it waits, so the click doesn't: the graphics DLLs and a software device's first
/// creation (`peep_viewer::Gfx`), DirectWrite's system fonts (the title row), and the viewer's codecs and SVG
/// fonts (`peep_viewer::warm_up`). A failure only leaves that part cold.
pub(crate) fn warm_up() {
    peep_viewer::warm_up();
    if let Ok(gfx) = peep_viewer::Gfx::new()
        && let Ok(format) =
            gfx.format("Segoe UI", WARM_TEXT_SIZE, windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT_NORMAL)
    {
        let _ = gfx.layout("Glimpse", &format, WARM_TEXT_SIZE * 10.0, WARM_TEXT_SIZE * 2.0);
    }
}

/// Any size will do: laying out one line loads the font family once for the process.
const WARM_TEXT_SIZE: f32 = 12.0;

/// Each argument as UTF-16 units followed by a 0 unit.
fn encode(arguments: &[OsString]) -> Vec<u16> {
    arguments.iter().flat_map(|a| a.encode_wide().chain([0])).collect()
}

/// The arguments `encode` made; None for nothing (the card went without a click) or units that don't end in 0.
fn decode(units: &[u16]) -> Option<Vec<OsString>> {
    let (last, body) = units.split_last()?;
    if *last != 0 {
        return None;
    }
    Some(body.split(|&u| u == 0).map(OsString::from_wide).collect())
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// The pipe's buffer: the largest shot frame (`MOST_UNITS` units after the count), the show byte, and a landing
/// (its byte and a path's frame), so the resident's writes never wait for a standby that is still loading or warming
/// up.
const PIPE_BYTES: u32 = (4 + MOST_UNITS * 2 + 1 + 1 + 4 + PATH_UNITS * 2) as u32;

/// An anonymous pipe for the standby's stdin, both ends not inheritable (`Standby::start` lends the read end).
fn pipe() -> std::io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
    // SAFETY: both out-pointers are locals; the handles are owned right after.
    unsafe { CreatePipe(&mut read, &mut write, None, PIPE_BYTES) }?;
    // SAFETY: CreatePipe returned these handles for this process to own.
    Ok(unsafe { (OwnedHandle::from_raw_handle(read.0), OwnedHandle::from_raw_handle(write.0)) })
}

/// Turns inheritance on or off for handles this process owns.
fn set_inherit(handles: &[HANDLE], on: bool) -> std::io::Result<()> {
    let flags = if on { HANDLE_FLAG_INHERIT } else { HANDLE_FLAGS(0) };
    for &handle in handles {
        // SAFETY: a plain call on a handle the caller owns.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, flags) }?;
    }
    Ok(())
}

/// A process attribute list naming the only handles a child inherits (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`).
struct HandleList<'a> {
    /// The list's opaque storage, sized by the first `InitializeProcThreadAttributeList` call. Boxed, so `list`
    /// stays valid when the struct moves.
    _storage: Box<[usize]>,
    /// Points into `_storage`, initialized.
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    /// The handles the list points at; borrowed so they outlive it.
    _handles: &'a [HANDLE],
}

impl<'a> HandleList<'a> {
    fn new(handles: &'a [HANDLE]) -> std::io::Result<HandleList<'a>> {
        let mut bytes = 0usize;
        // SAFETY: the sizing call; it fails with ERROR_INSUFFICIENT_BUFFER by design and only writes `bytes`.
        let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut bytes) };
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())].into_boxed_slice();
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
        // SAFETY: `storage` has the size Windows asked for.
        unsafe { InitializeProcThreadAttributeList(Some(list), 1, None, &mut bytes) }?;
        // Built only once initialized, so `drop` always deletes an initialized list.
        let built = HandleList { _storage: storage, list, _handles: handles };
        // SAFETY: the list is initialized, and `handles` outlives it (`_handles`).
        unsafe {
            UpdateProcThreadAttribute(
                built.list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast()),
                size_of_val(handles),
                None,
                None,
            )
        }?;
        Ok(built)
    }
}

impl Drop for HandleList<'_> {
    fn drop(&mut self) {
        // SAFETY: `new` initialized the list before building this struct.
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_standby_starts_with_only_its_own_handles_and_its_exit_is_seen() {
        // The test binary stands in for glimpse.exe: it rejects `--standby` and exits at once, which is enough to
        // check that CreateProcessW takes the handle list and that `wait_shown` notices the exit.
        let exe = std::env::current_exe().unwrap();
        let standby = Standby::start(&exe).unwrap();
        assert!(standby.pid() != 0 && !standby.is_prepared());
        // The event is no longer inheritable once the child has its copy.
        let mut flags = 0u32;
        // SAFETY: a query on a handle the standby owns.
        unsafe { windows::Win32::Foundation::GetHandleInformation(HANDLE(standby.editor.ready.as_raw_handle()), &mut flags) }
            .unwrap();
        assert_eq!(flags & HANDLE_FLAG_INHERIT.0, 0);
        assert_eq!(standby.editor.wait_shown(30_000), Opened::Exited);
    }

    #[test]
    fn a_hand_over_brings_back_every_argument_unchanged() {
        let arguments: Vec<OsString> =
            ["C:\\shots\\a b \"c\".webp", "--from", "C:\\temp\\ü 1.png", ""].iter().map(OsString::from).collect();
        assert_eq!(decode(&encode(&arguments)), Some(arguments));
        // A lone surrogate is a valid Windows path unit.
        let odd = vec![OsString::from_wide(&[0xD800, 0x41])];
        assert_eq!(decode(&encode(&odd)), Some(odd));
    }

    #[test]
    fn an_empty_or_cut_hand_over_is_none() {
        assert_eq!(decode(&[]), None, "the card went without a click");
        assert_eq!(decode(&[0x41, 0x42]), None, "no closing 0");
    }

    fn messages(bytes: &[u8]) -> Vec<Message> {
        let mut all = Vec::new();
        read_messages(std::io::Cursor::new(bytes.to_vec()), |m| all.push(m));
        all
    }

    #[test]
    fn the_resident_sends_the_shot_then_the_click() {
        let arguments: Vec<OsString> = ["C:\\shots\\a.webp", "--from", "C:\\temp\\a.png"].iter().map(OsString::from).collect();
        let mut bytes = frame(&arguments);
        assert_eq!(messages(&bytes), vec![Message::Arguments(arguments.clone()), Message::End], "no click: the pipe closed");
        bytes.push(SHOW);
        assert_eq!(messages(&bytes), vec![Message::Arguments(arguments), Message::Show, Message::End]);
    }

    #[test]
    fn the_save_landing_comes_before_or_after_the_click() {
        let arguments: Vec<OsString> = ["C:\\shots\\a.webp", "--from", "C:\\temp\\a.png"].iter().map(OsString::from).collect();
        let saved = Path::new("C:\\shots\\a ü.webp");
        let landed = |bytes: &mut Vec<u8>| {
            bytes.push(LANDED);
            bytes.extend(frame(&[saved.as_os_str().to_owned()]));
        };
        let mut early = frame(&arguments);
        landed(&mut early);
        early.push(SHOW);
        let expected = vec![Message::Arguments(arguments.clone()), Message::Landed(saved.into()), Message::Show, Message::End];
        assert_eq!(messages(&early), expected, "landed while the standby waited for the click");
        let mut late = frame(&arguments);
        late.push(SHOW);
        landed(&mut late);
        let expected = vec![Message::Arguments(arguments), Message::Show, Message::Landed(saved.into()), Message::End];
        assert_eq!(messages(&late), expected, "landed after the click showed the editor");
    }

    #[test]
    fn a_cut_or_overlong_landing_ends_the_messages() {
        let mut bytes = frame(&[OsString::from("a.webp")]);
        bytes.push(SHOW);
        bytes.push(LANDED);
        bytes.extend(((PATH_UNITS as u32) + 1).to_le_bytes());
        assert_eq!(messages(&bytes), vec![Message::Arguments(vec!["a.webp".into()]), Message::Show, Message::End]);
        let mut two = frame(&[OsString::from("a.webp")]);
        two.push(LANDED);
        two.extend(frame(&[OsString::from("b.webp"), OsString::from("c.webp")]));
        assert_eq!(messages(&two), vec![Message::Arguments(vec!["a.webp".into()]), Message::End], "a landing names one file");
    }

    #[test]
    fn a_closed_cut_or_oversized_hand_over_ends_the_standby() {
        assert_eq!(messages(&[]), vec![Message::End], "the card went without a shot");
        assert_eq!(messages(&frame(&[OsString::from("a.webp")])[..5]), vec![Message::End], "cut short");
        assert_eq!(messages(&((MOST_UNITS as u32 + 1).to_le_bytes())), vec![Message::End], "too long");
    }
}
