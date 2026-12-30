//! Measures what step 2 of content search, a trigram index, would cost for a set of files
//! (`docs/content-search-plan.md`, "Step 2"). It reads the same files a content search would (the index
//! service's list, minus binary extensions, files over the size cap, and files with a NUL) and counts the
//! postings of a file-level trigram index, Google Code Search's design: for every three-byte sequence
//! (ASCII letters lowercased), the sorted list of files that hold it, stored as varint-coded gaps.
//!
//! `cargo run --release -p scout --example trigram_cost -- "Users\me\dev" [--pipe NAME]`
//! The argument is the part of a search before the content marker. Prints one line of totals.

#[cfg(not(windows))]
fn main() {
    eprintln!("trigram_cost needs the Windows index service");
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use scout::content::{self, files::FileSource};
    use std::time::Instant;

    /// Every three-byte sequence, as an index into the flat tables below.
    const TRIGRAMS: usize = 1 << 24;
    /// A trigram's dictionary entry on disk: its three bytes and a 64-bit offset to its posting list.
    const DICTIONARY_ENTRY_BYTES: u64 = 3 + 8;

    /// Bytes of `gap` as a LEB128 varint: seven bits a byte.
    fn varint_bytes(gap: u32) -> u64 {
        u64::from((u32::BITS - gap.max(1).leading_zeros()).div_ceil(7))
    }

    let mut arguments = std::env::args().skip(1);
    let where_text = arguments.next().unwrap_or_default();
    let pipe = match (arguments.next().as_deref(), arguments.next()) {
        (Some("--pipe"), Some(name)) => name,
        _ => scout_index_protocol::PIPE_NAME.to_owned(),
    };
    // Any text after the marker will do: only the file part of the query is used.
    let query = content::parse(&format!("{where_text} > xxx"), true)
        .and_then(Result::ok)
        .ok_or_else(|| anyhow::anyhow!("couldn't parse {where_text:?}"))?;
    let request = content::files::request(&query.files, scout_index_protocol::Order::Name);
    let mut source = content::files::IndexFiles::new(&pipe, request);

    // Per trigram: the last file that held it (plus one, so 0 means none yet), and its list's bytes so far.
    let mut last_file = vec![0u32; TRIGRAMS];
    let mut list_bytes = vec![0u32; TRIGRAMS];
    let (mut files, mut corpus_bytes, mut postings) = (0u32, 0u64, 0u64);
    let mut in_file: Vec<u32> = Vec::new();
    let started = Instant::now();
    while let Some(page) = source.next_page()? {
        for listed in page {
            if content::files::has_binary_extension(&listed.path) {
                continue;
            }
            let path = scout::names::to_os(&listed.path);
            let small =
                std::fs::metadata(&path).is_ok_and(|m| m.len() <= content::DEFAULT_MAX_FILE_BYTES);
            let Some(bytes) = small.then(|| std::fs::read(&path).ok()).flatten() else {
                continue;
            };
            if bytes.len() < 3 || bytes.contains(&0) {
                continue;
            }
            files += 1;
            corpus_bytes += bytes.len() as u64;
            in_file.clear();
            in_file.extend(bytes.windows(3).map(|w| {
                let fold = |b: u8| u32::from(b.to_ascii_lowercase());
                fold(w[0]) << 16 | fold(w[1]) << 8 | fold(w[2])
            }));
            in_file.sort_unstable();
            in_file.dedup();
            postings += in_file.len() as u64;
            for &trigram in &in_file {
                let t = trigram as usize;
                list_bytes[t] += varint_bytes(files - last_file[t]) as u32;
                last_file[t] = files;
            }
        }
    }
    let distinct = last_file.iter().filter(|&&f| f != 0).count() as u64;
    let posting_bytes: u64 = list_bytes.iter().map(|&b| u64::from(b)).sum();
    let index_bytes = posting_bytes + distinct * DICTIONARY_ENTRY_BYTES;
    const MIB: f64 = (1u64 << 20) as f64;
    println!(
        "{where_text}: {files} text files, {:.1} MiB of text; {distinct} distinct trigrams, {postings} postings \
         ({:.0} per file); posting lists {:.1} MiB + dictionary {:.1} MiB = {:.1} MiB, {:.1}% of the text; \
         read and counted in {:.1} s",
        corpus_bytes as f64 / MIB,
        postings as f64 / f64::from(files.max(1)),
        posting_bytes as f64 / MIB,
        (distinct * DICTIONARY_ENTRY_BYTES) as f64 / MIB,
        index_bytes as f64 / MIB,
        100.0 * index_bytes as f64 / corpus_bytes.max(1) as f64,
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
