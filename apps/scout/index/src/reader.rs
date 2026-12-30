//! Reads one NTFS volume's `$MFT` into a `Store`: the run list comes from record 0, each run is read in large
//! sequential chunks on a reader thread, and records are parsed as chunks arrive.
use crate::{
    exclude::Excludes,
    journal::Position,
    mft,
    os::{NtfsGeometry, Volume},
    store::{BuildStats, Builder, Store},
};
use anyhow::{Context, Result, ensure};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// Bytes per sequential read: big enough for NVMe throughput, small enough to keep two buffers cheap.
const READ_CHUNK: u64 = 8 << 20;
/// Buffers in flight between the reader thread and the parser.
const BUFFERS_IN_FLIGHT: usize = 2;
/// The most bytes of `$MFT`'s own `$ATTRIBUTE_LIST` read into memory. A list holds one 32-byte entry per
/// extent, so even a badly fragmented table needs far less; this stops a corrupt size from allocating without
/// limit.
const MAX_MFT_LIST_BYTES: u64 = 16 << 20;
/// The most bytes of `$MFT`'s `$BITMAP` read into memory: one bit per record, so 64 MiB covers 512 million
/// records, over 100 times a desktop PC's 5.4 million (`docs/performance.md`), whose bitmap is 0.65 MiB. The read
/// takes only the bytes the table's records need, so this stops only a corrupt size.
const MAX_MFT_BITMAP_BYTES: u64 = 64 << 20;
/// The most damaged records re-read one by one through the file system after the raw read. Each re-read is
/// one `FSCTL_GET_NTFS_FILE_RECORD` (tens of microseconds), so this bounds the repair at a few seconds on a
/// volume whose free records are full of stale data; past it the rest count as unreadable.
const MAX_REREADS: usize = 100_000;

#[derive(Debug, Default, Clone)]
pub struct ReadStats {
    pub mft_bytes: u64,
    pub records: u64,
    /// Records the raw read couldn't use (a failed fixup on a record marked `FILE` or `BAAD`, a parse that
    /// found it malformed, or an allocated record with neither signature), each re-read through the file
    /// system (`repair`): a raw read can catch a record mid-write.
    pub corrupt_records: u64,
    /// Of those, the ones whose signature was neither `FILE` nor `BAAD` though `$MFT`'s `$BITMAP` marks them
    /// allocated: without the bitmap they would read as free space and drop their file, or a folder's
    /// subtree, unseen.
    pub unsigned_records: u64,
    /// Why `$MFT`'s `$BITMAP` couldn't be read, when it couldn't. The build goes on without it, reading an
    /// allocated record with a damaged signature as free space, as before the bitmap was read.
    pub bitmap_error: Option<String>,
    /// Of those, the ones the re-read gave back whole and the build used.
    pub repaired_records: u64,
    /// Of those, the ones that were still unusable. A folder among them takes its whole subtree out of the
    /// store, and no journal record need ever bring it back, so a build with any is incomplete: it isn't
    /// saved, and the follower reports it (`follow::Status::incomplete`).
    pub unreadable_records: u64,
    pub read_and_parse: Duration,
    /// The part of `read_and_parse` the reader thread spent inside volume reads, and the slowest single read
    /// (`READ_CHUNK` bytes). They tell a slow disk from a slow parse.
    pub disk_read: Duration,
    pub slowest_read: Duration,
    pub tree_and_sort: Duration,
    pub build: BuildStats,
}

impl ReadStats {
    /// What a log line should say about a build that missed something or read without `$MFT`'s bitmap; None
    /// for a clean build.
    pub fn problems(&self) -> Option<String> {
        let mut problems = Vec::new();
        if self.unreadable_records > 0 {
            problems.push(format!(
                "{} unreadable records, so the index is incomplete ({} of {} damaged records were allocated without a record signature)",
                self.unreadable_records, self.unsigned_records, self.corrupt_records
            ));
        }
        if let Some(error) = &self.bitmap_error {
            problems.push(format!(
                "read without $MFT's bitmap, so a record with a damaged signature reads as free: {error}"
            ));
        }
        (!problems.is_empty()).then(|| problems.join("; "))
    }
}

