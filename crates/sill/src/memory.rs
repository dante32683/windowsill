//! Return unused resident pages after dropping idle UI resources.

/// This trims residency, not private commit: callers must drop devices and caches first.
///
/// Apps that hold a low-level hook (Stash, Glimpse, Peep, Scout with a Win chord, and Banners while away) never call
/// this (`docs/decisions.md`, 2026-11-21): a trimmed hook thread pages back in on the next key press and may miss
/// `LowLevelHooksTimeout`, after which Windows silently removes the hook, while commit, the number that fills
/// memory, is the same either way.
pub fn trim_working_set() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe {
        // SAFETY: GetCurrentProcess returns this process's pseudo-handle; Win32 documents
        // the usize::MAX sentinel pair as a trim without changing its working-set limits.
        // Trimming is best effort: failure only retains resident pages, so ignore the result.
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// This process's memory, from `GetProcessMemoryInfo`.
///
/// `private_bytes` (private commit) is the number to judge an app by: it is what the app alone charges against
/// RAM plus pagefile, and it only falls when memory is really freed. `working_set_bytes` is what happens to be
/// resident right now; Windows shrinks it on its own under pressure, so a small working set proves nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub private_bytes: u64,
    pub working_set_bytes: u64,
}

impl Usage {
    /// For log lines: "private 12.3 MiB, resident 4.5 MiB".
    pub fn label(&self) -> String {
        format!(
            "private {}, resident {}",
            mib_label(self.private_bytes),
            mib_label(self.working_set_bytes)
        )
    }
}

/// Reads this process's memory counters; `None` if Windows refuses (it doesn't for the current process).
pub fn usage() -> Option<Usage> {
    use windows::Win32::System::{
        ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        },
        Threading::GetCurrentProcess,
    };
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    // SAFETY: `counters` is a live PROCESS_MEMORY_COUNTERS_EX, which starts with the PROCESS_MEMORY_COUNTERS the
    // call's signature names, and `size` is its full size, so Windows fills the extended fields.
    unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            size,
        )
    }
    .ok()?;
    Some(Usage {
        private_bytes: counters.PrivateUsage as u64,
        working_set_bytes: counters.WorkingSetSize as u64,
    })
}

/// Bytes the Windows heaps hold for this process: `allocated` is live blocks, `committed` is what the heaps
/// charge against private commit. A wide gap after dropping caches is free space the heap kept; see
/// `release_free_heap`. After that call `committed_bytes` has read higher than VMMap's count of the same heaps
/// (4.4 against 1.3 MiB in Scout), so judge a release by `usage().private_bytes`, not by this.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapUsage {
    pub allocated_bytes: u64,
    pub committed_bytes: u64,
}

/// Sums `HeapSummary` over every heap in the process (Rust's allocator uses the default process heap; COM,
/// Direct2D, and the graphics driver create their own). It locks each heap briefly, so call it at lifecycle
/// points, not per frame.
pub fn heap_usage() -> HeapUsage {
    use windows::Win32::{
        Foundation::HANDLE,
        System::Memory::{GetProcessHeaps, HEAP_SUMMARY, HeapSummary},
    };
    // More heaps than any windowsill app has had (they sit at 4 to 12); a process with more is undercounted.
    const MAX_HEAPS: usize = 64;
    let mut heaps = [HANDLE::default(); MAX_HEAPS];
    // SAFETY: `heaps` is a live buffer of MAX_HEAPS handles; the call writes at most that many.
    let count = (unsafe { GetProcessHeaps(&mut heaps) } as usize).min(MAX_HEAPS);
    let mut total = HeapUsage::default();
    for heap in &heaps[..count] {
        let mut summary = HEAP_SUMMARY {
            cb: size_of::<HEAP_SUMMARY>() as u32,
            ..Default::default()
        };
        // SAFETY: `heap` came from GetProcessHeaps just above and `summary` is a live HEAP_SUMMARY with cb set.
        if unsafe { HeapSummary(*heap, 0, &mut summary) }.as_bool() {
            total.allocated_bytes += summary.cbAllocated as u64;
            total.committed_bytes += summary.cbCommitted as u64;
        }
    }
    total
}

