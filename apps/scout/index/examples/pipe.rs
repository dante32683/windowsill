//! Times a request and reply over a local named pipe, for stage 3's protocol (`docs/plan.md`): how long a
//! Scout-sized reply (10,000 paths, about 1 MiB) takes to cross, by reply size and pipe buffer size. One
//! process, a server thread and a client; no index involved.
//!
//! `target\release\examples\pipe.exe`
use anyhow::{Context, Result};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::windows::io::FromRawHandle,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Storage::FileSystem::PIPE_ACCESS_DUPLEX,
        System::Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_TYPE_BYTE, PIPE_WAIT,
        },
    },
    core::PCWSTR,
};

const NAME: &str = r"\\.\pipe\scout-index-bench";
/// A request's size: a query of a few words with its header.
const REQUEST: usize = 64;
const ROUNDS: usize = 300;
/// Reply sizes: a status line, 1,000 paths, Scout's 10,000-path pool (measured 958 KiB), and four pools.
const REPLIES: [usize; 4] = [1 << 10, 96 << 10, 958 << 10, 4 << 20];
const PIPE_BUFFERS: [u32; 2] = [64 << 10, 1 << 20];

/// A one-instance byte pipe server end, as a `File` once a client has connected.
fn serve(buffer: u32) -> Result<File> {
    let name: Vec<u16> = NAME.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `name` is NUL-terminated and outlives the call; no security attributes are passed.
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            buffer,
            buffer,
            0,
            None,
        )
    };
    anyhow::ensure!(!handle.is_invalid(), "CreateNamedPipeW failed");
    // SAFETY: the handle is a fresh server end; a client that connected first makes this fail with
    // ERROR_PIPE_CONNECTED, which is fine.
    let _ = unsafe { ConnectNamedPipe(handle, None) };
    // SAFETY: the handle is owned by nothing else, so the `File` may close it.
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

fn round_trips(buffer: u32, reply: usize) -> Result<(Duration, Duration)> {
    let server = std::thread::spawn(move || -> Result<()> {
        let mut pipe = serve(buffer)?;
        let answer = vec![0x61u8; reply];
        let mut request = [0u8; REQUEST];
        while pipe.read_exact(&mut request).is_ok() {
            pipe.write_all(&answer)?;
        }
        Ok(())
    });
    let mut client = loop {
        match OpenOptions::new().read(true).write(true).open(NAME) {
            Ok(file) => break file,
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    };
    let mut times = Vec::with_capacity(ROUNDS);
    let mut answer = vec![0u8; reply];
    for _ in 0..ROUNDS {
        let t = Instant::now();
        client.write_all(&[0u8; REQUEST])?;
        client.read_exact(&mut answer)?;
        times.push(t.elapsed());
    }
    drop(client);
    server.join().ok().context("the server thread panicked")??;
    times.sort_unstable();
    Ok((times[ROUNDS / 2], times[ROUNDS * 95 / 100]))
}

fn main() -> Result<()> {
    println!("| Pipe buffer | Reply | Median round trip | p95 |\n|---:|---:|---:|---:|");
    for buffer in PIPE_BUFFERS {
        for reply in REPLIES {
            let (median, p95) = round_trips(buffer, reply)?;
            println!(
                "| {} KiB | {} KiB | {:.3} ms | {:.3} ms |",
                buffer >> 10,
                reply >> 10,
                median.as_secs_f64() * 1000.0,
                p95.as_secs_f64() * 1000.0
            );
        }
    }
    Ok(())
}
