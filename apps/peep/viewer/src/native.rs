//! ELF and Mach-O files (`.so`, `.o`, `.elf`, `.dylib`, and extensionless ones that start with their magic):
//! architecture, type, entry point, sections, and symbols.
//!
//! The `object` crate parses them over a capped reader (`capped.rs`), so a table that claims more than the file
//! holds is refused instead of allocated. Rows are capped here, with the full count in the title.

use crate::{
    Gfx, Kind,
    capped::{Capped, Source},
    details::{Details, Fact, Report, Row, Section, cut_note},
    facts, gfx, style,
};
use object::{
    Architecture, BinaryFormat, Endianness, File, FileKind, Object, ObjectKind, ObjectSection, ObjectSegment, ObjectSymbol,
    SymbolKind,
    read::{
        ReadRef,
        macho::{FatArch, MachHeader, MachOFatFile32, MachOFatFile64, MachOFile, MachOFile32, MachOFile64},
    },
};
use std::{path::Path, time::Duration};
use windows::core::Result;

const MAX_SECTION_ROWS: usize = 1000;
const MAX_SYMBOL_ROWS: usize = 5000;
/// The first four bytes of an ELF file.
pub(crate) const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
/// Mach-O magics as they read from the file's first four bytes: 32-bit and 64-bit, each in both byte orders.
const MACHO_MAGICS: [[u8; 4]; 4] =
    [[0xFE, 0xED, 0xFA, 0xCE], [0xFE, 0xED, 0xFA, 0xCF], [0xCE, 0xFA, 0xED, 0xFE], [0xCF, 0xFA, 0xED, 0xFE]];
/// The universal (fat) Mach-O magic. Java class files start with the same four bytes, then a version number.
const FAT_MAGIC: [u8; 4] = [0xCA, 0xFE, 0xBA, 0xBE];
/// A class file's version word is at least 45; a fat file's slice count is a handful. Fat files with more
/// slices than this are not real.
const MAX_FAT_SLICES: u32 = 30;

/// Whether `head` (a file's first bytes) starts like an ELF or Mach-O file.
pub(crate) fn has_native_magic(head: &[u8]) -> bool {
    let Some(magic) = head.get(..4) else { return false };
    if magic == ELF_MAGIC || MACHO_MAGICS.iter().any(|m| m == magic) {
        return true;
    }
    // Universal binaries share CAFEBABE with Java classes: a slice count that small is not a class version.
    magic == FAT_MAGIC
        && head
            .get(4..8)
            .is_some_and(|count| (1..=MAX_FAT_SLICES).contains(&u32::from_be_bytes([count[0], count[1], count[2], count[3]])))
}

pub(crate) fn open(gfx: &Gfx, path: &Path) -> Result<Details> {
    let report = report(path, Duration::from_millis(style::DETAILS_READ_MS)).ok_or_else(windows::core::Error::empty)?;
    Details::new(gfx, report)
}

/// The report for `path`, reading for at most `budget`, or None when it isn't an ELF or Mach-O file the parser can
/// read.
fn report(path: &Path, budget: Duration) -> Option<Report> {
    let source = Source::open(path, budget).ok()?;
    let data = source.data();
    let size = data.len().ok()?;
    let (slice, slices) = match FileKind::parse(data).ok()? {
        FileKind::Elf32 | FileKind::Elf64 | FileKind::MachO32 | FileKind::MachO64 => (Some(data), None),
        FileKind::MachOFat32 => fat_slices(data, MachOFatFile32::parse(data).ok()?.arches()),
        FileKind::MachOFat64 => fat_slices(data, MachOFatFile64::parse(data).ok()?.arches()),
        _ => return None,
    };
    let file = slice.and_then(|slice| File::parse(slice).ok());
    // A plain file the parser refused (a symbol table over the read cap, say) has nothing to show but its bytes.
    if file.is_none() && slices.is_none() {
        return None;
    }
    let mut facts = Vec::new();
    if let Some(slices) = &slices {
        facts.push(Fact::new("Format", "Mach-O universal"));
        facts.push(Fact::new("Slices", slices.clone()));
    }
    let mut sections = Vec::new();
    if let (Some(file), Some(slice)) = (&file, slice) {
        facts.extend(describe(file, slice, slices.is_some()));
        sections.push(sections_of(file));
        sections.push(symbols_of(file));
    }
    let architecture = file.as_ref().map(|file| architecture_name(file.architecture()));
    Some(Report { kind: Kind::Object, summary: facts::join([architecture, Some(gfx::bytes(size))]), facts, sections, late: None })
}

