//! A single ordered reader: pictures and logos cannot let removals overtake arrivals.
use super::paths::log;
use banners::notices::{self, Notice};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use windows::{
    Foundation::TypedEventHandler,
    Storage::Streams::DataReader,
    UI::Notifications::{
        Management::{UserNotificationListener, UserNotificationListenerAccessStatus},
        NotificationKinds, UserNotification, UserNotificationChangedEventArgs,
        UserNotificationChangedKind,
    },
    Win32::{
        Foundation::{E_ACCESSDENIED, E_FAIL, HWND, LPARAM, WPARAM},
        System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize},
        UI::WindowsAndMessaging::PostMessageW,
    },
    core::{Error, Result},
};

pub enum Event {
    Ready(bool),
    Arrived(Box<Notice>, Option<Vec<u8>>),
    Removed(u32),
    Problem(String),
}
pub use super::messages::controller::LISTENER as MESSAGE;
/// The tray's line for a reader that failed for a reason the user can't fix.
pub const READ_FAILED: &str = "Couldn't read notifications. Restart Banners to try again";
/// Why the reader stopped.
#[derive(Debug)]
enum Failure {
    /// Notification access is off for Banners, the one cause the user can fix in Settings.
    Denied,
    Other(Error),
}
impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        if error.code() == E_ACCESSDENIED {
            Self::Denied
        } else {
            Self::Other(error)
        }
    }
}
impl Failure {
    /// The tray's line. The error itself goes to the log only.
    fn line(&self) -> &'static str {
        match self {
            Self::Denied => {
                "Couldn't read notifications. Allow Banners in notification privacy settings, then restart Banners"
            }
            Self::Other(_) => READ_FAILED,
        }
    }
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied => f.write_str("notification access is off"),
            Self::Other(error) => write!(f, "{error}"),
        }
    }
}
enum Change {
    Access(std::result::Result<(), Failure>),
    Id(u32, bool),
    Snapshot(u32, UserNotification),
    /// Windows wrote its toast store (`toast_store::folder`).
    Store,
    Stop,
}
#[derive(Default)]
struct OrderingGuard {
    known: HashSet<u32>,
    gone: HashSet<u32>,
    gone_before: HashSet<u32>,
}
impl OrderingGuard {
    /// Whether this id must not be delivered as an arrival: already delivered, or removed (a
    /// removal's tombstone is set by the event callback while an arrival is still being read).
    fn rejects_arrival(&self, id: u32) -> bool {
        self.known.contains(&id) || self.gone.contains(&id) || self.gone_before.contains(&id)
    }
    /// Whether a snapshot listing these ids would remove a known toast or deliver a new one.
    /// When it would not, the poll can skip the full snapshot without changing its outcome.
    fn snapshot_matters(&self, ids: &HashSet<u32>) -> bool {
        self.known.iter().any(|id| !ids.contains(id))
            || ids.iter().any(|id| {
                !self.known.contains(id)
                    && !self.gone.contains(id)
                    && !self.gone_before.contains(id)
            })
    }
}

// Poll periods from the C# ListenerSource.cs:20 (also AGENTS.md): a ten-second backstop when
// NotificationChanged events arrive, and a two-second poll without package identity.
const POLL_WITH_EVENTS: Duration = Duration::from_secs(10);
const POLL_ONLY: Duration = Duration::from_secs(2);
// With the toast store watched, the poll runs after each store write instead, and the timed poll is only a
// backstop for a missed directory notification. Chosen bound, not measured: Windows reported every store write
// within 7 s on a laptop (2026-11-26, `docs/performance.md`, "Idle CPU").
const POLL_WITH_STORE_WATCH: Duration = Duration::from_secs(60);
// How long after a store write the poll waits, so the NotificationChanged event for the same toast (sent at the
// same moment) is read first and the store's ids match what the reader knows, sparing a full snapshot; a burst of
// writes also collapses into one poll. Chosen bound, not measured.
const STORE_SETTLE: Duration = Duration::from_secs(1);

