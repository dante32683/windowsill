//! The size of an image whose file has to be fetched first (a cloud file that isn't downloaded, a network file). Its
//! header can't be read on the card's thread: opening the file starts the download and waits for it. A thread of its
//! own reads it, not one of the two decode workers, which a dead share would hold for every other picture in the
//! process. Windows can't cancel a download reliably, so dropping this leaves the thread to finish alone, as
//! `waiting.rs` does.

use super::pictures::{Refused, read_size};
use crate::image::decode;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
};
use windows::Win32::{
    Graphics::Imaging::{CLSID_WICImagingFactory, IWICImagingFactory},
    System::{
        Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        Threading::GetCurrentThreadId,
    },
};

type Size = std::result::Result<(u32, u32), Refused>;

pub(super) struct SizeRead {
    /// The picture's index in `Pictures`.
    pub(super) picture: usize,
    reply: Receiver<Size>,
    done: Arc<AtomicBool>,
}

impl SizeRead {
    pub(super) fn start(picture: usize, path: PathBuf) -> std::io::Result<SizeRead> {
        let (send, reply) = mpsc::channel();
        let done = Arc::new(AtomicBool::new(false));
        let worker_done = Arc::clone(&done);
        // SAFETY: a plain query of the calling (card's) thread.
        let card_thread = unsafe { GetCurrentThreadId() };
        std::thread::Builder::new().name("peep-image-size".into()).spawn(move || {
            // A decoder that panics on a hostile file counts as an unreadable one.
            let size = sill::supervise::catch_panic(|| {
                decode::in_own_apartment(|| {
                    // SAFETY: a plain activation in this thread's apartment.
                    let wic = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) };
                    wic.map_err(|_| Refused::Unreadable).and_then(|wic: IWICImagingFactory| read_size(&wic, &path))
                })
            });
            // A closed preview dropped the receiver.
            let _ = send.send(size.unwrap_or(Err(Refused::Unreadable)));
            worker_done.store(true, Ordering::Release);
            decode::wake(card_thread);
        })?;
        Ok(SizeRead { picture, reply, done })
    }

    /// Whether the size is in, so the card should draw now.
    pub(super) fn finished(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    pub(super) fn take(&self) -> Option<Size> {
        match self.reply.try_recv() {
            Ok(size) => Some(size),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(Refused::Unreadable)),
        }
    }
}
