//! Opt-in synthetic measurements for scout-index-1 and scout-index-2. No volume, service, pipe, or GUI is
//! opened. These time the same gather/read-lock and apply/write-lock regions as `follow::apply_in_slices`.
use super::*;
use crate::{
    mft::Name,
    store::{Builder, ROOT_SLOT},
};
use std::{sync::RwLock, time::Instant};

const SOURCE: u64 = 16;
const DESTINATION: u64 = 17;
const FIRST_FILE: u64 = 1_000;
const DATE: u64 = 133_485_408_000_000_000; // 2024-01-01, FILETIME ticks.
const BASE_FILES: usize = 1_000_000;
const ROUNDS: usize = 2;

fn reference(record: u64) -> u64 {
    mft::reference(record, 1)
}

fn record(parent: u64, name: String, directory: bool) -> Record {
    Record {
        base: None,
        sequence: 1,
        is_directory: directory,
        modified: Some(DATE),
        security: None,
        size: Some(0),
        names: vec![Name { parent, name }],
        attribute_list: None,
    }
}

fn base(files: usize, affected: usize) -> Store {
    let mut builder = Builder::with_capacity(files + 3);
    builder
        .add(
            ROOT_RECORD as u64,
            record(ROOT_RECORD as u64, ".".into(), true),
        )
        .unwrap();
    builder
        .add(SOURCE, record(ROOT_RECORD as u64, "tree".into(), true))
        .unwrap();
    builder
        .add(
            DESTINATION,
            record(ROOT_RECORD as u64, "destination".into(), true),
        )
        .unwrap();
    for i in 0..files {
        let parent = if i < affected { SOURCE } else { DESTINATION };
        builder
            .add(
                FIRST_FILE + i as u64,
                record(parent, format!("file-{i:07}.txt"), false),
            )
            .unwrap();
    }
    builder.finish("C:", &Excludes::default()).unwrap().0
}

#[test]
#[ignore = "million-entry synthetic timing probe; run serially with --nocapture"]
fn health_bench_folder_edits() {
    for round in 1..=ROUNDS {
        for affected in [100, 100_000] {
            for operation in ["rename", "move", "delete"] {
                let shared = RwLock::new(base(BASE_FILES, affected));
                let mut store = shared.write().unwrap();
                let slot = store.folder_slot(reference(SOURCE)).unwrap();
                let destination = store.folder_slot(reference(DESTINATION)).unwrap();
                let started = Instant::now();
                if operation == "delete" {
                    store.remove_folder(slot);
                } else {
                    let parent = if operation == "move" {
                        destination
                    } else {
                        ROOT_SLOT
                    };
                    store
                        .move_folder(slot, parent, "renamed", DATE, &Excludes::default())
                        .unwrap();
                }
                store.settle();
                let took = started.elapsed();
                let expected = BASE_FILES + 3
                    - if operation == "delete" {
                        affected + 1
                    } else {
                        0
                    };
                assert_eq!(store.len(), expected);
                if operation != "delete" {
                    let moved = store.folder_slot(reference(SOURCE)).unwrap();
                    assert!(store.find(false, moved, "file-0000000.txt").is_some());
                }
                eprintln!(
                    "scout-index-1 round={round} base_files={BASE_FILES} affected={affected} operation={operation} write_lock_ms={:.3}",
                    took.as_secs_f64() * 1_000.0
                );
            }
        }
    }
}

/// An incoming directory absent from the index, now moved into the root. Directory and child lookup are
/// arithmetic, so the result separates store work and fallback-read counts from physical disk latency.
struct Incoming {
    folders: u64,
    files_per_folder: u64,
}

impl VolumeState for Incoming {
    fn record(&mut self, file: u64) -> Result<Option<Record>> {
        let number = mft::record_number(file);
        Ok(Some(if number == SOURCE {
            record(ROOT_RECORD as u64, "incoming".into(), true)
        } else if number >= FIRST_FILE {
            let i = number - FIRST_FILE;
            record(
                100 + i / self.files_per_folder,
                format!("file-{i:07}.txt"),
                false,
            )
        } else if number >= 100 {
            record(SOURCE, format!("folder-{number}"), true)
        } else {
            record(ROOT_RECORD as u64, ".".into(), true)
        }))
    }

    fn children(&mut self, folder: u64) -> Result<Vec<u64>> {
        let number = mft::record_number(folder);
        let records = if number == SOURCE {
            100..100 + self.folders
        } else {
            let start = FIRST_FILE + (number - 100) * self.files_per_folder;
            start..start + self.files_per_folder
        };
        Ok(records.map(reference).collect())
    }

    fn holder(&mut self, _parent: u64, _name: &str) -> Option<u64> {
        None
    }
}

#[test]
#[ignore = "120k-entry synthetic timing probe; run serially with --nocapture"]
fn health_bench_prefetch_overflow() {
    for round in 1..=ROUNDS {
        let mut builder = Builder::with_capacity(1);
        builder
            .add(
                ROOT_RECORD as u64,
                record(ROOT_RECORD as u64, ".".into(), true),
            )
            .unwrap();
        let shared = RwLock::new(builder.finish("C:", &Excludes::default()).unwrap().0);
        let excludes = Excludes::default();
        let mut disk = Incoming {
            folders: 120,
            files_per_folder: 1_000,
        };
        let groups = [Group {
            file: reference(SOURCE),
            reason: REASON_RENAME_NEW_NAME,
            attributes: ATTRIBUTE_DIRECTORY,
            names: vec![(reference(ROOT_RECORD as u64), "incoming".into())],
            timestamp: DATE,
        }];
        let started = Instant::now();
        let gathered = gather(&mut disk, &shared.read().unwrap(), &excludes, &groups);
        let gather_time = started.elapsed();
        let prefetched = gathered.records.len();
        assert!(prefetched >= PREFETCH_RECORD_CAP);
        let mut volume = Prefetched::new(gathered, &mut disk);
        let mut stats = ApplyStats::default();
        let mut store = shared.write().unwrap();
        let started = Instant::now();
        let failed =
            Applier::new(&mut store, &excludes, &mut volume, &mut stats).apply_all(&groups);
        let apply_time = started.elapsed();
        assert!(failed.is_empty(), "{:?}", stats.last_error);
        assert_eq!(stats.errors, 0);
        assert_eq!(store.len(), 120_122); // Root, incoming, 120 child folders, and 120,000 files.
        assert!(volume.live_reads > 0);
        eprintln!(
            "scout-index-2 round={round} files=120000 prefetched_records={prefetched} gather_ms={:.3} write_lock_ms={:.3} fallback_reads={}",
            gather_time.as_secs_f64() * 1_000.0,
            apply_time.as_secs_f64() * 1_000.0,
            volume.live_reads
        );
    }
}