/// Asks every heap to give back the free memory it caches (`HeapOptimizeResources`). Call it once after dropping
/// a device and its caches: frees land in the heap's own caches first, and without this they can stay committed
/// until the heap next feels like trimming. It lowers private commit, unlike `trim_working_set`, and touches no
/// page that is in use, so hook-holding apps may call it.
pub fn release_free_heap() {
    use windows::Win32::System::Memory::{HeapOptimizeResources, HeapSetInformation};
    /// winnt.h's HEAP_OPTIMIZE_RESOURCES_INFORMATION, declared here so `sill` needn't pull in the whole
    /// `Win32_System_SystemServices` feature for two integers.
    #[repr(C)]
    struct HeapOptimizeResourcesInformation {
        version: u32,
        flags: u32,
    }
    /// winnt.h: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION.
    const CURRENT_VERSION: u32 = 1;
    let info = HeapOptimizeResourcesInformation {
        version: CURRENT_VERSION,
        flags: 0,
    };
    // SAFETY: a null heap handle with HeapOptimizeResources means "every heap in this process", and `info` is a
    // live structure of the size passed. Best effort: failure only leaves the free memory where it was.
    let _ = unsafe {
        HeapSetInformation(
            None,
            HeapOptimizeResources,
            Some((&raw const info).cast()),
            size_of::<HeapOptimizeResourcesInformation>(),
        )
    };
}

/// The last step of an idle release, after the app has dropped its graphics device and caches: returns the heaps'
/// free memory (`release_free_heap`) and reports where the process ended up, for the app's log:
/// `idle release: private 5.2 MiB, resident 21.0 MiB; heaps returned 0.9 MiB; heap blocks in use 2.1 MiB`.
/// A log full of these lines shows an idle floor creeping up long before anyone opens Task Manager, and the last
/// figure says whether the growth is live allocations (something kept) or heap pages that weren't returned.
pub fn finish_idle_release() -> String {
    let before = usage();
    release_free_heap();
    match (before, usage()) {
        (Some(before), Some(after)) => format!(
            "idle release: {}; heaps returned {}; heap blocks in use {}",
            after.label(),
            mib_label(before.private_bytes.saturating_sub(after.private_bytes)),
            mib_label(heap_usage().allocated_bytes),
        ),
        _ => "idle release: memory unknown".to_owned(),
    }
}

const BYTES_PER_MIB: f64 = 1024.0 * 1024.0;

/// "12.3 MiB", to one decimal: the precision the suite's memory budgets are written in.
pub fn mib_label(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / BYTES_PER_MIB)
}

const BYTES_PER_MB: u64 = 1024 * 1024;

fn bytes_to_mb(bytes: u64) -> u64 {
    bytes / BYTES_PER_MB
}

/// Free physical memory in whole MB, as text for log lines ("unknown" if Windows won't say). Hook-loss logs record
/// it because a callback that pages in from disk can miss `LowLevelHooksTimeout`.
pub fn available_mb_label() -> String {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `status` is a live MEMORYSTATUSEX with dwLength set, as the call requires.
    match unsafe { GlobalMemoryStatusEx(&mut status) } {
        Ok(()) => bytes_to_mb(status.ullAvailPhys).to_string(),
        Err(_) => "unknown".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_reads_this_process() {
        let usage = usage().expect("the current process's counters are always readable");
        // A test process has committed at least its own image's data and a stack.
        assert!(usage.private_bytes > 64 * 1024);
        assert!(usage.working_set_bytes > 64 * 1024);
    }

    #[test]
    fn an_idle_release_reports_private_memory_and_the_heaps() {
        let line = finish_idle_release();
        assert!(line.starts_with("idle release: private "), "{line}");
        assert!(
            line.contains("; heaps returned ")
                && line.contains("; heap blocks in use ")
                && line.ends_with(" MiB"),
            "{line}"
        );
    }

    #[test]
    fn heap_usage_sees_a_large_allocation_come_and_go() {
        // The heap is the whole test process's, and other tests allocate and free on it in parallel; at 8 MiB
        // their traffic sometimes outweighed the block (a banners-away gate, 2026-11-26). The block is far larger
        // than anything another unit test holds, and each check allows half of it for that noise.
        const BLOCK: usize = 64 * 1024 * 1024;
        const NOISE: u64 = BLOCK as u64 / 2;
        let before = heap_usage();
        let block = vec![1u8; BLOCK];
        let during = heap_usage();
        assert!(
            during.allocated_bytes >= before.allocated_bytes + NOISE,
            "{before:?} then {during:?}"
        );
        assert!(during.committed_bytes >= during.allocated_bytes / 2);
        drop(block);
        release_free_heap();
        let after = heap_usage();
        assert!(
            after.allocated_bytes + NOISE <= during.allocated_bytes,
            "{during:?} then {after:?}"
        );
    }

    #[test]
    fn mib_labels_round_to_one_decimal() {
        assert_eq!(mib_label(0), "0.0 MiB");
        assert_eq!(mib_label(1024 * 1024), "1.0 MiB");
        assert_eq!(mib_label(12 * 1024 * 1024 + 300 * 1024), "12.3 MiB");
    }

    #[test]
    fn bytes_become_whole_megabytes() {
        assert_eq!(bytes_to_mb(0), 0);
        assert_eq!(bytes_to_mb(BYTES_PER_MB - 1), 0);
        assert_eq!(bytes_to_mb(3 * BYTES_PER_MB + 5), 3);
    }
}
