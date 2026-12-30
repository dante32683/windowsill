//! Writing a store in the saved layout (`persist.rs` header), one pass over the entries per column.
use super::*;
use crate::base::LARGE_SIZE;

/// Write `store` in the layout above and return the bytes written. The store need not be merged: this writes the
/// merge of it (entries in `ids()` order, dead folder slots dropped, names packed into one arena and shared as
/// `Store::packed_names` lays them out), the same result `Store::merged` plus `install` would give, without
/// building it in memory. Each column is one pass over the entries.
pub fn write<W: Write>(out: W, store: &Store, identity: &Identity, exclusions: u32) -> Result<u64> {
    ensure!(store.pending.is_empty(), "save before settle");
    let position = store
        .position
        .context("the store has no journal position to save with it")?;
    let LiveSlots {
        renumber,
        slot_of_id,
        count: live_slots,
    } = store.live_slots();
    let renumbered = |slot: u32| -> Result<u32> {
        if slot == NONE {
            return Ok(NONE);
        }
        let new = renumber[slot as usize];
        ensure!(
            new != NONE,
            "a live entry or folder sits under dead folder slot {slot}"
        );
        Ok(new)
    };
    // Every column is a pass over the live ids, so they are listed once (4 bytes each, freed at the end).
    let ids: Vec<u32> = store.ids().collect();
    let name_bytes = u32::try_from(store.packed_name_bytes(&ids))
        .context("the names overflow the index format")?;
    let entries = u32::try_from(ids.len())?;
    ensure!(
        ids.len() == store.live,
        "the store's count disagrees with its entries ({} of {})",
        ids.len(),
        store.live
    );
    // The base's table, extended by the delta's new extensions, so base entries keep their ids.
    let mut table = store.base.extensions.clone();
    let mut key = Vec::new();
    let base_len = store.base.len();
    let extension_ids: Vec<u16> = (ids.iter())
        .map(|&id| match store.base.extension.get(id as usize) {
            Some(&ext) => ext,
            None => {
                let e = store.delta[id as usize - base_len];
                table.id_of(&e, store.name_bytes(&e), &mut key)
            }
        })
        .collect();
    // Files of `LARGE_SIZE` bytes or more, by their saved id: the header counts them.
    let large: Vec<(u32, u64)> = (ids.iter().enumerate())
        .map(|(saved, &id)| (saved as u32, store.size(id)))
        .filter(|&(_, size)| size >= LARGE_SIZE as u64)
        .collect();
    let (volume, guid) = (store.volume.as_bytes(), identity.guid_path.as_bytes());
    ensure!(
        volume.len() <= MAX_TEXT && guid.len() <= MAX_TEXT,
        "the volume's name or GUID path is too long to save"
    );
    let header = Header {
        format: FORMAT_VERSION,
        collation: COLLATION_VERSION,
        exclusions,
        serial: identity.serial,
        position,
        entries,
        name_bytes,
        folders: live_slots,
        extensions: table.len() as u32,
        extension_bytes: u32::try_from(table.bytes())?,
        large_sizes: u32::try_from(large.len())?,
        volume_len: volume.len() as u16,
        guid_len: guid.len() as u16,
    };
    let layout = Layout::new(&header);

    let mut out = Sink::new(out);
    out.put(&header.to_bytes())?;
    out.start(layout.text.at)?;
    out.put(volume)?;
    out.put(guid)?;

    out.start(layout.name_start.at)?;
    for PackedName { start, .. } in store.packed_names(&ids) {
        out.put(&u32::try_from(start)?.to_le_bytes())?;
    }
    out.start(layout.parent.at)?;
    let mut folder_entry = vec![NONE; live_slots as usize];
    for (saved_id, &id) in ids.iter().enumerate() {
        if let Some(&slot) = slot_of_id.get(&id) {
            folder_entry[slot as usize] = saved_id as u32;
        }
        let parent = renumbered(store.field(id, |b| &b.parent, |e| e.parent))?;
        out.put(&parent.to_le_bytes())?;
    }
    out.start(layout.name_len.at)?;
    for &id in &ids {
        out.put(
            &store
                .field(id, |b| &b.name_len, |e| e.name_len)
                .to_le_bytes(),
        )?;
    }
    out.start(layout.extension.at)?;
    for &ext in &extension_ids {
        out.put(&ext.to_le_bytes())?;
    }
    drop(extension_ids);
    out.start(layout.flags.at)?;
    for &id in &ids {
        let flags = store.field(id, |b| &b.flags, |e| (e.flags & SAVED_FLAGS) as u8);
        out.put(&[flags])?;
    }
    out.start(layout.modified.at)?;
    for &id in &ids {
        out.put(&store.filetime(id).to_le_bytes())?;
    }
    out.start(layout.size.at)?;
    for &id in &ids {
        let size = store.size(id).min(LARGE_SIZE as u64) as u32;
        out.put(&size.to_le_bytes())?;
    }
    out.start(layout.names.at)?;
    for PackedName { id, new, .. } in store.packed_names(&ids) {
        if new {
            out.put(store.name_of(id))?;
        }
    }
    out.start(layout.folder_entry.at)?;
    for &entry in &folder_entry {
        ensure!(entry != NONE, "a live folder slot's entry is not live");
        out.put(&entry.to_le_bytes())?;
    }
    let live_slot_numbers = || (0..store.folders.len()).filter(|&s| store.folders[s] != NONE);
    out.start(layout.folder_parent.at)?;
    for slot in live_slot_numbers() {
        let parent = renumbered(store.folder_parent[slot])?;
        out.put(&parent.to_le_bytes())?;
    }
    out.start(layout.folder_reference.at)?;
    for slot in live_slot_numbers() {
        out.put(&store.folder_reference[slot].to_le_bytes())?;
    }
    out.start(layout.folder_security.at)?;
    for slot in live_slot_numbers() {
        out.put(&store.folder_security[slot].to_le_bytes())?;
    }
    out.start(layout.large_entry.at)?;
    for &(saved, _) in &large {
        out.put(&saved.to_le_bytes())?;
    }
    out.start(layout.large_size.at)?;
    for &(_, size) in &large {
        out.put(&size.to_le_bytes())?;
    }
    out.start(layout.extension_lengths.at)?;
    for ext in table.list() {
        out.put(&[ext.len() as u8])?;
    }
    out.start(layout.extension_bytes.at)?;
    for ext in table.list() {
        out.put(ext)?;
    }
    out.start(layout.checksum)?;
    Ok(out.finish()?)
}