/// A universal binary's first slice (the window `object` parses; the rest are only named) and its slice list,
/// `x86-64, ARM64`. A slice's offset and size are the file's claims: `slice` cuts them to the file.
fn fat_slices<'a, Fat: FatArch>(data: Capped<'a>, arches: &[Fat]) -> (Option<Capped<'a>>, Option<String>) {
    let names: Vec<String> =
        arches.iter().take(MAX_FAT_SLICES as usize).map(|arch| architecture_name(arch.architecture())).collect();
    let first = arches.first().and_then(|arch| {
        let (offset, size) = arch.file_range();
        data.slice(offset, size)
    });
    (first, Some(names.join(", ")))
}

fn describe<'d>(file: &File<'d, Capped<'d>>, data: Capped<'d>, universal: bool) -> Vec<Fact> {
    let format = match (file.format(), file.is_64()) {
        (BinaryFormat::Elf, true) => "ELF 64-bit",
        (BinaryFormat::Elf, false) => "ELF 32-bit",
        (BinaryFormat::MachO, true) => "Mach-O 64-bit",
        (BinaryFormat::MachO, false) => "Mach-O 32-bit",
        _ => "Object file",
    };
    let kind = match (file.kind(), file.format()) {
        (ObjectKind::Relocatable, _) => "Object file",
        (ObjectKind::Executable, _) => "Executable",
        (ObjectKind::Dynamic, BinaryFormat::MachO) => "Dynamic library",
        // A PIE program is a shared object too, but it names its loader.
        (ObjectKind::Dynamic, _) if file.section_by_name(".interp").is_some() => "Executable (position-independent)",
        (ObjectKind::Dynamic, _) => "Shared object",
        (ObjectKind::Core, _) => "Core dump",
        _ => "Unknown",
    };
    let mut facts = Vec::new();
    if !universal {
        facts.push(Fact::new("Format", format));
    }
    facts.push(Fact::new("Architecture", architecture_name(file.architecture())));
    facts.push(Fact::new("Type", kind));
    facts.push(entry_fact(file, data));
    facts
}

/// The entry point row: an address, like the Sections and Symbols columns. `object` gives an ELF's entry as its
/// address, but a Mach-O built with `LC_MAIN` (every modern macOS program) as a file offset, which is turned into
/// an address through the `__TEXT` segment. Without that segment the offset is shown as what it is.
fn entry_fact<'d>(file: &File<'d, Capped<'d>>, data: Capped<'d>) -> Fact {
    let entry = file.entry();
    if entry == 0 {
        return Fact::new("Entry point", crate::style::UNKNOWN_VALUE);
    }
    if !has_main_command(data) {
        return Fact::new("Entry point", format!("{entry:#X}"));
    }
    let text = file.segments().find(|segment| matches!(segment.name_bytes(), Ok(Some(name)) if name == b"__TEXT"));
    match text {
        Some(text) => {
            let address = entry.wrapping_add(text.address()).wrapping_sub(text.file_range().0);
            Fact::new("Entry point", format!("{address:#X}"))
        }
        None => Fact::new("Entry offset", format!("{entry:#X}")),
    }
}

/// Whether the Mach-O at `data` has an `LC_MAIN` command, whose entry is a file offset. (`LC_UNIXTHREAD`, used by
/// older programs, holds the program counter, an address already.)
fn has_main_command(data: Capped<'_>) -> bool {
    fn any<'d, Mach: MachHeader>(file: &MachOFile<'d, Mach, Capped<'d>>) -> bool {
        let Ok(mut commands) = file.macho_load_commands() else { return false };
        while let Ok(Some(command)) = commands.next() {
            if matches!(command.entry_point(), Ok(Some(_))) {
                return true;
            }
        }
        false
    }
    match FileKind::parse(data) {
        Ok(FileKind::MachO64) => MachOFile64::<Endianness, _>::parse(data).is_ok_and(|file| any(&file)),
        Ok(FileKind::MachO32) => MachOFile32::<Endianness, _>::parse(data).is_ok_and(|file| any(&file)),
        _ => false,
    }
}