/// The first `size` bytes of the clusters in `runs` (`what`, at most `limit` bytes); a sparse run reads as
/// zeros.
fn read_runs(
    volume: &Volume,
    cluster: u64,
    runs: &[mft::Run],
    size: u64,
    limit: u64,
    what: &str,
) -> Result<Vec<u8>> {
    ensure!(size <= limit, "{what} claims {size} bytes");
    let mut bytes = Vec::new();
    for run in runs {
        if bytes.len() as u64 >= size {
            break;
        }
        // Reads stay cluster-aligned; read only what the list still needs.
        let wanted = (size - bytes.len() as u64).min(run.clusters * cluster);
        let mut extent = vec![0u8; wanted.next_multiple_of(cluster) as usize];
        if let Some(lcn) = run.lcn {
            volume.read_at(lcn * cluster, &mut extent)?;
        }
        bytes.extend_from_slice(&extent[..wanted as usize]);
    }
    ensure!(
        bytes.len() as u64 == size,
        "{what}'s runs map {} of its {size} bytes",
        bytes.len()
    );
    Ok(bytes)
}

/// `$MFT`'s `$BITMAP`, as much of it as `records` records need. `record0` is record 0, fixed up; `list` its
/// attribute list's value, if it has one; `mft_runs` `$MFT`'s complete run list, through which any extension
/// record holding a later bitmap extent is read.
fn read_bitmap(
    volume: &Volume,
    geometry: &NtfsGeometry,
    record0: &[u8],
    list: Option<&[u8]>,
    mft_runs: &[mft::Run],
    records: u64,
) -> Result<mft::RecordBitmap> {
    let wanted = records.div_ceil(8);
    let bitmap = mft::mft_bitmap(record0, list, |number| {
        read_mft_record(volume, geometry, mft_runs, number)
    })?;
    let bytes = match bitmap {
        mft::AttributeValue::Resident(bytes) => bytes,
        mft::AttributeValue::NonResident { runs, size } => read_runs(
            volume,
            geometry.bytes_per_cluster,
            &runs,
            size.min(wanted),
            MAX_MFT_BITMAP_BYTES,
            "$MFT's $BITMAP",
        )?,
    };
    Ok(mft::RecordBitmap::new(bytes))
}

/// Record `number` of `$MFT`, fixed up, found through `runs` (the extents mapped so far). The geometry check in
/// `build` guarantees a record lies within one cluster, so one cluster-sized read holds it.
fn read_mft_record(
    volume: &Volume,
    geometry: &NtfsGeometry,
    runs: &[mft::Run],
    number: u64,
) -> Result<Vec<u8>> {
    let cluster = geometry.bytes_per_cluster;
    let record_size = geometry.bytes_per_record;
    let at = mft::locate(runs, cluster, number * record_size as u64)
        .with_context(|| format!("$MFT record {number} is outside the extents mapped so far"))?;
    let within = (at % cluster) as usize;
    let mut bytes = vec![0u8; cluster as usize];
    volume.read_at(at - within as u64, &mut bytes)?;
    let mut record = bytes[within..within + record_size].to_vec();
    mft::apply_fixups(&mut record)
        .map_err(|e| anyhow::anyhow!("$MFT record {number} is unreadable: {e:?}"))?;
    Ok(record)
}

/// The error a build returns when its cancel flag was set: the service is stopping. Hosts tell it from a
/// failure with `error.is::<Cancelled>()`.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the build was cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// One chunk of consecutive records, starting at record `first`.
struct Chunk {
    first: u64,
    bytes: Vec<u8>,
}