/// Buffers writes in `IO_CHUNK` pieces and keeps a CRC-32 of everything written.
struct Sink<W: Write> {
    inner: W,
    buffer: Vec<u8>,
    hasher: crc32fast::Hasher,
    bytes: u64,
}

impl<W: Write> Sink<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            buffer: Vec::with_capacity(IO_CHUNK + 8),
            hasher: crc32fast::Hasher::new(),
            bytes: 0,
        }
    }

    fn position(&self) -> u64 {
        self.bytes + self.buffer.len() as u64
    }

    /// Pad with zeros up to where `at` says the next section starts.
    fn start(&mut self, at: u64) -> io::Result<()> {
        let padding = at
            .checked_sub(self.position())
            .filter(|&p| p < SECTION_ALIGN);
        let Some(padding) = padding else {
            return Err(io::Error::other(format!(
                "the writer is at byte {}, not just before the section at {at}",
                self.position()
            )));
        };
        self.put(&[0u8; SECTION_ALIGN as usize][..padding as usize])
    }

    fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() >= IO_CHUNK {
            self.drain()?;
        }
        Ok(())
    }

    fn drain(&mut self) -> io::Result<()> {
        self.hasher.update(&self.buffer);
        self.inner.write_all(&self.buffer)?;
        self.bytes += self.buffer.len() as u64;
        self.buffer.clear();
        Ok(())
    }

    /// Write what's left and the checksum; returns the file's length.
    fn finish(mut self) -> io::Result<u64> {
        self.drain()?;
        let checksum = self.hasher.finalize();
        self.inner.write_all(&checksum.to_le_bytes())?;
        self.inner.flush()?;
        Ok(self.bytes + CHECKSUM_BYTES)
    }
}
