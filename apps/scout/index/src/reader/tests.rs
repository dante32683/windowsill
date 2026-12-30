//! The raw read's classification, the scan against `$MFT`'s bitmap, and the repair of damaged records, on
//! synthetic records; one ignored test builds the real C:.
use super::*;
use crate::store::tests::record;

/// The paths a build gets when record 20, the folder `C:\docs`, was damaged in the raw read and its
/// re-read answers `reread`; its file, record 21, read fine.
fn build_with_damaged_folder(reread: Reread) -> (Vec<String>, ReadStats) {
    let mut builder = Builder::with_capacity(8);
    builder.add(5, record(true, &[(5, ".")])).unwrap();
    builder
        .add(21, record(false, &[(20, "notes.txt")]))
        .unwrap();
    let mut stats = ReadStats::default();
    let mut answer = Some(reread);
    repair(
        &mut builder,
        &mut stats,
        &[SIGNED_20],
        &AtomicBool::new(false),
        |number| {
            assert_eq!(number, 20);
            Ok(answer.take().expect("one re-read"))
        },
    )
    .unwrap();
    let (store, _) = builder.finish("C:", &Excludes::from_ini("")).unwrap();
    let paths = store.ids().map(|id| store.full_path(id)).collect();
    (paths, stats)
}

/// Review (stage 3 pre-check), Medium: a damaged folder record was skipped, its subtree with it, and
/// the build was still trusted and saved.
#[test]
fn a_damaged_record_is_read_again_and_one_still_damaged_makes_the_build_incomplete() {
    let (paths, stats) = build_with_damaged_folder(Reread::Record(record(true, &[(5, "docs")])));
    assert!(
        paths.contains(&r"C:\docs\notes.txt".to_string()),
        "{paths:?}"
    );
    assert_eq!((stats.repaired_records, stats.unreadable_records), (1, 0));

    let (paths, stats) = build_with_damaged_folder(Reread::Corrupt);
    assert!(!paths.iter().any(|p| p.contains("docs")), "{paths:?}");
    assert_eq!((stats.repaired_records, stats.unreadable_records), (0, 1));

    // Stale bytes in a free record: nothing to add and nothing missing.
    let (_, stats) = build_with_damaged_folder(Reread::Unused);
    assert_eq!((stats.repaired_records, stats.unreadable_records), (0, 0));

    // The volume failing the re-read fails the build, which the follower retries.
    let mut builder = Builder::with_capacity(8);
    let mut stats = ReadStats::default();
    let go = AtomicBool::new(false);
    assert!(
        repair(
            &mut builder,
            &mut stats,
            &[SIGNED_20],
            &go,
            |_| anyhow::bail!("gone")
        )
        .is_err()
    );
    // A stop ends the re-reads before the next one.
    let stop = AtomicBool::new(true);
    let stopped = repair(
        &mut builder,
        &mut stats,
        &[SIGNED_20],
        &stop,
        |_| unreachable!(),
    );
    assert!(stopped.unwrap_err().is::<Cancelled>());
}

/// A healthy volume has no allocated record without a signature, so the bitmap check never makes a clean
/// volume's build incomplete. Run elevated: `cargo test -p scout-index --lib live_c -- --ignored`.
#[cfg(windows)]
#[test]
#[ignore = "needs an elevated process"]
fn live_c_reads_its_bitmap_and_finds_every_allocated_record_signed() {
    let (store, stats) = build('C', &Excludes::from_ini(""), &AtomicBool::new(false)).unwrap();
    eprintln!(
        "C: {} records, {} entries, {} damaged ({} unsigned), {} repaired, {} unreadable, bitmap error {:?}",
        stats.records,
        store.len(),
        stats.corrupt_records,
        stats.unsigned_records,
        stats.repaired_records,
        stats.unreadable_records,
        stats.bitmap_error
    );
    assert_eq!(stats.bitmap_error, None);
    assert_eq!(stats.unsigned_records, 0);
}

const SIGNED_20: Suspect = Suspect {
    number: 20,
    signed: true,
};

