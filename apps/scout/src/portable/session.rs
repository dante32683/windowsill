//! No resident device thread or cache. During device search only, separate
//! ranking from WPD so retyping never waits behind a USB call. There is at
//! most one scan even across rapid close/reopen cycles.
use super::{Apartment, COINIT_MULTITHREADED, Catalog, Page, Visitor, wpd};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
struct Mail {
    running: bool,
    reading: Option<u64>,
    request: Option<(u64, String, usize)>,
    result: Option<(u64, Page)>,
    progress: u64,
    complete: bool,
    sources: Option<Arc<wpd::Sources>>,
    probing: bool,
    probe_pending: bool,
    changed_devices: bool,
}

#[derive(Default)]
struct Shared {
    mail: Mutex<Mail>,
    changed: Condvar,
    epoch: AtomicU64,
}

#[derive(Default)]
pub(crate) struct Session(Option<Arc<Shared>>);

impl Session {
    /// Returns true when a cancelled driver's last call has to drain first.
    /// The latest request will start automatically as soon as it returns.
    pub(crate) fn submit(
        &mut self,
        generation: u64,
        query: &str,
        limit: usize,
        wake: impl Fn() + Send + 'static,
    ) -> std::io::Result<bool> {
        let shared = self.0.get_or_insert_with(Arc::default);
        let mut mail = shared.mail.lock().unwrap();
        mail.result = None;
        mail.request = Some((generation, query.into(), limit));
        if !mail.running {
            let worker = shared.clone();
            thread::Builder::new()
                .name("scout-devices".into())
                .spawn(move || {
                    worker.run(&wake, |scan| {
                        let _com = Apartment::start(COINIT_MULTITHREADED)?;
                        let sources = Arc::new(wpd::sources()?);
                        if scan.set_sources(sources.clone()) {
                            scan.read_sources(
                                &sources,
                                |id, scan| wpd::scan_one(id, scan),
                                |scan, delay| scan.wait_for_unlock(delay),
                            );
                        }
                        Ok(())
                    });
                })?;
            mail.running = true;
        }
        shared.changed.notify_all();
        Ok(mail
            .reading
            .is_some_and(|e| e != shared.epoch.load(Ordering::Acquire)))
    }

    pub(crate) fn take(&self) -> Option<(u64, Page)> {
        self.0.as_ref()?.mail.lock().unwrap().result.take()
    }

    // Coalesce device broadcasts. A slow manager must not stall typing or the UI.
    pub(crate) fn check_devices(&self, wake: impl Fn() + Send + 'static) {
        let Some(shared) = &self.0 else { return };
        let mut mail = shared.mail.lock().unwrap();
        if mail.request.is_none() {
            return;
        }
        mail.probe_pending = true;
        if mail.probing {
            return;
        }
        let worker = shared.clone();
        mail.probing = thread::Builder::new()
            .name("scout-wpd-check".into())
            .spawn(move || {
                worker.probe(
                    || {
                        let _com = Apartment::start(COINIT_MULTITHREADED)?;
                        wpd::sources()
                    },
                    wake,
                );
            })
            .is_ok();
    }

