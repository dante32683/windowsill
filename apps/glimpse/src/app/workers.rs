//! The output and saver threads: each capture is encoded and copied on one, and its WebP saved on the other.

use super::shot_budget::ShotPermit;
use super::{WM_COPIED, WM_SAVED, WM_WRITTEN, clipboard::CopyJob, log};
use crate::output;
use std::{
    sync::mpsc::{SendError, Sender, channel},
    thread::JoinHandle,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::PostMessageW,
};

/// Hands a boxed result to the host window's message queue; `msg` says which result it is.
pub(super) fn post_result<T>(host: isize, msg: u32, result: T) {
    let boxed = Box::into_raw(Box::new(result));
    unsafe {
        if PostMessageW(Some(HWND(host as *mut _)), msg, WPARAM(0), LPARAM(boxed as isize)).is_err() {
            drop(Box::from_raw(boxed));
        }
    }
}

/// A worker thread and the queue that feeds it.
pub(super) struct Worker<T> {
    pub(super) jobs: Sender<T>,
    thread: JoinHandle<()>,
}

impl<T> Worker<T> {
    /// Closes the queue and waits for the thread, which ends after the jobs already queued. Glimpse calls this on
    /// quit, so a screenshot whose name was reserved gets its WebP instead of staying an empty file.
    pub(super) fn finish(self) {
        drop(self.jobs);
        // A worker that panicked has nothing left to finish.
        let _ = self.thread.join();
    }
}

/// Starts the thread that encodes and copies each capture, in the order they were taken. It
/// posts the first result, then passes reservation and the slow WebP encode to the saver thread, so the next capture's clipboard
/// never waits for it. Finishing it also finishes the saver.
pub(super) enum OutputJob {
    Shot(output::Job, ShotPermit),
    Copy(CopyJob),
}

pub(super) fn start_output(host: HWND) -> Worker<OutputJob> {
    let (tx, rx) = channel::<OutputJob>();
    let host = host.0 as isize;
    let thread = std::thread::spawn(move || {
        let mut saver = start_saver(host);
        for job in rx {
            let (job, permit) = match job {
                OutputJob::Shot(job, permit) => (job, permit),
                OutputJob::Copy(job) => {
                    post_result(host, WM_COPIED, job.run(HWND(host as *mut _)));
                    continue;
                }
            };
            let (written, save_job) = output::write(HWND(host as *mut _), job, log);
            post_result(host, WM_WRITTEN, written);
            let Some(save_job) = save_job else { continue };
            let sent = send_or_restart(&mut saver, (save_job, permit), || {
                log("saver worker disconnected; restarting");
                start_saver(host)
            });
            if let Err(error) = sent {
                log("saver worker unavailable after restart");
                let failed = output::abandon_save(error.0.0, "Couldn't start saving");
                post_result(host, WM_SAVED, failed);
            }
        }
        saver.finish();
    });
    Worker { jobs: tx, thread }
}

/// Starts the thread that encodes and saves each capture's WebP, in order. It is separate from the output
/// thread because the encode takes about a second for a full screen.
pub(super) fn start_saver(host: isize) -> Worker<(output::SaveJob, ShotPermit)> {
    let (tx, rx) = channel::<(output::SaveJob, ShotPermit)>();
    let thread = std::thread::spawn(move || {
        for (job, _permit) in rx {
            post_result(host, WM_SAVED, output::save_webp(job, log));
        }
    });
    Worker { jobs: tx, thread }
}

/// A disconnected worker can be replaced without losing the job returned by send. The replaced worker's thread
/// has already ended, so dropping it leaves nothing running.
pub(super) fn send_or_restart<T>(
    worker: &mut Worker<T>,
    job: T,
    restart: impl FnOnce() -> Worker<T>,
) -> std::result::Result<(), SendError<T>> {
    match worker.jobs.send(job) {
        Ok(()) => Ok(()),
        Err(error) => {
            *worker = restart();
            worker.jobs.send(error.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A worker whose thread has already ended, holding `jobs` as its queue.
    fn ended<T>(jobs: Sender<T>) -> Worker<T> {
        Worker { jobs, thread: std::thread::spawn(|| {}) }
    }

    #[test]
    fn disconnected_output_retries_the_original_job() {
        let (sender, old) = channel();
        drop(old);
        let mut worker = ended(sender);
        let (replacement, receiver) = channel();
        send_or_restart(&mut worker, "capture", || ended(replacement)).unwrap();
        assert_eq!(receiver.recv().unwrap(), "capture");
        // The replacement is retained for subsequent captures.
        send_or_restart(&mut worker, "next", || panic!("unexpected restart")).unwrap();
        assert_eq!(receiver.recv().unwrap(), "next");
    }

    #[test]
    fn failed_output_restart_returns_the_job() {
        let (sender, receiver) = channel();
        drop(receiver);
        let mut worker = ended(sender);
        let error = send_or_restart(&mut worker, "capture", || {
            let (sender, receiver) = channel();
            drop(receiver);
            ended(sender)
        })
        .unwrap_err();
        assert_eq!(error.0, "capture");
    }

    #[test]
    fn finishing_a_worker_waits_for_every_queued_job() {
        let (jobs, queue) = channel::<u32>();
        let (done, finished) = channel();
        let thread = std::thread::spawn(move || {
            for job in queue {
                // Long enough that an early return from `finish` would leave jobs undone.
                std::thread::sleep(Duration::from_millis(20));
                done.send(job).unwrap();
            }
        });
        let worker = Worker { jobs, thread };
        for job in 0..3 {
            worker.jobs.send(job).unwrap();
        }
        worker.finish();
        assert_eq!(finished.try_iter().collect::<Vec<_>>(), [0, 1, 2]);
    }
}