/// Review (index stage 3), Medium: the repair above was only reached for records the raw read
/// already called corrupt, and a damaged attribute walk or name wasn't. Raw bytes through `classify`: each
/// damaged record is a suspect, so it is read again and, if still bad, makes the build incomplete.
#[test]
fn the_raw_read_sends_damaged_records_to_be_read_again() {
    use crate::mft::tests::{
        FIRST_ATTRIBUTE, RECORD_SIZE, STRIDE, file_name, record as raw_record,
    };
    const IN_USE: u16 = 1;
    let good = || raw_record(IN_USE, 0, &[file_name(5, "a.txt", 1)]);
    assert!(matches!(classify(&mut good(), None), Raw::Record(_)));
    assert!(matches!(
        classify(&mut vec![0; RECORD_SIZE], None),
        Raw::Free
    ));
    // A free record with stale bytes: unused, nothing to re-read.
    assert!(matches!(
        classify(&mut raw_record(0, 0, &[file_name(5, "a.txt", 1)]), None),
        Raw::Free
    ));
    // Torn (fixups fail), with either signature.
    let mut torn = good();
    torn[STRIDE - 2] ^= 1;
    assert!(matches!(classify(&mut torn.clone(), None), Raw::Suspect));
    torn[..4].copy_from_slice(b"BAAD");
    assert!(matches!(classify(&mut torn, None), Raw::Suspect));
    // Fixups fine, attributes damaged.
    let mut damaged = good();
    damaged[FIRST_ATTRIBUTE + 4..FIRST_ATTRIBUTE + 8].copy_from_slice(&0x10u32.to_le_bytes());
    assert!(matches!(classify(&mut damaged, None), Raw::Suspect));
}

/// Review of stage 3, finding 3: a record whose signature was damaged into something other than
/// `FILE` or `BAAD` read as free space, dropping its file, or a folder's whole subtree, without marking the
/// build incomplete. `$MFT`'s bitmap tells it from free space.
#[test]
fn the_mft_bitmap_tells_a_record_with_a_damaged_signature_from_free_space() {
    use crate::mft::tests::{RECORD_SIZE, file_name, record as raw_record};
    const IN_USE: u16 = 1;
    let good = || raw_record(IN_USE, 0, &[file_name(5, "a.txt", 1)]);
    let mut garbage = good();
    garbage[..4].copy_from_slice(b"\0ILE");
    for allocated in [None, Some(false), Some(true)] {
        // A whole record is a record whatever a bitmap read a moment earlier said.
        assert!(matches!(classify(&mut good(), allocated), Raw::Record(_)));
    }
    for damaged in [vec![0; RECORD_SIZE], garbage] {
        assert!(matches!(classify(&mut damaged.clone(), None), Raw::Free));
        assert!(matches!(
            classify(&mut damaged.clone(), Some(false)),
            Raw::Free
        ));
        assert!(matches!(
            classify(&mut damaged.clone(), Some(true)),
            Raw::Unsigned
        ));
    }
    // Freed after the bitmap was read: the record's own flag says free, and nothing is missing.
    assert!(matches!(
        classify(
            &mut raw_record(0, 0, &[file_name(5, "a.txt", 1)]),
            Some(true)
        ),
        Raw::Free
    ));
}