/// Build the index of drive `letter` and say where in its change journal to follow it from: the journal's end
/// taken before `$MFT` is read, so every change the read might have missed is replayed (replays converge,
/// `apply`). The store holds the same position (`Store::position`). Needs an elevated process. `cancel` is
/// checked once per `READ_CHUNK` (133 ms at a desktop PC's slow 60 MiB/s); the tree and sort after the read don't
/// check it.
pub fn build_live(
    letter: char,
    excludes: &Excludes,
    cancel: &AtomicBool,
) -> Result<(Store, ReadStats, Position)> {
    let journal = Volume::open(letter)?
        .query_journal()?
        .with_context(|| format!("{letter}: has no active change journal"))?;
    let (mut store, stats) = build(letter, excludes, cancel)?;
    let position = Position {
        journal_id: journal.id,
        next_usn: journal.next_usn,
    };
    // An incomplete build answers queries but is never marked complete, so it is never saved.
    if stats.unreadable_records == 0 {
        store.set_position(Some(position));
    }
    Ok((store, stats, position))
}

/// A record the raw read couldn't use, to read again through the file system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Suspect {
    number: u64,
    /// The raw record still had a `FILE` or `BAAD` signature. One without (`Raw::Unsigned`) may be one NTFS
    /// itself refuses to read, so a failed re-read of it counts as unreadable rather than failing the build.
    signed: bool,
}

/// What a re-read through the file system found for a record the raw read couldn't use.
pub enum Reread {
    Record(mft::Record),
    /// Not in use: free space that held stale data.
    Unused,
    /// Still malformed.
    Corrupt,
}

/// What the raw read makes of one record.
enum Raw {
    Record(mft::Record),
    /// It claims to be a record but its fixups, header, or attributes don't hold up: read it again through the
    /// file system (`repair`).
    Suspect,
    /// `$MFT`'s bitmap says it is allocated but it has neither record signature: damaged, so read it again
    /// like a suspect.
    Unsigned,
    /// Free space.
    Free,
}

/// Apply one raw record's fixups and parse it. `allocated` is what `$MFT`'s bitmap says of it: Some(true)
/// turns a record without a signature from free space into damage. None (no bitmap, or past its end) keeps
/// the signature as the only test.
fn classify(record: &mut [u8], allocated: Option<bool>) -> Raw {
    if !mft::claims_record(record) {
        return if allocated == Some(true) {
            Raw::Unsigned
        } else {
            Raw::Free
        };
    }
    if mft::apply_fixups(record).is_err() {
        return Raw::Suspect;
    }
    match mft::parse_record(record) {
        Ok(parsed) => Raw::Record(parsed),
        Err(mft::Skip::Corrupt) => Raw::Suspect,
        Err(mft::Skip::Unused) => Raw::Free,
    }
}

/// Classify each record of `chunk` (`record_size` bytes each) against `bitmap`: add the good ones to
/// `builder` and queue the damaged ones in `suspects` for `repair`.
fn scan(
    chunk: &mut Chunk,
    record_size: usize,
    bitmap: Option<&mft::RecordBitmap>,
    builder: &mut Builder,
    stats: &mut ReadStats,
    suspects: &mut Vec<Suspect>,
) -> Result<()> {
    for (i, record) in chunk.bytes.chunks_exact_mut(record_size).enumerate() {
        let number = chunk.first + i as u64;
        stats.records += 1;
        let allocated = bitmap.and_then(|b| b.allocated(number));
        match classify(record, allocated) {
            Raw::Record(parsed) => builder.add(number, parsed)?,
            Raw::Suspect => suspects.push(Suspect {
                number,
                signed: true,
            }),
            Raw::Unsigned => {
                stats.unsigned_records += 1;
                suspects.push(Suspect {
                    number,
                    signed: false,
                });
            }
            Raw::Free => {}
        }
    }
    Ok(())
}

/// Re-read each record in `suspects` with `reread` and add the ones that come back whole. An error from
/// `reread` on a signed suspect (the volume itself failing) fails the build; on an unsigned one it counts in
/// `unreadable_records`, like a record that is still malformed. `cancel` is checked before each re-read,
/// since there can be `MAX_REREADS` of them.
fn repair(
    builder: &mut Builder,
    stats: &mut ReadStats,
    suspects: &[Suspect],
    cancel: &AtomicBool,
    mut reread: impl FnMut(u64) -> Result<Reread>,
) -> Result<()> {
    let (tried, skipped) = suspects.split_at(suspects.len().min(MAX_REREADS));
    stats.unreadable_records += skipped.len() as u64;
    for &Suspect { number, signed } in tried {
        if cancel.load(Ordering::SeqCst) {
            return Err(Cancelled.into());
        }
        let answer = match reread(number) {
            Ok(answer) => answer,
            Err(_) if !signed => Reread::Corrupt,
            Err(e) => return Err(e),
        };
        match answer {
            Reread::Record(record) => {
                builder.add(number, record)?;
                stats.repaired_records += 1;
            }
            Reread::Unused => {}
            Reread::Corrupt => stats.unreadable_records += 1,
        }
    }
    Ok(())
}