pub struct Source {
    stop: mpsc::Sender<Change>,
    worker: Option<thread::JoinHandle<()>>,
    _access: Option<windows_future::IAsyncOperation<UserNotificationListenerAccessStatus>>,
}
impl Drop for Source {
    fn drop(&mut self) {
        // A send fails only when the reader already ended, which is what Stop asks for;
        // join only reports a reader panic, and shutdown has nothing to do about one.
        let _ = self.stop.send(Change::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl Source {
    pub fn start(hwnd: HWND, output: mpsc::Sender<Event>) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let stop = tx.clone();
        // RequestAccessAsync must begin on the UI thread, as in ListenerSource.StartAsync.
        let access = match UserNotificationListener::Current().and_then(|l| l.RequestAccessAsync())
        {
            Ok(operation) => {
                let answer = tx.clone();
                if let Err(error) = operation.when(move |result| {
                    let result = result.map_err(Failure::from).and_then(access);
                    // These sends fail only after the reader ended (Quit), when nobody
                    // waits for the access answer anymore.
                    let _ = answer.send(Change::Access(result));
                }) {
                    let _ = tx.send(Change::Access(Err(error.into())));
                }
                Some(operation)
            }
            Err(error) => {
                // The reader hasn't started yet and owns the receiver, so this can't fail.
                let _ = tx.send(Change::Access(Err(error.into())));
                None
            }
        };
        let handle = hwnd.0 as isize;
        let worker = thread::Builder::new()
            .name("Banners listener".into())
            .spawn(move || {
                let emit = |event| {
                    if output.send(event).is_ok() {
                        unsafe {
                            // Fails only when the controller is gone (shutdown) or its queue
                            // is full; the event waits in `output` for the next drain.
                            let _ = PostMessageW(
                                Some(HWND(handle as *mut _)),
                                MESSAGE,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                };
                unsafe {
                    // A failure surfaces on the first WinRT call in `read`, which reports it.
                    let _ = RoInitialize(RO_INIT_MULTITHREADED);
                }
                if let Err(failure) = read(tx, rx, &emit) {
                    log(&format!("notification reader: {failure}"));
                    emit(Event::Problem(failure.line().into()));
                    emit(Event::Ready(false));
                }
            })
            .map_err(|e| windows::core::Error::new(E_FAIL, e.to_string()))?;
        Ok(Self {
            stop,
            worker: Some(worker),
            _access: access,
        })
    }
}

fn access(status: UserNotificationListenerAccessStatus) -> std::result::Result<(), Failure> {
    if status == UserNotificationListenerAccessStatus::Allowed {
        Ok(())
    } else {
        Err(Failure::Denied)
    }
}

fn read(
    tx: mpsc::Sender<Change>,
    rx: mpsc::Receiver<Change>,
    emit: &impl Fn(Event),
) -> std::result::Result<(), Failure> {
    loop {
        match rx.recv() {
            Ok(Change::Access(Ok(()))) => break,
            Ok(Change::Access(Err(failure))) => return Err(failure),
            Ok(Change::Stop) | Err(_) => return Ok(()),
            _ => {}
        }
    }
    let listener = UserNotificationListener::Current()?;
    let guard = Arc::new(Mutex::new(OrderingGuard::default()));
    let current = listener
        .GetNotificationsAsync(NotificationKinds::Toast)?
        .join()?;
    for n in &current {
        guard.lock().unwrap().known.insert(n.Id()?);
    }
    log(&format!(
        "{} existing toasts ignored",
        guard.lock().unwrap().known.len()
    ));
    let store_tx = tx.clone();
    let callback_guard = guard.clone();
    let callback =
        TypedEventHandler::<UserNotificationListener, UserNotificationChangedEventArgs>::new(
            move |_, args| {
                if let Some(args) = args.as_ref() {
                    let id = args.UserNotificationId()?;
                    let removed = args.ChangeKind()? == UserNotificationChangedKind::Removed;
                    if removed {
                        callback_guard.lock().unwrap().gone.insert(id);
                    }
                    // Fails only after the reader ended (Quit); the event is moot then.
                    let _ = tx.send(Change::Id(id, removed));
                }
                Ok(())
            },
        );
    let token = listener.NotificationChanged(&callback);
    let subscribed = token.is_ok();
    // The watcher stops (and drops its sender) when `read` returns.
    let store_watch = subscribed
        .then(|| {
            let folder = super::toast_store::folder()?;
            let changed = store_tx.clone();
            let watch = super::watcher::Watcher::new(
                &folder,
                false,
                super::toast_store::is_store_file,
                move || {
                    // Fails only after the reader ended (Quit).
                    let _ = changed.send(Change::Store);
                },
            );
            watch
                .map_err(|e| log(&format!("watch {}: {e}", folder.display())))
                .ok()
        })
        .flatten();
    drop(store_tx);
    let interval = match (subscribed, store_watch.is_some()) {
        (true, true) => POLL_WITH_STORE_WATCH,
        (true, false) => POLL_WITH_EVENTS,
        (false, _) => POLL_ONLY,
    };
    log(match (subscribed, store_watch.is_some()) {
        (true, true) => "listener started (event+store watch)",
        (true, false) => "listener started (event+poll)",
        (false, _) => "NotificationChanged unavailable; polling only",
    });
    emit(Event::Ready(true));
    let mut next_poll = Instant::now() + interval;
    let mut store_written = false;
    loop {
        let change = match rx.recv_timeout(next_poll.saturating_duration_since(Instant::now())) {
            Ok(Change::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(Change::Store) => {
                next_poll = next_poll.min(Instant::now() + STORE_SETTLE);
                None
            }
            Ok(change) => Some(change),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Only the ids known before this snapshot may be declared removed.
                let before = {
                    let mut g = guard.lock().unwrap();
                    g.gone_before = std::mem::take(&mut g.gone);
                    g.known.clone()
                };
                // The snapshot dominated idle CPU, as the C# source notes. Windows' toast store
                // gives the same id set cheaply; take the snapshot only when it could change something.
                // An unreadable store falls back to the snapshot.
                let matters = super::toast_store::toast_ids()
                    .is_none_or(|ids| guard.lock().unwrap().snapshot_matters(&ids));
                let snapshot = matters.then(|| {
                    listener
                        .GetNotificationsAsync(NotificationKinds::Toast)
                        .and_then(|a| a.join())
                        .and_then(|current| {
                            current
                                .into_iter()
                                .map(|n| n.Id().map(|id| (id, n)))
                                .collect::<Result<Vec<_>>>()
                        })
                });
                if let Some(Err(error)) = &snapshot {
                    log(&format!("notification reader, poll: {error}"));
                    // Access taken away while Banners runs: no card can come anymore, so the reader ends, which
                    // gives the apps their own banners back. Any other failure may pass by the next poll.
                    if listener
                        .GetAccessStatus()
                        .is_ok_and(|status| status == UserNotificationListenerAccessStatus::Denied)
                    {
                        return Err(Failure::Denied);
                    }
                }
                if let Some(Ok(mut all)) = snapshot {
                    let ids: HashSet<_> = all.iter().map(|(id, _)| *id).collect();
                    for id in before.difference(&ids) {
                        guard.lock().unwrap().gone.insert(*id);
                        if let Err(e) = process(Change::Id(*id, true), &listener, &guard, emit) {
                            log(&format!("reading removal: {e}"));
                        }
                    }
                    // Drain event removals first; their tombstones reject this possibly stale snapshot.
                    let mut stopping = false;
                    while let Ok(change) = rx.try_recv() {
                        if matches!(change, Change::Stop) {
                            stopping = true;
                            break;
                        }
                        // A store write during this snapshot may be one it missed: poll again after it.
                        store_written |= matches!(change, Change::Store);
                        if let Err(e) = process(change, &listener, &guard, emit) {
                            log(&format!("reading toast: {e}"));
                        }
                    }
                    if stopping {
                        break;
                    }
                    // Known and withdrawn ids cannot arrive again. Avoid their unused WinRT text/date reads.
                    {
                        let g = guard.lock().unwrap();
                        all.retain(|(id, _)| {
                            !g.known.contains(id)
                                && !g.gone.contains(id)
                                && !g.gone_before.contains(id)
                        });
                    }
                    // C# OrderBy caches each key; ordinary sort_by_key repeatedly crosses COM.
                    all.sort_by_cached_key(|(_, n)| {
                        n.CreationTime().map(|t| t.UniversalTime).unwrap_or(0)
                    });
                    for (id, n) in all {
                        if let Err(e) = process(Change::Snapshot(id, n), &listener, &guard, emit) {
                            log(&format!("reading snapshot: {e}"));
                        }
                    }
                }
                next_poll = Instant::now()
                    + if std::mem::take(&mut store_written) {
                        STORE_SETTLE
                    } else {
                        interval
                    };
                None
            }
        };
        if let Some(change) = change
            && let Err(e) = process(change, &listener, &guard, emit)
        {
            log(&format!("reading toast: {e}"));
        }
    }
    if let Ok(token) = token {
        // The reader is ending; a stale subscription only posts to a closed channel.
        let _ = listener.RemoveNotificationChanged(token);
    }
    Ok(())
}

fn process(
    change: Change,
    listener: &UserNotificationListener,
    guard: &Mutex<OrderingGuard>,
    emit: &impl Fn(Event),
) -> Result<()> {
    let (id, notification) = match change {
        Change::Id(id, true) => {
            guard.lock().unwrap().known.remove(&id);
            emit(Event::Removed(id));
            return Ok(());
        }
        Change::Id(id, false) => (id, None),
        Change::Snapshot(id, n) => (id, Some(n)),
        Change::Stop | Change::Access(_) | Change::Store => return Ok(()),
    };
    {
        if guard.lock().unwrap().rejects_arrival(id) {
            return Ok(());
        }
    }
    // Timing for BANNERS-43 (decided 2026-11-12: measure before moving the picture off the ordered reader).
    let started = Instant::now();
    let n = if let Some(n) = notification {
        n
    } else {
        listener.GetNotification(id)?
    };
    let app = n.AppInfo()?;
    let aumid = app.AppUserModelId()?.to_string();
    let name = app.DisplayInfo()?.DisplayName()?.to_string();
    let mut texts = vec![];
    if let Ok(binding) = n
        .Notification()?
        .Visual()?
        .GetBinding(&windows::core::HSTRING::from("ToastGeneric"))
    {
        for text in binding.GetTextElements()? {
            texts.push(text.Text()?.to_string());
        }
    }
    let created = (n.CreationTime()?.UniversalTime / 10_000) - 11_644_473_600_000;
    let text_refs: Vec<_> = texts.iter().map(String::as_str).collect();
    let mut notice = notices::normalize(id, &aumid, Some(&name), &text_refs, created);
    // Edge reports every site's toast under its own AUMID; the site is the notifier the toast was filed under
    // (`notifier_of`). Never the text: a web page's first line is its title, for a chat or mail site the sender.
    notice.notifier = if aumid.eq_ignore_ascii_case(notices::EDGE_AUMID) {
        notifier_of(id, notice.created)
    } else {
        Some(notice.app_id.clone())
    };
    if let Some(notifier) = notice.notifier.clone() {
        notice = notices::with_site(notice, &notifier);
    }
    let read_at = Instant::now();
    notice.picture = super::toast_store::picture(id);
    let picture_at = Instant::now();
    let logo = (|| -> Result<Vec<u8>> {
        let reference = app.DisplayInfo()?.GetLogo(windows::Foundation::Size {
            Width: 64.0,
            Height: 64.0,
        })?;
        let stream = reference.OpenReadAsync()?.join()?;
        let reader = DataReader::CreateDataReader(&stream)?;
        let len = stream.Size()?;
        if len > 4 * 1024 * 1024 {
            return Ok(vec![]);
        }
        reader.LoadAsync(len as u32)?.join()?;
        let mut bytes = vec![0; len as usize];
        reader.ReadBytes(&mut bytes)?;
        Ok(bytes)
    })()
    .ok()
    .filter(|b| !b.is_empty());
    let ms = |from: Instant, to: Instant| to.duration_since(from).as_millis();
    let done = Instant::now();
    log(&format!(
        "toast {id} read in {} ms: text {} ms, picture {} ms ({}), logo {} ms; {} ms after it was created",
        ms(started, done),
        ms(started, read_at),
        ms(read_at, picture_at),
        if notice.picture.is_some() {
            "found"
        } else {
            "none"
        },
        ms(picture_at, done),
        super::paths::now() - notice.created,
    ));
    // The picture and logo reads are slow; a removal during them tombstones the id, and the
    // card must not appear after it. The queued removal still reaches the engine afterward.
    if guard.lock().unwrap().rejects_arrival(id) {
        return Ok(());
    }
    emit(Event::Arrived(Box::new(notice), logo));
    guard.lock().unwrap().known.insert(id);
    Ok(())
}

/// The notifier an Edge toast was filed under: Edge's own (`!App`) or one site's (`!https://mail.zoho.com/`), which
/// Windows settings and Banners' lease work on. Windows' toast store records it with the toast; when the store can't
/// say, the one site whose registry arrival time sits beside the toast's (`site_at`), read first because a later
/// toast from the site can replace that time during the store's retries. `None` leaves the toast native.
fn notifier_of(id: u32, created: i64) -> Option<String> {
    let sites = super::registry::site_times();
    let timed = notices::site_at(
        sites
            .iter()
            .map(|(notifier, filetime)| (notifier.as_str(), filetime / 10000 - 11_644_473_600_000)),
        created,
    );
    let stored = super::toast_store::notifier(id);
    if stored.is_none() {
        log(&format!(
            "toast {id}: the toast store doesn't name its notifier; site by arrival time: {timed:?}"
        ));
    }
    stored.or(timed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_denied_access_sends_you_to_the_privacy_settings() {
        assert!(access(UserNotificationListenerAccessStatus::Allowed).is_ok());
        for status in [
            UserNotificationListenerAccessStatus::Denied,
            UserNotificationListenerAccessStatus::Unspecified,
        ] {
            assert!(matches!(access(status), Err(Failure::Denied)));
        }
        assert!(matches!(
            Failure::from(Error::from(E_ACCESSDENIED)),
            Failure::Denied
        ));
        assert!(Failure::Denied.line().contains("privacy settings"));
        let other = Failure::from(Error::new(E_FAIL, "Reader went away"));
        assert_eq!(other.line(), READ_FAILED);
        // The code and Windows' own text are for the log.
        assert!(other.to_string().contains("0x80004005"), "{other}");
        for line in [Failure::Denied.line(), READ_FAILED] {
            assert!(line.starts_with("Couldn't read notifications. "));
            assert!(!line.contains("0x"));
        }
    }

    #[test]
    fn arrival_is_rejected_after_a_removal_during_slow_reads() {
        let mut guard = OrderingGuard::default();
        assert!(!guard.rejects_arrival(7));
        guard.gone.insert(7);
        assert!(guard.rejects_arrival(7));
        guard.gone.clear();
        guard.gone_before.insert(7);
        assert!(guard.rejects_arrival(7));
        guard.gone_before.clear();
        guard.known.insert(7);
        assert!(guard.rejects_arrival(7));
    }

    #[test]
    fn snapshot_matters_only_for_removals_and_new_ids() {
        let guard = OrderingGuard {
            known: HashSet::from([1, 2]),
            gone: HashSet::from([3]),
            gone_before: HashSet::from([4]),
        };
        assert!(!guard.snapshot_matters(&HashSet::from([1, 2])));
        assert!(!guard.snapshot_matters(&HashSet::from([1, 2, 3, 4])));
        assert!(guard.snapshot_matters(&HashSet::from([1])));
        assert!(guard.snapshot_matters(&HashSet::from([1, 2, 5])));
    }
}