fn architecture_name(architecture: Architecture) -> String {
    match architecture {
        Architecture::X86_64 | Architecture::X86_64_X32 => "x86-64".into(),
        Architecture::I386 => "x86".into(),
        Architecture::Aarch64 => "ARM64".into(),
        Architecture::Arm => "ARM".into(),
        Architecture::Riscv32 => "RISC-V 32".into(),
        Architecture::Riscv64 => "RISC-V 64".into(),
        Architecture::PowerPc => "PowerPC".into(),
        Architecture::PowerPc64 => "PowerPC 64".into(),
        Architecture::Mips => "MIPS".into(),
        Architecture::Mips64 => "MIPS 64".into(),
        Architecture::S390x => "s390x".into(),
        Architecture::Xtensa => "Xtensa".into(),
        Architecture::Avr => "AVR".into(),
        Architecture::Msp430 => "MSP430".into(),
        Architecture::Unknown => "Unknown".into(),
        other => format!("{other:?}"),
    }
}

fn address_text(address: u64) -> String {
    if address == 0 { crate::style::UNKNOWN_VALUE.to_owned() } else { format!("{address:#X}") }
}

fn sections_of<'d>(file: &File<'d, Capped<'d>>) -> Section {
    let mut section = Section::new("Sections", "No sections");
    section.columns = ["Size", "Address"];
    let mut total = 0usize;
    for item in file.sections() {
        let name = item.name_bytes().map(|bytes| String::from_utf8_lossy(bytes).into_owned()).unwrap_or_default();
        // The null section every ELF file starts with has no name and no size.
        if name.is_empty() && item.size() == 0 {
            continue;
        }
        total += 1;
        if section.rows.len() == MAX_SECTION_ROWS {
            continue;
        }
        // Mach-O sections are written with their segment, `__TEXT,__text`.
        let label = match item.segment_name_bytes() {
            Ok(Some(segment)) => format!("{},{name}", String::from_utf8_lossy(segment)),
            _ => name,
        };
        let label = if label.is_empty() { crate::style::UNKNOWN_VALUE.to_owned() } else { label };
        section.rows.push(Row::new(label).cols(gfx::bytes(item.size()), address_text(item.address())));
    }
    section.title = format!("Sections ({})", facts::group(total as u64));
    section.note = cut_note(section.rows.len(), total, "sections");
    section
}

fn symbol_kind_name(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Text => "Function",
        SymbolKind::Data => "Data",
        SymbolKind::Section => "Section",
        SymbolKind::File => "File",
        SymbolKind::Label => "Label",
        SymbolKind::Tls => "Thread-local",
        _ => crate::style::UNKNOWN_VALUE,
    }
}

/// What a symbol turns into.
enum Symbol {
    Row(Row),
    /// The null symbol and unnamed section symbols say nothing, so they get no row; none of them is a loss.
    Unnamed,
    /// The name couldn't be read (a damaged table, or a read refused by a cap): the symbol is missing from the list.
    Unreadable,
}

fn symbol_row<'d>(symbol: impl ObjectSymbol<'d>) -> Symbol {
    let Ok(name) = symbol.name_bytes() else { return Symbol::Unreadable };
    if name.is_empty() {
        return Symbol::Unnamed;
    }
    // A defined symbol at address 0 is real (the first one in an object file), unlike a section with no address.
    let address = if symbol.is_undefined() { "undefined".to_owned() } else { format!("{:#X}", symbol.address()) };
    Symbol::Row(Row::new(String::from_utf8_lossy(name).into_owned()).cols(symbol_kind_name(symbol.kind()), address))
}

/// The rows for up to `MAX_SYMBOL_ROWS` symbols, and how many of those symbols are accounted for: shown, or
/// unnamed on purpose. The rest could not be read, and the list's note says so.
fn symbol_rows<'d, S: ObjectSymbol<'d>>(symbols: impl Iterator<Item = S>) -> (Vec<Row>, usize) {
    let (mut rows, mut accounted) = (Vec::new(), 0usize);
    for symbol in symbols.take(MAX_SYMBOL_ROWS) {
        match symbol_row(symbol) {
            Symbol::Row(row) => {
                rows.push(row);
                accounted += 1;
            }
            Symbol::Unnamed => accounted += 1,
            Symbol::Unreadable => {}
        }
    }
    (rows, accounted)
}