    pub(crate) fn devices_changed(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|s| std::mem::take(&mut s.mail.lock().unwrap().changed_devices))
    }

    pub(crate) fn close(&mut self) {
        if let Some(shared) = &self.0 {
            let mut mail = shared.mail.lock().unwrap();
            mail.request = None;
            mail.sources = None;
            mail.probe_pending = false;
            mail.changed_devices = false;
            mail.result = None;
            shared.epoch.fetch_add(1, Ordering::Release);
            shared.changed.notify_all();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

impl Shared {
    fn probe(&self, mut list: impl FnMut() -> anyhow::Result<wpd::Sources>, wake: impl Fn()) {
        loop {
            let epoch = {
                let mut mail = self.mail.lock().unwrap();
                if !mail.probe_pending || mail.request.is_none() {
                    mail.probing = false;
                    return;
                }
                mail.probe_pending = false;
                self.epoch.load(Ordering::Acquire)
            };
            let Ok(now) = list() else { continue };
            let mut mail = self.mail.lock().unwrap();
            if epoch != self.epoch.load(Ordering::Acquire) {
                continue;
            }
            if let Some(prev) = &mail.sources {
                if !prev.same_devices(&now) {
                    mail.changed_devices = true;
                    drop(mail);
                    wake();
                }
            } else {
                // A notification raced initial discovery. Compare once both sets are known.
                mail.sources = Some(Arc::new(now));
            }
        }
    }

    fn run(
        &self,
        wake: &dyn Fn(),
        mut read: impl FnMut(&mut Scan<'_>) -> anyhow::Result<()> + Send,
    ) {
        loop {
            let epoch = {
                let mut mail = self.mail.lock().unwrap();
                if mail.request.is_none() {
                    mail.running = false;
                    return;
                }
                mail.progress = 0;
                mail.complete = false;
                let epoch = self.epoch.load(Ordering::Acquire);
                mail.reading = Some(epoch);
                epoch
            };
            self.serve(epoch, wake, &mut read);
        }
    }

    fn serve(
        &self,
        epoch: u64,
        wake: &dyn Fn(),
        read: impl FnOnce(&mut Scan<'_>) -> anyhow::Result<()> + Send,
    ) {
        let snapshot = Mutex::new(Catalog::default());
        thread::scope(|scope| {
            let started = thread::Builder::new()
                .name("scout-wpd".into())
                .spawn_scoped(scope, || {
                    let mut scan = Scan {
                        shared: self,
                        epoch,
                        snapshot: &snapshot,
                        published: None,
                    };
                    if read(&mut scan).is_err() {
                        scan.partial();
                    }
                    snapshot.lock().unwrap().finish();
                    self.progress(epoch, true);
                });
            if started.is_err() {
                snapshot.lock().unwrap().partial();
                self.progress(epoch, true);
            }
            self.answer(epoch, &snapshot, wake);
            // Drop names even if a final driver call is still outstanding.
            *snapshot.lock().unwrap() = Catalog::default();
        });
    }

    fn progress(&self, epoch: u64, complete: bool) {
        let mut mail = self.mail.lock().unwrap();
        if complete {
            mail.reading = None;
        }
        if epoch == self.epoch.load(Ordering::Acquire) {
            mail.progress += 1;
            mail.complete = complete;
            self.changed.notify_all();
        }
    }

    fn answer(&self, epoch: u64, snapshot: &Mutex<Catalog>, wake: &dyn Fn()) {
        let mut last = None;
        loop {
            let (generation, query, limit, progress, complete) = {
                let mut mail = self.mail.lock().unwrap();
                loop {
                    if epoch != self.epoch.load(Ordering::Acquire) {
                        return;
                    }
                    if let Some((id, text, limit)) = &mail.request
                        && mail.progress > 0
                        && last != Some((*id, mail.progress))
                    {
                        break (*id, text.clone(), *limit, mail.progress, mail.complete);
                    }
                    mail = self.changed.wait(mail).unwrap();
                }
            };
            // Ranking holds no mailbox or device locks. The enumerator takes the
            // snapshot lock only to append the metadata from a completed call.
            let mut page = snapshot.lock().unwrap().search(&query, limit);
            page.complete = complete;
            let mut mail = self.mail.lock().unwrap();
            if epoch != self.epoch.load(Ordering::Acquire) {
                return;
            }
            if mail.request.as_ref().map(|r| r.0) == Some(generation) {
                mail.result = Some((generation, page));
                last = Some((generation, progress));
                drop(mail);
                wake();
            }
        }
    }
}

struct Scan<'a> {
    shared: &'a Shared,
    epoch: u64,
    snapshot: &'a Mutex<Catalog>,
    published: Option<Instant>,
}

impl Scan<'_> {
    fn wait_for_unlock(&self, delay: Duration) -> bool {
        let mail = self.shared.mail.lock().unwrap();
        let (_mail, timeout) = self
            .shared
            .changed
            .wait_timeout_while(mail, delay, |_| {
                self.epoch == self.shared.epoch.load(Ordering::Acquire)
            })
            .unwrap();
        timeout.timed_out()
    }

    fn read_sources(
        &mut self,
        sources: &wpd::Sources,
        mut scan: impl FnMut(&str, &mut Self) -> bool,
        mut wait: impl FnMut(&Self, Duration) -> bool,
    ) {
        // Give the user time to unlock, then back off for genuinely empty devices.
        // WPD handles are closed before sleeping. Closing the popup wakes the wait.
        const FIRST: Duration = Duration::from_secs(2);
        const MAX: Duration = Duration::from_secs(30);
        let mut delay = FIRST;
        if sources.partial {
            self.partial();
        }
        let mut pending: Vec<_> = sources.ids.iter().collect();
        while !pending.is_empty() {
            let mut next = Vec::new();
            for id in pending {
                if self.stopped() {
                    return;
                }
                let start = self.snapshot.lock().unwrap().checkpoint();
                if !scan(id, self) || self.stopped() {
                    self.snapshot.lock().unwrap().waiting = false;
                    return;
                }
                if self.snapshot.lock().unwrap().retry_empty(start) {
                    next.push(id);
                }
            }
            self.snapshot.lock().unwrap().waiting = !next.is_empty();
            if next.is_empty() {
                return;
            }
            self.shared.progress(self.epoch, false);
            if !wait(self, delay) {
                return;
            }
            delay = (delay * 2).min(MAX);
            pending = next;
        }
    }

    fn set_sources(&self, sources: Arc<wpd::Sources>) -> bool {
        let mut mail = self.shared.mail.lock().unwrap();
        if self.epoch != self.shared.epoch.load(Ordering::Acquire) {
            return false;
        }
        if let Some(prev) = mail.sources.replace(sources.clone()) {
            mail.changed_devices |= !prev.same_devices(&sources);
        }
        !mail.changed_devices
    }
}

impl Visitor for Scan<'_> {
    fn device(&mut self, id: &str, name: &str) -> bool {
        let mut snapshot = self.snapshot.lock().unwrap();
        !self.stopped() && snapshot.device(id, name)
    }

    fn item(
        &mut self,
        id: &str,
        parent: &str,
        name: &str,
        folder: bool,
        size: Option<u64>,
    ) -> bool {
        let mut snapshot = self.snapshot.lock().unwrap();
        if self.stopped() || !snapshot.item(id, parent, name, folder, size) {
            return false;
        }
        let ready = snapshot.len() > 0;
        drop(snapshot);
        if ready
            && self
                .published
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(350))
        {
            self.shared.progress(self.epoch, false);
            self.published = Some(Instant::now());
        }
        true
    }

    fn stopped(&mut self) -> bool {
        self.epoch != self.shared.epoch.load(Ordering::Acquire)
    }
    fn partial(&mut self) {
        self.snapshot.lock().unwrap().partial();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn edits_during_a_stalled_driver_call_and_close_reopen_are_isolated() {
        let mut session = Session::default();
        assert!(session.0.is_none());
        let shared = Arc::new(Shared::default());
        session.0 = Some(shared.clone());
        shared.mail.lock().unwrap().running = true;
        session.submit(1, "img", 5, || {}).unwrap();
        let (ready, reply) = mpsc::channel();
        let (resume, blocked) = mpsc::channel();
        let worker = thread::spawn(move || {
            shared.run(
                &|| {
                    let _ = ready.send(());
                },
                move |scan| {
                    if scan.epoch != 0 {
                        scan.device("fresh", "Camera");
                        scan.item("1", "DEVICE", "NEW.jpg", false, Some(27));
                        return Ok(());
                    }
                    scan.device("usb", "Phone");
                    scan.item("1", "DEVICE", "IMG_001.jpg", false, Some(42));
                    // Deliberately hold the driver until both queries have returned.
                    blocked.recv_timeout(crate::UNHURRIED).unwrap();
                    assert!(scan.stopped());
                    assert!(!scan.item("2", "DEVICE", "IMG_002.jpg", false, Some(42)));
                    Ok(())
                },
            );
        });
        reply.recv_timeout(crate::UNHURRIED).unwrap();
        let (g, page) = session.take().unwrap();
        assert_eq!((g, page.matches, page.complete), (1, 1, false));
        session.submit(2, "absent", 5, || {}).unwrap();
        reply.recv_timeout(crate::UNHURRIED).unwrap();
        let (g, page) = session.take().unwrap();
        assert_eq!((g, page.matches), (2, 0));
        session.close();
        assert!(session.submit(3, "*", 5, || {}).unwrap());
        assert!(session.take().is_none());
        resume.send(()).unwrap();
        reply.recv_timeout(crate::UNHURRIED).unwrap();
        let (g, page) = session.take().unwrap();
        assert_eq!((g, page.matches), (3, 1));
        assert_eq!(page.rows[0].file.name, "NEW.jpg");
        session.close();
        worker.join().unwrap();
        assert!(session.take().is_none());
    }
    fn sources(ids: &[&str]) -> wpd::Sources {
        wpd::Sources {
            ids: ids.iter().map(|s| String::from(*s)).collect(),
            partial: false,
        }
    }

    #[test]
    fn unlock_retries_only_empty_sources_and_preserves_other_rows() {
        let shared = Shared::default();
        let catalog = Mutex::new(Catalog::default());
        let mut scan = Scan {
            shared: &shared,
            epoch: 0,
            snapshot: &catalog,
            published: None,
        };
        let mut phone = 0;
        let mut camera = 0;
        let mut waits = 0;
        scan.read_sources(
            &sources(&["camera", "phone"]),
            |id, scan| {
                if id == "camera" {
                    camera += 1;
                    assert!(scan.device(id, "Camera"));
                    return scan.item("1", "DEVICE", "kept.jpg", false, Some(9));
                }
                phone += 1;
                if phone == 1 {
                    // Driver denied Open.
                    scan.partial();
                    return true;
                }
                assert!(scan.device(id, "Phone"));
                assert!(scan.item("1", "DEVICE", "Photos", true, None));
                // On a locked phone the storage can also be present but empty.
                if phone < 4 {
                    return true;
                }
                scan.item("2", "1", "new.jpg", false, Some(4))
            },
            |scan, _| {
                waits += 1;
                let c = scan.snapshot.lock().unwrap();
                let page = c.search("*", 10);
                assert!(page.waiting);
                assert_eq!(page.positions, [0]);
                assert_eq!(c.devices(), 1);
                assert_eq!(page.rows[0].file.name, "kept.jpg");
                assert!(waits < 4);
                true
            },
        );
        let c = catalog.into_inner().unwrap();
        let page = c.search("*", 10);
        assert_eq!((phone, camera, waits), (4, 1, 3));
        assert_eq!(page.matches, 2);
        assert_eq!(c.devices(), 2);
        assert!(!page.waiting && !page.partial);
        assert_eq!(
            c.search("new", 10).rows[0].file.path,
            r"Phone\Photos\new.jpg"
        );
        assert_eq!(c.search("kept", 10).positions, [0]);
    }

    #[test]
    fn no_devices_and_normal_misses_do_not_retry() {
        for ids in [sources(&[]), sources(&["phone"])] {
            let shared = Shared::default();
            let catalog = Mutex::new(Catalog::default());
            let mut scan = Scan {
                shared: &shared,
                epoch: 0,
                snapshot: &catalog,
                published: None,
            };
            scan.read_sources(
                &ids,
                |id, scan| {
                    scan.device(id, "Phone");
                    scan.item("x", "DEVICE", "abc.jpg", false, None)
                },
                |_, _| panic!("unexpected retry"),
            );
            assert_eq!(catalog.lock().unwrap().search("not-present", 5).matches, 0);
        }
    }

    #[test]
    fn closing_cancels_an_unlock_retry_without_rescanning() {
        let shared = Arc::new(Shared::default());
        let mut session = Session(Some(shared.clone()));
        let catalog = Mutex::new(Catalog::default());
        let mut scan = Scan {
            shared: &shared,
            epoch: 0,
            snapshot: &catalog,
            published: None,
        };
        let mut calls = 0;
        scan.read_sources(
            &sources(&["phone"]),
            |_, _| {
                calls += 1;
                true
            },
            |scan, _| {
                session.close();
                assert!(scan.epoch != scan.shared.epoch.load(Ordering::Acquire));
                true
            },
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn broadcasts_compare_usb_membership_and_ignore_stale_probes() {
        let shared = Arc::new(Shared::default());
        let mut session = Session(Some(shared.clone()));
        {
            let mut m = shared.mail.lock().unwrap();
            m.request = Some((1, "*".into(), 10));
            m.sources = Some(Arc::new(sources(&["Phone", "Camera"])));
            m.result = Some((1, Page::default()));
            m.probe_pending = true;
        }
        shared.probe(
            || Ok(sources(&["camera", "PHONE"])),
            || panic!("unrelated event"),
        );
        assert!(!session.devices_changed());
        assert!(session.take().is_some());
        shared.mail.lock().unwrap().probe_pending = true;
        shared.probe(|| anyhow::bail!("manager busy"), || panic!("probe failed"));
        assert!(!session.devices_changed());
        shared.mail.lock().unwrap().probe_pending = true;
        shared.probe(|| Ok(sources(&["Camera", "Replacement"])), || {});
        assert!(session.devices_changed());
        assert!(!session.devices_changed());
        shared.mail.lock().unwrap().probe_pending = true;
        shared.probe(
            || {
                session.close();
                Ok(sources(&[]))
            },
            || panic!("obsolete scan"),
        );
        assert!(!session.devices_changed());
        assert!(shared.mail.lock().unwrap().sources.is_none());
    }
}
