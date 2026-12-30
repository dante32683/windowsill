//! Times raw reads of C:'s `$MFT` extents with and without the file cache, elevated, parsing nothing:
//! `FILE_FLAG_NO_BUFFERING` first (it neither uses nor fills the cache), then the buffered read the index
//! uses today, then each again. For `docs/performance.md`, "The slow rebuild".
//!
//! `target\release\examples\mftread.exe [chunk MiB ...]` (default 8 and 1).
use anyhow::Result;
use scout_index::{mft, os::Volume};
use std::time::{Duration, Instant};

const VOLUME: char = 'C';
/// Unbuffered reads need a buffer at a multiple of the sector size; a page boundary covers 512 and 4096.
const ALIGN: usize = 4096;

/// Bytes read, the time it took, and the slowest single read.
type Timing = (u64, Duration, Duration);

/// Read every mapped run of `$MFT` in `chunk`-byte pieces.
fn read_all(volume: &Volume, cluster: u64, runs: &[mft::Run], chunk: u64) -> Result<Timing> {
    let mut backing = vec![0u8; chunk as usize + ALIGN];
    let skip = backing.as_ptr().align_offset(ALIGN);
    let buffer = &mut backing[skip..skip + chunk as usize];
    let (mut bytes, mut slowest) = (0u64, Duration::ZERO);
    let start = Instant::now();
    for run in runs {
        let Some(lcn) = run.lcn else { continue };
        let run_bytes = run.clusters * cluster;
        let mut done = 0;
        while done < run_bytes {
            let len = chunk.min(run_bytes - done) as usize;
            let t = Instant::now();
            volume.read_at(lcn * cluster + done, &mut buffer[..len])?;
            slowest = slowest.max(t.elapsed());
            done += len as u64;
            bytes += len as u64;
        }
    }
    Ok((bytes, start.elapsed(), slowest))
}

fn report(label: &str, chunk: u64, (bytes, took, slowest): Timing) {
    println!(
        "{label}, {chunk} MiB reads: {} MiB in {:.2} s = {:.0} MiB/s, slowest read {:.0} ms",
        bytes >> 20,
        took.as_secs_f64(),
        (bytes >> 20) as f64 / took.as_secs_f64(),
        slowest.as_secs_f64() * 1000.0
    );
}

fn main() -> Result<()> {
    let mut chunks: Vec<u64> = std::env::args()
        .skip(1)
        .filter_map(|a| a.parse().ok())
        .collect();
    if chunks.is_empty() {
        chunks = vec![8, 1];
    }
    let buffered = Volume::open(VOLUME)?;
    let geometry = buffered.ntfs_geometry()?;
    let cluster = geometry.bytes_per_cluster;
    let mut first = vec![0u8; cluster as usize];
    buffered.read_at(geometry.mft_start_lcn * cluster, &mut first)?;
    let record0 = &mut first[..geometry.bytes_per_record];
    mft::apply_fixups(record0).map_err(|e| anyhow::anyhow!("record 0: {e:?}"))?;
    let data = mft::mft_data(record0)?;
    println!(
        "$MFT: {} runs in record 0 ({} MiB mapped), attribute list: {}",
        data.runs.len(),
        data.runs.iter().map(|r| r.clusters * cluster).sum::<u64>() >> 20,
        data.attribute_list.is_some()
    );
    let unbuffered = Volume::open_unbuffered(VOLUME)?;
    let runs = &data.runs;
    for &chunk in &chunks {
        let timing = read_all(&unbuffered, cluster, runs, chunk << 20)?;
        report("unbuffered", chunk, timing);
    }
    for &chunk in &chunks {
        let timing = read_all(&buffered, cluster, runs, chunk << 20)?;
        report("buffered", chunk, timing);
    }
    let chunk = chunks[0];
    let timing = read_all(&unbuffered, cluster, runs, chunk << 20)?;
    report("unbuffered again", chunk, timing);
    let timing = read_all(&buffered, cluster, runs, chunk << 20)?;
    report("buffered again", chunk, timing);
    Ok(())
}
