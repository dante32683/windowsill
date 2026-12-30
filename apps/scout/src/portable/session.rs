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
                        wpd::scan(scan)
                    });
                })?;
            mail.running = true;
        }
        shared.changed.notify_one();
        Ok(mail
            .reading
            .is_some_and(|e| e != shared.epoch.load(Ordering::Acquire)))
    }

    pub(crate) fn take(&self) -> Option<(u64, Page)> {
        self.0.as_ref()?.mail.lock().unwrap().result.take()
    }

    pub(crate) fn close(&mut self) {
        if let Some(shared) = &self.0 {
            let mut mail = shared.mail.lock().unwrap();
            mail.request = None;
            mail.result = None;
            shared.epoch.fetch_add(1, Ordering::Release);
            shared.changed.notify_one();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

impl Shared {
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
            self.changed.notify_one();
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
        persistent: Option<&str>,
    ) -> bool {
        let mut snapshot = self.snapshot.lock().unwrap();
        if self.stopped() || !snapshot.item(id, parent, name, folder, size, persistent) {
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
                        scan.item("1", "DEVICE", "NEW.jpg", false, Some(27), Some("p2"));
                        return Ok(());
                    }
                    scan.device("usb", "Phone");
                    scan.item("1", "DEVICE", "IMG_001.jpg", false, Some(42), Some("p1"));
                    // Deliberately hold the driver until both queries have returned.
                    blocked.recv_timeout(crate::UNHURRIED).unwrap();
                    assert!(scan.stopped());
                    assert!(!scan.item("2", "DEVICE", "IMG_002.jpg", false, Some(42), None));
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
        assert_eq!(page.objects[0].name, "NEW.jpg");
        session.close();
        worker.join().unwrap();
        assert!(session.take().is_none());
    }
}