/// The static symbols, or the dynamic ones when a stripped library has only those.
fn symbols_of<'d>(file: &File<'d, Capped<'d>>) -> Section {
    let (title, total) = if file.symbols().next().is_some() {
        ("Symbols", file.symbols().count())
    } else {
        ("Dynamic symbols", file.dynamic_symbols().count())
    };
    let mut section = Section::new(format!("{title} ({})", facts::group(total as u64)), "No symbols");
    section.columns = ["Type", "Address"];
    // Only the shown rows are read: counting needs no names, and reading a name costs its share of the read cap.
    let (rows, accounted) = if title == "Symbols" { symbol_rows(file.symbols()) } else { symbol_rows(file.dynamic_symbols()) };
    section.rows = rows;
    // The note counts what the list really shows, so a name that couldn't be read is not passed off as shown.
    section.note = cut_note(accounted, total, "symbols");
    section
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
        bytes[at..at + value.len()].copy_from_slice(value);
    }

    const ELF_SECTION_HEADER_BYTES: usize = 64;
    const ELF_SYMBOL_BYTES: usize = 24;
    const ELF_TEXT_ADDRESS: u64 = 0x1000;

    /// A 64-bit little-endian ELF shared object: `.text`, `.symtab` with `main` (function), `table` (data) and
    /// `puts` (undefined), `.strtab`, and `.shstrtab`.
    fn built_elf(machine: u16) -> Vec<u8> {
        let section_names = b"\0.text\0.symtab\0.strtab\0.shstrtab\0";
        let symbol_names = b"\0main\0table\0puts\0";
        let mut symbols = vec![0u8; ELF_SYMBOL_BYTES * 4];
        let mut symbol = |index: usize, name: u32, info: u8, section: u16, value: u64, size: u64| {
            let at = index * ELF_SYMBOL_BYTES;
            put(&mut symbols, at, &name.to_le_bytes());
            symbols[at + 4] = info;
            put(&mut symbols, at + 6, &section.to_le_bytes());
            put(&mut symbols, at + 8, &value.to_le_bytes());
            put(&mut symbols, at + 16, &size.to_le_bytes());
        };
        symbol(1, 1, 0x12, 1, ELF_TEXT_ADDRESS, 16);
        symbol(2, 6, 0x11, 1, ELF_TEXT_ADDRESS + 16, 8);
        symbol(3, 12, 0x12, 0, 0, 0);
        let text = [0x90u8; 16];
        let mut body = Vec::new();
        let mut place = |data: &[u8]| {
            let offset = 64 + body.len();
            body.extend_from_slice(data);
            (offset, data.len())
        };
        let text_at = place(&text);
        let symbols_at = place(&symbols);
        let symbol_names_at = place(symbol_names);
        let section_names_at = place(section_names);
        let section_table = 64 + body.len();
        let mut elf = vec![0u8; section_table + ELF_SECTION_HEADER_BYTES * 5];
        put(&mut elf, 0, b"\x7fELF\x02\x01\x01");
        put(&mut elf, 16, &3u16.to_le_bytes());
        put(&mut elf, 18, &machine.to_le_bytes());
        put(&mut elf, 20, &1u32.to_le_bytes());
        put(&mut elf, 24, &ELF_TEXT_ADDRESS.to_le_bytes());
        put(&mut elf, 40, &(section_table as u64).to_le_bytes());
        put(&mut elf, 52, &64u16.to_le_bytes());
        put(&mut elf, 58, &(ELF_SECTION_HEADER_BYTES as u16).to_le_bytes());
        put(&mut elf, 60, &5u16.to_le_bytes());
        put(&mut elf, 62, &4u16.to_le_bytes());
        put(&mut elf, 64, &body);
        let mut header = |index: usize, name: u32, kind: u32, address: u64, at: (usize, usize), link: u32, entry: u64| {
            let h = section_table + index * ELF_SECTION_HEADER_BYTES;
            put(&mut elf, h, &name.to_le_bytes());
            put(&mut elf, h + 4, &kind.to_le_bytes());
            put(&mut elf, h + 16, &address.to_le_bytes());
            put(&mut elf, h + 24, &(at.0 as u64).to_le_bytes());
            put(&mut elf, h + 32, &(at.1 as u64).to_le_bytes());
            put(&mut elf, h + 40, &link.to_le_bytes());
            put(&mut elf, h + 44, &1u32.to_le_bytes());
            put(&mut elf, h + 56, &entry.to_le_bytes());
        };
        header(1, 1, 1, ELF_TEXT_ADDRESS, text_at, 0, 0);
        header(2, 7, 2, 0, symbols_at, 3, ELF_SYMBOL_BYTES as u64);
        header(3, 15, 3, 0, symbol_names_at, 0, 0);
        header(4, 23, 3, 0, section_names_at, 0, 0);
        elf
    }

    const MACHO_HEADER_BYTES: usize = 32;
    const MACHO_SEGMENT_BYTES: usize = 72 + 80;
    const MACHO_SYMTAB_BYTES: usize = 24;
    const CPU_TYPE_X86_64: u32 = 0x0100_0007;
    const CPU_TYPE_ARM64: u32 = 0x0100_000C;

    /// How a built Mach-O says where it starts.
    #[derive(Clone, Copy)]
    enum Start {
        Nothing,
        /// An `LC_MAIN` command: `entryoff`, a file offset.
        Main(u64),
        /// An `LC_UNIXTHREAD` command for x86-64: the program counter, an address.
        Thread(u64),
    }

    const LC_MAIN: u32 = 0x8000_0028;
    const LC_UNIXTHREAD: u32 = 0x5;
    const MACHO_MAIN_BYTES: usize = 24;
    /// The command header, flavor and count, and x86-64's 21 registers of 8 bytes.
    const MACHO_THREAD_BYTES: usize = 8 + 8 + 21 * 8;
    /// Where the program counter sits in an x86-64 thread command: after the header, flavor, count, and 16 registers.
    const THREAD_PC_AT: usize = 8 + 8 + 16 * 8;

    /// A 64-bit little-endian Mach-O executable with one `__TEXT,__text` section and the symbols `_main` and `_puts`.
    fn built_macho(cpu: u32) -> Vec<u8> {
        built_macho_starting(cpu, Start::Nothing)
    }

    fn built_macho_starting(cpu: u32, start: Start) -> Vec<u8> {
        let start_bytes = match start {
            Start::Nothing => 0,
            Start::Main(_) => MACHO_MAIN_BYTES,
            Start::Thread(_) => MACHO_THREAD_BYTES,
        };
        let commands = MACHO_SEGMENT_BYTES + MACHO_SYMTAB_BYTES + start_bytes;
        let text_at = MACHO_HEADER_BYTES + commands;
        let symbols_at = text_at + 16;
        let names_at = symbols_at + 32;
        let names = b"\0_main\0_puts\0";
        let mut macho = vec![0u8; names_at + names.len()];
        put(&mut macho, 0, &0xFEED_FACFu32.to_le_bytes());
        put(&mut macho, 4, &cpu.to_le_bytes());
        put(&mut macho, 12, &2u32.to_le_bytes());
        put(&mut macho, 16, &(2 + u32::from(start_bytes > 0)).to_le_bytes());
        put(&mut macho, 20, &(commands as u32).to_le_bytes());
        let segment = MACHO_HEADER_BYTES;
        put(&mut macho, segment, &0x19u32.to_le_bytes());
        put(&mut macho, segment + 4, &(MACHO_SEGMENT_BYTES as u32).to_le_bytes());
        put(&mut macho, segment + 8, b"__TEXT");
        put(&mut macho, segment + 24, &0x1_0000_0000u64.to_le_bytes());
        put(&mut macho, segment + 32, &0x1000u64.to_le_bytes());
        let file_size = macho.len() as u64;
        put(&mut macho, segment + 48, &file_size.to_le_bytes());
        put(&mut macho, segment + 64, &1u32.to_le_bytes());
        let section = segment + 72;
        put(&mut macho, section, b"__text");
        put(&mut macho, section + 16, b"__TEXT");
        put(&mut macho, section + 32, &0x1_0000_0000u64.to_le_bytes());
        put(&mut macho, section + 40, &16u64.to_le_bytes());
        put(&mut macho, section + 48, &(text_at as u32).to_le_bytes());
        let symtab = segment + MACHO_SEGMENT_BYTES;
        put(&mut macho, symtab, &2u32.to_le_bytes());
        put(&mut macho, symtab + 4, &(MACHO_SYMTAB_BYTES as u32).to_le_bytes());
        put(&mut macho, symtab + 8, &(symbols_at as u32).to_le_bytes());
        put(&mut macho, symtab + 12, &2u32.to_le_bytes());
        put(&mut macho, symtab + 16, &(names_at as u32).to_le_bytes());
        put(&mut macho, symtab + 20, &(names.len() as u32).to_le_bytes());
        let command = symtab + MACHO_SYMTAB_BYTES;
        match start {
            Start::Nothing => {}
            Start::Main(offset) => {
                put(&mut macho, command, &LC_MAIN.to_le_bytes());
                put(&mut macho, command + 4, &(MACHO_MAIN_BYTES as u32).to_le_bytes());
                put(&mut macho, command + 8, &offset.to_le_bytes());
            }
            Start::Thread(pc) => {
                put(&mut macho, command, &LC_UNIXTHREAD.to_le_bytes());
                put(&mut macho, command + 4, &(MACHO_THREAD_BYTES as u32).to_le_bytes());
                put(&mut macho, command + THREAD_PC_AT, &pc.to_le_bytes());
            }
        }
        // `_main`: defined in section 1 (N_SECT, external). `_puts`: undefined and external.
        put(&mut macho, symbols_at, &1u32.to_le_bytes());
        macho[symbols_at + 4] = 0x0F;
        macho[symbols_at + 5] = 1;
        put(&mut macho, symbols_at + 8, &0x1_0000_0000u64.to_le_bytes());
        put(&mut macho, symbols_at + 16, &7u32.to_le_bytes());
        macho[symbols_at + 20] = 0x01;
        put(&mut macho, names_at, names);
        macho
    }

    /// A universal binary holding `slices`, each at its own 4 KiB boundary.
    fn built_fat(slices: &[Vec<u8>]) -> Vec<u8> {
        const SLICE_ALIGN: usize = 4096;
        let mut fat = vec![0u8; SLICE_ALIGN];
        put(&mut fat, 0, &0xCAFE_BABEu32.to_be_bytes());
        put(&mut fat, 4, &(slices.len() as u32).to_be_bytes());
        for (index, slice) in slices.iter().enumerate() {
            let at = 8 + index * 20;
            let cpu = u32::from_le_bytes(slice[4..8].try_into().unwrap());
            put(&mut fat, at, &cpu.to_be_bytes());
            let slice_at = fat.len() as u32;
            put(&mut fat, at + 8, &slice_at.to_be_bytes());
            put(&mut fat, at + 12, &(slice.len() as u32).to_be_bytes());
            put(&mut fat, at + 16, &12u32.to_be_bytes());
            fat.extend_from_slice(slice);
            fat.resize(fat.len().div_ceil(SLICE_ALIGN) * SLICE_ALIGN, 0);
        }
        fat
    }

    fn report_of(bytes: &[u8], name: &str) -> Option<Report> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let report = report(&path, crate::style::UNHURRIED);
        std::fs::remove_file(path).unwrap();
        report
    }

    fn fact<'a>(report: &'a Report, label: &str) -> &'a str {
        report.facts.iter().find(|f| f.label == label).map(|f| f.value.as_str()).unwrap_or_default()
    }

    fn names(section: &Section) -> Vec<&str> {
        section.rows.iter().map(|row| row.name.as_str()).collect()
    }

    #[test]
    fn an_elf_shows_its_architecture_type_entry_sections_and_symbols() {
        let report = report_of(&built_elf(0x3E), "lib.so").expect("a built ELF parses");
        assert_eq!(fact(&report, "Format"), "ELF 64-bit");
        assert_eq!(fact(&report, "Architecture"), "x86-64");
        assert_eq!(fact(&report, "Type"), "Shared object");
        assert_eq!(fact(&report, "Entry point"), "0x1000");
        let sections = &report.sections[0];
        assert_eq!(names(sections), [".text", ".symtab", ".strtab", ".shstrtab"]);
        assert_eq!(sections.rows[0].cols, [gfx::bytes(16), "0x1000".to_owned()]);
        assert_eq!(sections.title, "Sections (4)");
        let symbols = &report.sections[1];
        assert_eq!(names(symbols), ["main", "table", "puts"]);
        assert_eq!(symbols.rows[0].cols, ["Function".to_owned(), "0x1000".to_owned()]);
        assert_eq!(symbols.rows[1].cols[0], "Data");
        assert_eq!(symbols.rows[2].cols[1], "undefined");
    }

    #[test]
    fn elf_machines_have_names() {
        for (machine, name) in [(0xB7, "ARM64"), (0x03, "x86"), (0xF3, "RISC-V 64")] {
            let report = report_of(&built_elf(machine), "m.elf").expect("parses");
            assert_eq!(fact(&report, "Architecture"), name, "machine {machine:#X}");
        }
    }

    #[test]
    fn a_macho_shows_segment_qualified_sections_and_symbols() {
        let report = report_of(&built_macho(CPU_TYPE_ARM64), "tool").expect("a built Mach-O parses");
        assert_eq!(fact(&report, "Format"), "Mach-O 64-bit");
        assert_eq!(fact(&report, "Architecture"), "ARM64");
        assert_eq!(fact(&report, "Type"), "Executable");
        assert_eq!(names(&report.sections[0]), ["__TEXT,__text"]);
        let symbols = &report.sections[1];
        assert_eq!(names(symbols), ["_main", "_puts"]);
        assert_eq!(symbols.rows[1].cols[1], "undefined");
    }

    /// `LC_MAIN` stores an offset into the file (object returns it unchanged), and the card shows addresses.
    #[test]
    fn a_macho_entry_point_is_an_address_like_the_section_column() {
        let report = report_of(&built_macho_starting(CPU_TYPE_X86_64, Start::Main(0x1000)), "main").expect("parses");
        // `__TEXT` is at 0x1_0000_0000 and starts at the file's first byte.
        assert_eq!(fact(&report, "Entry point"), "0x100001000");
        assert_eq!(report.sections[0].rows[0].cols[1], "0x100000000");
    }

    #[test]
    fn a_macho_unix_thread_entry_is_already_an_address() {
        let pc = 0x1_0000_0F00;
        let report = report_of(&built_macho_starting(CPU_TYPE_X86_64, Start::Thread(pc)), "old").expect("parses");
        assert_eq!(fact(&report, "Entry point"), "0x100000F00");
        assert_eq!(fact(&report, "Entry point"), format!("{pc:#X}"));
    }

    #[test]
    fn a_macho_without_a_start_command_has_no_entry_point() {
        let report = report_of(&built_macho(CPU_TYPE_ARM64), "lib").expect("parses");
        assert_eq!(fact(&report, "Entry point"), crate::style::UNKNOWN_VALUE);
    }

    #[test]
    fn a_macho_main_without_a_text_segment_shows_its_offset_by_name() {
        let mut macho = built_macho_starting(CPU_TYPE_X86_64, Start::Main(0x1000));
        // Rename `__TEXT` so no segment has the name.
        put(&mut macho, MACHO_HEADER_BYTES + 8, b"__DATA\0\0");
        let report = report_of(&macho, "renamed").expect("parses");
        assert_eq!(fact(&report, "Entry offset"), "0x1000");
        assert_eq!(fact(&report, "Entry point"), "");
    }

    #[test]
    fn a_symbol_whose_name_cannot_be_read_is_not_counted_as_shown() {
        let mut elf = built_elf(0x3E);
        let section_table = u64::from_le_bytes(elf[40..48].try_into().unwrap()) as usize;
        let symtab = section_table + 2 * ELF_SECTION_HEADER_BYTES;
        let symbols_at = u64::from_le_bytes(elf[symtab + 24..symtab + 32].try_into().unwrap()) as usize;
        // `main`'s name points far past the string table.
        put(&mut elf, symbols_at + ELF_SYMBOL_BYTES, &0x7FFF_FFF0u32.to_le_bytes());
        let report = report_of(&elf, "badname.so").expect("parses");
        let symbols = &report.sections[1];
        assert_eq!(names(symbols), ["table", "puts"]);
        assert_eq!(symbols.note.as_deref(), Some("First 2 of 3 symbols"));
    }

    #[test]
    fn a_universal_binary_lists_its_slices_and_shows_the_first() {
        let fat = built_fat(&[built_macho(CPU_TYPE_X86_64), built_macho(CPU_TYPE_ARM64)]);
        let report = report_of(&fat, "universal.dylib").expect("a built universal binary parses");
        assert_eq!(fact(&report, "Format"), "Mach-O universal");
        assert_eq!(fact(&report, "Slices"), "x86-64, ARM64");
        assert_eq!(fact(&report, "Architecture"), "x86-64");
        assert_eq!(names(&report.sections[1]), ["_main", "_puts"]);
    }

    #[test]
    fn a_universal_binary_with_a_slice_past_the_end_still_lists_its_slices() {
        let mut fat = built_fat(&[built_macho(CPU_TYPE_X86_64)]);
        put(&mut fat, 8 + 8, &u32::MAX.to_be_bytes());
        let report = report_of(&fat, "cut.dylib").expect("the slice list is still readable");
        assert_eq!(fact(&report, "Slices"), "x86-64");
    }

    #[test]
    fn magic_is_told_from_java_classes_and_text() {
        assert!(has_native_magic(b"\x7fELF\x02\x01\x01\0"));
        assert!(has_native_magic(&[0xCF, 0xFA, 0xED, 0xFE, 7, 0, 0, 1]));
        assert!(has_native_magic(&[0xFE, 0xED, 0xFA, 0xCF]));
        // A universal binary has a small slice count; a class file has a version of 45 or more.
        assert!(has_native_magic(&[0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 2]));
        assert!(!has_native_magic(&[0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52]));
        assert!(!has_native_magic(&[0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 0]));
        assert!(!has_native_magic(&[0xCA, 0xFE, 0xBA, 0xBE]));
        assert!(!has_native_magic(b"hello"));
        assert!(!has_native_magic(b""));
    }

    #[test]
    fn files_that_are_not_object_files_are_refused() {
        for (name, bytes) in [("empty.o", vec![]), ("text.o", b"hello".to_vec()), ("magic.o", b"\x7fELF".to_vec())] {
            assert!(report_of(&bytes, name).is_none(), "{name}");
        }
    }

    /// Every cut of a good file, and each header byte overwritten with the extremes: it parses or is refused,
    /// whatever the claimed counts, offsets, and sizes.
    #[test]
    fn truncated_and_damaged_objects_never_panic() {
        let fat = built_fat(&[built_macho(CPU_TYPE_X86_64), built_macho(CPU_TYPE_ARM64)]);
        for original in [built_elf(0x3E), built_macho(CPU_TYPE_X86_64), fat] {
            // Each write costs a few milliseconds (virus scanning), so sample the file: its headers, and the
            // tables at its end.
            for cut in (0..original.len()).step_by(original.len() / 40) {
                let _ = report_of(&original[..cut], "cut.o");
            }
            for at in (0..original.len()).filter(|&at| at < 128 || at + 400 >= original.len()) {
                for byte in [0x00, 0xFF] {
                    let mut damaged = original.clone();
                    damaged[at] = byte;
                    let _ = report_of(&damaged, "damaged.o");
                }
            }
        }
    }

    #[test]
    fn a_symbol_table_that_claims_millions_of_entries_is_refused_not_allocated() {
        // The ELF's section table says `.symtab` is 3 GB: the capped reader refuses it and the parser gives up on
        // the file, which then opens in the hex view.
        let mut elf = built_elf(0x3E);
        let section_table = u64::from_le_bytes(elf[40..48].try_into().unwrap()) as usize;
        let symtab = section_table + 2 * ELF_SECTION_HEADER_BYTES;
        put(&mut elf, symtab + 32, &(3u64 << 30).to_le_bytes());
        assert!(report_of(&elf, "huge.so").is_none());
    }

    #[test]
    fn symbol_and_section_rows_stop_at_their_caps() {
        // An ELF with MAX_SYMBOL_ROWS + 10 symbols, all named "a".
        let count = MAX_SYMBOL_ROWS + 10;
        let mut elf = built_elf(0x3E);
        let section_table = u64::from_le_bytes(elf[40..48].try_into().unwrap()) as usize;
        let symtab = section_table + 2 * ELF_SECTION_HEADER_BYTES;
        let offset = elf.len();
        let mut table = vec![0u8; ELF_SYMBOL_BYTES * count];
        for index in 1..count {
            put(&mut table, index * ELF_SYMBOL_BYTES, &1u32.to_le_bytes());
        }
        elf.extend_from_slice(&table);
        put(&mut elf, symtab + 24, &(offset as u64).to_le_bytes());
        put(&mut elf, symtab + 32, &(table.len() as u64).to_le_bytes());
        let report = report_of(&elf, "many.so").expect("parses");
        let symbols = &report.sections[1];
        assert_eq!(symbols.rows.len(), MAX_SYMBOL_ROWS);
        assert!(symbols.note.as_deref().is_some_and(|note| note.starts_with("First 5,000 of")));
        // The null symbol at index 0 is not counted.
        assert_eq!(symbols.title, format!("Symbols ({})", facts::group(count as u64 - 1)));
    }
}
