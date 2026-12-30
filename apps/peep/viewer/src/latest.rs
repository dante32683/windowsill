//! One worker thread for a kind of slow, per-file job where only the newest request matters: arrowing through a
//! folder leaves at most one request waiting, and a request whose card is gone is skipped before it starts. The
//! worker ends when nothing waits, so an idle app holds no thread for it. The program signature check
//! (`signature.rs`) uses it.

use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError, Weak,
    mpsc::{self, Receiver, Sender},
};

/// What a card holds while it wants an answer: the answer arrives on `answer`, and dropping the ticket tells the
/// worker nobody is waiting any more.
pub(crate) struct Ticket<T> {
    pub answer: Receiver<T>,
    _interest: Arc<()>,
}

/// Whether the card that asked still wants the answer, for a job to check between its slow steps.
#[derive(Clone)]
pub(crate) struct Interest(Weak<()>);

impl Interest {
    pub fn wanted(&self) -> bool {
        self.0.strong_count() > 0
    }
}

struct Job<R, T> {
    request: R,
    reply: Sender<T>,
    interest: Interest,
}

/// The waiting request (the one being worked on is not here, so at most one waits) and whether a worker runs.
pub(crate) struct Latest<R, T> {
    next: Option<Job<R, T>>,
    running: bool,
}

impl<R, T> Latest<R, T> {
    pub const fn new() -> Self {
        Latest { next: None, running: false }
    }

    /// Latest only: a request still waiting is replaced. Its card has moved on to another file, and if it hasn't,
    /// the dropped request closes its channel, which the card reads as no answer.
    fn submit(&mut self, job: Job<R, T>) {
        self.next = Some(job);
    }

    /// The next request somebody still wants. None ends the worker, and clears `running` in the same locked step,
    /// so a request that arrives afterwards starts a new worker.
    fn take_wanted(&mut self) -> Option<Job<R, T>> {
        let job = self.next.take().filter(|job| job.interest.wanted());
        if job.is_none() {
            self.running = false;
        }
        job
    }
}

/// The queue's lock. It holds no invariant a panic could break halfway.
fn lock<R, T>(queue: &Mutex<Latest<R, T>>) -> MutexGuard<'_, Latest<R, T>> {
    queue.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Asks `queue`'s worker to run `work` on `request`, starting a worker named `name` if none runs. `work` runs under
/// `catch_panic`, so a panic on a malformed file drops the request (its channel closes) instead of ending the app.
pub(crate) fn request<R, T>(
    queue: &'static Mutex<Latest<R, T>>,
    name: &str,
    request: R,
    work: fn(&R, &Interest) -> T,
) -> Ticket<T>
where
    R: Send + 'static,
    T: Send + 'static,
{
    let (reply, answer) = mpsc::channel();
    let interest = Arc::new(());
    let mut waiting = lock(queue);
    waiting.submit(Job { request, reply, interest: Interest(Arc::downgrade(&interest)) });
    if !waiting.running {
        waiting.running = std::thread::Builder::new().name(name.into()).spawn(move || serve(queue, work)).is_ok();
        if !waiting.running {
            // No worker, so the request would never be read: dropping it closes its channel.
            waiting.next = None;
        }
    }
    Ticket { answer, _interest: interest }
}

fn serve<R, T>(queue: &'static Mutex<Latest<R, T>>, work: fn(&R, &Interest) -> T) {
    loop {
        // Not `while let`: its guard would stay locked through the whole job, and `request` would wait for it.
        let next = lock(queue).take_wanted();
        let Some(job) = next else { return };
        // `catch_panic`, not `catch_unwind`: in a supervised app the panic hook would otherwise end the process.
        let answer = sill::supervise::catch_panic(|| work(&job.request, &job.interest));
        // A panic drops the job, which closes its channel. The receiver may be gone already, and the answer is then
        // simply unwanted.
        if let Ok(answer) = answer {
            let _ = job.reply.send(answer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str, wanted: &Arc<()>) -> Job<String, ()> {
        Job { request: name.into(), reply: mpsc::channel().0, interest: Interest(Arc::downgrade(wanted)) }
    }

    #[test]
    fn only_the_latest_waiting_request_is_kept() {
        let wanted = Arc::new(());
        let mut queue = Latest::new();
        queue.running = true;
        queue.submit(job("first", &wanted));
        queue.submit(job("second", &wanted));
        queue.submit(job("third", &wanted));
        assert_eq!(queue.take_wanted().map(|job| job.request), Some("third".into()));
        // Nothing waits any more: the worker is told to end, and the next request will start a new one.
        assert!(queue.running);
        assert!(queue.take_wanted().is_none());
        assert!(!queue.running);
    }

    #[test]
    fn a_request_whose_card_is_gone_is_skipped() {
        let wanted = Arc::new(());
        let mut queue = Latest::new();
        queue.running = true;
        queue.submit(job("gone", &wanted));
        drop(wanted);
        assert!(queue.take_wanted().is_none());
        assert!(!queue.running);
    }

    static TEST_QUEUE: Mutex<Latest<u32, u32>> = Mutex::new(Latest::new());

    #[test]
    fn the_worker_answers_and_survives_a_panicking_job() {
        fn double(n: &u32, _: &Interest) -> u32 {
            assert!(*n != 0, "a job that panics");
            n * 2
        }
        let wait = std::time::Duration::from_secs(10);
        // A panic closes that request's channel, and the next request is still served. A newer request replaces one
        // still waiting, so ask again if replaced.
        let failed = request(&TEST_QUEUE, "latest-test", 0, double);
        assert!(failed.answer.recv_timeout(wait).is_err());
        let answer = (0..5).find_map(|_| request(&TEST_QUEUE, "latest-test", 21, double).answer.recv_timeout(wait).ok());
        assert_eq!(answer, Some(42));
    }
}