/// One record as NTFS itself returns it (`FSCTL_GET_NTFS_FILE_RECORD`, fixups already applied). NTFS returns
/// a record under its own number only while it is in use, so one that comes back without a record signature
/// is damaged, not free.
fn reread_record(
    volume: &Volume,
    buffer: &mut Vec<u8>,
    number: u64,
    size: usize,
) -> Result<Reread> {
    if !volume.file_record(number, buffer, size)? {
        return Ok(Reread::Unused);
    }
    if !mft::claims_record(buffer) {
        return Ok(Reread::Corrupt);
    }
    Ok(match mft::parse_record(buffer) {
        Ok(record) => Reread::Record(record),
        Err(mft::Skip::Unused) => Reread::Unused,
        Err(mft::Skip::Corrupt) => Reread::Corrupt,
    })
}

/// Build the index of drive `letter`. Needs an elevated process. Fails with `Cancelled` once `cancel` is set
/// (checked per chunk read and per chunk parsed).
pub fn build(letter: char, excludes: &Excludes, cancel: &AtomicBool) -> Result<(Store, ReadStats)> {
    let start = Instant::now();
    let volume = Volume::open(letter)?;
    let geometry = volume.ntfs_geometry()?;
    let cluster = geometry.bytes_per_cluster;
    let record_size = geometry.bytes_per_record;
    ensure!(
        READ_CHUNK.is_multiple_of(cluster)
            && READ_CHUNK.is_multiple_of(record_size as u64)
            && cluster.is_multiple_of(record_size as u64),
        "unsupported geometry: {cluster}-byte clusters, {record_size}-byte records"
    );

    // Record 0 describes $MFT itself; its $DATA run list says where the rest of the table lives.
    let mut first = vec![0u8; cluster as usize];
    volume.read_at(geometry.mft_start_lcn * cluster, &mut first)?;
    let record0 = &mut first[..record_size];
    mft::apply_fixups(record0)
        .map_err(|e| anyhow::anyhow!("$MFT record 0 is unreadable: {e:?}"))?;
    let data = mft::mft_data(record0)?;
    let data_size = data.size;
    // A fragmented `$MFT` keeps later extents of its `$DATA` (and perhaps its `$BITMAP`) in extension records
    // its attribute list names.
    let list = match data.attribute_list {
        None => None,
        Some(mft::AttributeValue::Resident(bytes)) => Some(bytes),
        Some(mft::AttributeValue::NonResident { runs, size }) => Some(read_runs(
            &volume,
            cluster,
            &runs,
            size,
            MAX_MFT_LIST_BYTES,
            "$MFT's attribute list",
        )?),
    };
    let runs = match &list {
        None => data.runs,
        Some(list) => mft::complete_data_runs(data.runs, list, |runs, number| {
            read_mft_record(&volume, &geometry, runs, number)
        })?,
    };
    let mapped: u64 = runs.iter().map(|r| r.clusters * cluster).sum();
    let valid = geometry.mft_valid_bytes.min(data_size);
    ensure!(
        mapped >= valid,
        "the $MFT run list maps {mapped} of {valid} bytes of $MFT"
    );
    let records = (valid / record_size as u64) as usize;

    let mut builder = Builder::with_capacity(records);
    let mut stats = ReadStats {
        mft_bytes: valid,
        ..Default::default()
    };
    // Read before the records, so a record allocated after it reads as before (its signature decides) and
    // one freed after it, or caught mid-write, is settled by the re-read. A failure keeps the signature as
    // the only test; it never fails the build.
    let bitmap = match read_bitmap(
        &volume,
        &geometry,
        record0,
        list.as_deref(),
        &runs,
        records as u64,
    ) {
        Ok(bitmap) => Some(bitmap),
        Err(e) => {
            stats.bitmap_error = Some(format!("{e:#}"));
            None
        }
    };
    drop(list);
    let mut suspects = Vec::new();
    // Scoped, so the reader thread can borrow `cancel`; it owns the volume handle, whose reads seek. A parse
    // that stops early drops the receiver, which ends the reader's next send, before the scope joins it.
    std::thread::scope(|scope| -> Result<()> {
        let (sender, receiver) = mpsc::sync_channel::<Result<Chunk>>(BUFFERS_IN_FLIGHT);
        let reader = scope.spawn(move || {
            let (mut disk_read, mut slowest_read) = (Duration::ZERO, Duration::ZERO);
            let mut offset_in_mft = 0u64;
            for run in runs {
                let run_bytes = run.clusters * cluster;
                let mut done = 0;
                while done < run_bytes && offset_in_mft + done < valid {
                    if cancel.load(Ordering::SeqCst) {
                        return (disk_read, slowest_read);
                    }
                    let len = READ_CHUNK
                        .min(run_bytes - done)
                        .min(valid - offset_in_mft - done);
                    // Reads must stay sector-aligned, so round the last one up to whole clusters.
                    let aligned = len.next_multiple_of(cluster);
                    let mut bytes = vec![0u8; aligned as usize];
                    let first = (offset_in_mft + done) / record_size as u64;
                    let read_started = Instant::now();
                    let result = match run.lcn {
                        Some(lcn) => volume.read_at(lcn * cluster + done, &mut bytes).map(|_| {
                            bytes.truncate(len as usize);
                            Chunk { first, bytes }
                        }),
                        // A sparse run has no records; skip it.
                        None => {
                            done += len;
                            continue;
                        }
                    };
                    let took = read_started.elapsed();
                    disk_read += took;
                    slowest_read = slowest_read.max(took);
                    let failed = result.is_err();
                    if sender.send(result).is_err() || failed {
                        return (disk_read, slowest_read);
                    }
                    done += len;
                }
                offset_in_mft += run_bytes;
            }
            (disk_read, slowest_read)
        });
        for chunk in receiver {
            if cancel.load(Ordering::SeqCst) {
                return Err(Cancelled.into());
            }
            let mut chunk = chunk?;
            scan(
                &mut chunk,
                record_size,
                bitmap.as_ref(),
                &mut builder,
                &mut stats,
                &mut suspects,
            )?;
        }
        (stats.disk_read, stats.slowest_read) = reader
            .join()
            .map_err(|_| anyhow::anyhow!("the MFT reader thread panicked"))?;
        // A reader that saw the flag stops sending, which ends the loop above as if the read were done.
        if cancel.load(Ordering::SeqCst) {
            return Err(Cancelled.into());
        }
        Ok(())
    })?;
    drop(bitmap);
    stats.corrupt_records = suspects.len() as u64;
    // A stop that came during the last chunk skips the repair and the 2 to 3 s tree and sort, which can't be
    // cut short once they start.
    if cancel.load(Ordering::SeqCst) {
        return Err(Cancelled.into());
    }
    if !suspects.is_empty() {
        let volume = Volume::open(letter)?;
        let mut buffer = Vec::with_capacity(record_size);
        repair(&mut builder, &mut stats, &suspects, cancel, |number| {
            reread_record(&volume, &mut buffer, number, record_size)
        })?;
    }
    stats.read_and_parse = start.elapsed();
    if cancel.load(Ordering::SeqCst) {
        return Err(Cancelled.into());
    }
    let tree = Instant::now();
    let (store, build) = builder
        .finish(&format!("{letter}:"), excludes)
        .context("building the tree")?;
    stats.tree_and_sort = tree.elapsed();
    stats.build = build;
    Ok((store, stats))
}

#[cfg(test)]
mod tests;