/// A raw chunk of records 0 to 23 where 5 is the root, 20 the folder `C:\docs` with its signature zeroed,
/// 21 its file `notes.txt`, and the rest zeroed free records, scanned against `bitmap` (or none), and the
/// damaged records re-read as `reread` answers.
fn scan_with_zeroed_folder(
    bitmap: Option<&mft::RecordBitmap>,
    mut reread: impl FnMut(u64) -> Result<Reread>,
) -> Result<(Vec<String>, ReadStats, Vec<Suspect>)> {
    use crate::mft::tests::{RECORD_SIZE, file_name, record as raw_record};
    const IN_USE: u16 = 1;
    const DIRECTORY: u16 = 2;
    let mut bytes = vec![0u8; 24 * RECORD_SIZE];
    let mut put = |number: usize, record: Vec<u8>| {
        bytes[number * RECORD_SIZE..(number + 1) * RECORD_SIZE].copy_from_slice(&record)
    };
    put(
        5,
        raw_record(IN_USE | DIRECTORY, 0, &[file_name(5, ".", 1)]),
    );
    let mut folder = raw_record(IN_USE | DIRECTORY, 0, &[file_name(5, "docs", 1)]);
    folder[..4].fill(0);
    put(20, folder);
    put(21, raw_record(IN_USE, 0, &[file_name(20, "notes.txt", 1)]));
    let mut chunk = Chunk { first: 0, bytes };
    let mut builder = Builder::with_capacity(24);
    let mut stats = ReadStats::default();
    let mut suspects = Vec::new();
    scan(
        &mut chunk,
        RECORD_SIZE,
        bitmap,
        &mut builder,
        &mut stats,
        &mut suspects,
    )?;
    stats.corrupt_records = suspects.len() as u64;
    repair(
        &mut builder,
        &mut stats,
        &suspects,
        &AtomicBool::new(false),
        &mut reread,
    )?;
    let (store, _) = builder.finish("C:", &Excludes::from_ini(""))?;
    let paths = store.ids().map(|id| store.full_path(id)).collect();
    Ok((paths, stats, suspects))
}

#[test]
fn an_allocated_record_with_a_damaged_signature_is_read_again_or_makes_the_build_incomplete() {
    // Records 5, 20, and 21 allocated: bit 5 of byte 0, bits 4 and 5 of byte 2.
    let bitmap = mft::RecordBitmap::new(vec![0b0010_0000, 0, 0b0011_0000]);

    // NTFS reads the folder whole: it is back, with its file.
    let (paths, stats, suspects) = scan_with_zeroed_folder(Some(&bitmap), |number| {
        assert_eq!(number, 20);
        Ok(Reread::Record(record(true, &[(5, "docs")])))
    })
    .unwrap();
    assert_eq!(
        suspects,
        [Suspect {
            number: 20,
            signed: false
        }]
    );
    assert!(
        paths.contains(&r"C:\docs\notes.txt".to_string()),
        "{paths:?}"
    );
    assert_eq!(
        (
            stats.unsigned_records,
            stats.repaired_records,
            stats.unreadable_records
        ),
        (1, 1, 0)
    );
    assert_eq!(stats.problems(), None);

    // Still damaged, or NTFS refuses to read it (an error, which for an unsigned record doesn't fail the
    // build): the subtree is missing and the build is incomplete, so it is never saved.
    for reread in [
        Box::new(|_| Ok(Reread::Corrupt)) as Box<dyn FnMut(u64) -> Result<Reread>>,
        Box::new(|_| anyhow::bail!("FSCTL_GET_NTFS_FILE_RECORD 20: the file is corrupt")),
    ] {
        let (paths, stats, _) = scan_with_zeroed_folder(Some(&bitmap), reread).unwrap();
        assert!(!paths.iter().any(|p| p.contains("docs")), "{paths:?}");
        assert_eq!((stats.unsigned_records, stats.unreadable_records), (1, 1));
        assert!(stats.problems().unwrap().contains("1 unreadable records"));
    }

    // Freed in between: NTFS says unused, and nothing is missing.
    let (_, stats, _) = scan_with_zeroed_folder(Some(&bitmap), |_| Ok(Reread::Unused)).unwrap();
    assert_eq!(stats.unreadable_records, 0);

    // Without the bitmap (its read failed) the zeroed folder reads as free space, as before: nothing is
    // re-read and its file is dropped unseen; the build's log line says the bitmap was missing.
    let (paths, mut stats, suspects) = scan_with_zeroed_folder(None, |_| unreachable!()).unwrap();
    assert!(suspects.is_empty());
    assert!(!paths.iter().any(|p| p.contains("docs")), "{paths:?}");
    stats.bitmap_error = Some("$MFT has no unnamed $BITMAP in record 0".into());
    assert!(stats.problems().unwrap().contains("without $MFT's bitmap"));
}
