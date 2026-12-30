//! Sample-exact WAV trimming (`docs/trim.md`, Audio): the samples between the cuts are copied under a fresh RIFF
//! header with the source's `fmt ` chunk, so nothing is decoded or re-encoded. Only uncompressed samples are handled
//! (PCM or IEEE float, plain or in a `WAVE_FORMAT_EXTENSIBLE` header), where `fmt `'s block align is one sample
//! frame; a compressed format (ADPCM, µ-law, MP3 in WAV) is refused, since its blocks hold many frames and need
//! bookkeeping a byte cut can't keep. Other chunks (`LIST`, cue points) are left out of the result, since their
//! offsets would no longer be right.

use crate::Keep;
use std::io::{Read, Seek, SeekFrom};

/// What a WAV file says about its samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub channels: u16,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    /// Bytes per sample frame (all channels), the unit a cut lands on.
    pub block_align: u16,
}

/// Where a WAV's parts lie, read from its chunk headers without loading the samples: its layout, its `fmt ` chunk
/// as written, and the byte range of its sample data. A long file is trimmed from this by copying the kept range
/// straight from the source (`Located::cut`), so memory stays flat whatever the length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Located {
    pub layout: Layout,
    fmt: Vec<u8>,
    data_at: u64,
    data_len: u64,
}

/// What a trimmed WAV is made of: a header to write, then the source bytes in `data`, then a pad byte when `pad`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cut {
    pub header: Vec<u8>,
    pub data: std::ops::Range<u64>,
    pub pad: bool,
}

/// A parsed in-memory WAV: `Located` plus the bytes it points into.
#[derive(Debug)]
pub struct Wav<'a> {
    pub layout: Layout,
    located: Located,
    bytes: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    NotWav,
    NoFormat,
    NoData,
    /// The format's block align is 0 or the data doesn't come in whole blocks.
    BadBlocks,
    /// The samples are compressed (the `fmt ` chunk's format tag), so a cut can't land on a frame by bytes.
    Unsupported(u16),
    /// Reading the file failed (the kind of the I/O error).
    Read(std::io::ErrorKind),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Error::NotWav => "not a WAV file",
            Error::NoFormat => "WAV has no fmt chunk",
            Error::NoData => "WAV has no data chunk",
            Error::BadBlocks => "WAV sample data isn't in whole blocks",
            Error::Unsupported(_) => {
                "WAV samples are compressed; only PCM and float WAV can be cut"
            }
            Error::Read(_) => "couldn't read the WAV",
        })
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Read(e.kind())
    }
}

const RIFF_HEADER: usize = 12;
const CHUNK_HEADER: usize = 8;
/// The `fmt ` fields a cut needs: format tag, channels, sample rate, byte rate, block align, bits per sample.
const FMT_MIN: usize = 16;
/// The largest `fmt ` chunk read: the extensible header is 40 bytes, so anything near this is not a real one, and
/// the cap keeps a corrupt size from allocating gigabytes.
const FMT_MAX: u64 = 1024;
/// The most chunks read before giving up on finding `fmt ` and `data`. Real files have a handful (`fmt `, `data`,
/// `LIST`, `bext`, `cue `, `JUNK`); the cap keeps a crafted file of empty chunks from costing a seek and a read for
/// every 8 bytes of a long file.
const MAX_CHUNKS: usize = 1024;
/// Format tags (mmreg.h): integer PCM, IEEE float, and the extensible header that names one of them in its
/// sub-format GUID.
const FORMAT_PCM: u16 = 0x0001;
const FORMAT_FLOAT: u16 = 0x0003;
const FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `WAVEFORMATEXTENSIBLE`'s extra bytes after the 18-byte `WAVEFORMATEX` (its cbSize): valid bits, channel mask,
/// and the sub-format GUID.
const EXTENSIBLE_EXTRA: u16 = 22;
/// Where cbSize sits, and where the sub-format GUID starts in an extensible `fmt ` chunk, and the chunk's whole
/// length.
const CB_SIZE_AT: usize = 16;
const SUBFORMAT_AT: usize = 24;
const EXTENSIBLE_FMT: usize = SUBFORMAT_AT + 16;
/// The sub-format GUID after its first two bytes (the format tag): `KSDATAFORMAT_SUBTYPE_*`'s shared
/// `xxxxxxxx-0000-0010-8000-00aa00389b71`, as stored little-endian.
const SUBFORMAT_TAIL: [u8; 14] = [
    0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// Whether `fmt` describes uncompressed samples, where one block is one sample frame.
fn uncompressed(fmt: &[u8]) -> bool {
    let plain = |tag: u16| tag == FORMAT_PCM || tag == FORMAT_FLOAT;
    match u16_at(fmt, 0) {
        FORMAT_EXTENSIBLE => {
            fmt.len() >= EXTENSIBLE_FMT
                && u16_at(fmt, CB_SIZE_AT) >= EXTENSIBLE_EXTRA
                && plain(u16_at(fmt, SUBFORMAT_AT))
                && fmt[SUBFORMAT_AT + 2..EXTENSIBLE_FMT] == SUBFORMAT_TAIL
        }
        tag => plain(tag),
    }
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

impl Located {
    /// Reads the chunk headers of `file`. A data chunk whose stated size runs past the file (a recording a crash
    /// cut short) is cut to the file and then to its last whole sample frame.
    pub fn read<R: Read + Seek>(file: &mut R) -> Result<Self, Error> {
        let len = file.seek(SeekFrom::End(0))?;
        let mut riff = [0u8; RIFF_HEADER];
        file.seek(SeekFrom::Start(0))?;
        if len < RIFF_HEADER as u64 || file.read_exact(&mut riff).is_err() {
            return Err(Error::NotWav);
        }
        if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
            return Err(Error::NotWav);
        }
        let (mut fmt, mut data) = (None, None);
        let mut at = RIFF_HEADER as u64;
        let mut chunks = 0;
        while at + CHUNK_HEADER as u64 <= len
            && (fmt.is_none() || data.is_none())
            && chunks < MAX_CHUNKS
        {
            chunks += 1;
            let mut header = [0u8; CHUNK_HEADER];
            file.seek(SeekFrom::Start(at))?;
            file.read_exact(&mut header)?;
            let size = u64::from(u32_at(&header, 4));
            let body = at + CHUNK_HEADER as u64;
            let end = (body + size).min(len);
            match &header[0..4] {
                b"fmt "
                    if size >= FMT_MIN as u64
                        && (FMT_MIN as u64..=FMT_MAX).contains(&(end - body)) =>
                {
                    let mut bytes = vec![0u8; (end - body) as usize];
                    file.read_exact(&mut bytes)?;
                    fmt = Some(bytes);
                }
                b"data" => data = Some((body, end - body, end < body + size)),
                _ => {}
            }
            // Chunks are padded to even sizes.
            at = end + (size & 1);
        }
        let fmt = fmt.ok_or(Error::NoFormat)?;
        let (data_at, data_len, clipped) = data.ok_or(Error::NoData)?;
        if !uncompressed(&fmt) {
            return Err(Error::Unsupported(u16_at(&fmt, 0)));
        }
        let layout = Layout {
            channels: u16_at(&fmt, 2),
            sample_rate: u32_at(&fmt, 4),
            bits_per_sample: u16_at(&fmt, 14),
            block_align: u16_at(&fmt, 12),
        };
        if layout.block_align == 0 || layout.sample_rate == 0 {
            return Err(Error::BadBlocks);
        }
        let block = u64::from(layout.block_align);
        // A cut-short recording keeps its whole frames; a chunk the file holds in full must already be whole.
        let data_len = match data_len % block {
            0 => data_len,
            _ if clipped => data_len - data_len % block,
            _ => return Err(Error::BadBlocks),
        };
        Ok(Located {
            layout,
            fmt,
            data_at,
            data_len,
        })
    }

    /// How long the clip is, in seconds.
    pub fn duration(&self) -> f64 {
        self.frames() as f64 / self.layout.sample_rate as f64
    }

    /// The number of sample frames.
    pub fn frames(&self) -> u64 {
        self.data_len / u64::from(self.layout.block_align)
    }

    /// The sample frame a time lands on, rounded to the nearest frame and held within the clip.
    pub fn frame_at(&self, seconds: f64) -> u64 {
        ((seconds.max(0.0) * self.layout.sample_rate as f64).round() as u64).min(self.frames())
    }

    /// The parts of a new WAV holding only `keep`'s frames: a RIFF header with the source's `fmt ` chunk, the
    /// source's byte range of those frames, and whether a pad byte ends it.
    pub fn cut(&self, keep: Keep) -> Cut {
        let block = u64::from(self.layout.block_align);
        let from = self.frame_at(keep.start);
        let to = self.frame_at(keep.end).max(from);
        let data_len = (to - from) * block;
        let fmt_padded = self.fmt.len() + (self.fmt.len() & 1);
        let pad = data_len & 1 == 1;
        let riff_size = 4
            + CHUNK_HEADER as u64
            + fmt_padded as u64
            + CHUNK_HEADER as u64
            + data_len
            + u64::from(pad);
        let mut header = Vec::with_capacity(RIFF_HEADER + CHUNK_HEADER * 2 + fmt_padded);
        header.extend_from_slice(b"RIFF");
        // Kept data within a few dozen bytes of 4 GiB overflows the RIFF size; the common convention is to write
        // the largest size, since readers go by the data chunk's size (which the source's own u32 bounds).
        header.extend_from_slice(&u32::try_from(riff_size).unwrap_or(u32::MAX).to_le_bytes());
        header.extend_from_slice(b"WAVE");
        header.extend_from_slice(b"fmt ");
        header.extend_from_slice(&(self.fmt.len() as u32).to_le_bytes());
        header.extend_from_slice(&self.fmt);
        if self.fmt.len() & 1 == 1 {
            header.push(0);
        }
        header.extend_from_slice(b"data");
        header.extend_from_slice(&(data_len as u32).to_le_bytes());
        let start = self.data_at + from * block;
        Cut {
            header,
            data: start..start + data_len,
            pad,
        }
    }
}

impl<'a> Wav<'a> {
    /// Reads the chunks of `bytes` (`Located::read` over memory).
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        let located = Located::read(&mut std::io::Cursor::new(bytes))?;
        Ok(Wav {
            layout: located.layout,
            located,
            bytes,
        })
    }

    /// How long the clip is, in seconds.
    pub fn duration(&self) -> f64 {
        self.located.duration()
    }

    /// The number of sample frames.
    pub fn frames(&self) -> usize {
        self.located.frames() as usize
    }

    /// The sample data.
    pub fn samples(&self) -> &'a [u8] {
        let at = self.located.data_at as usize;
        &self.bytes[at..at + self.located.data_len as usize]
    }

    /// A new WAV holding only `keep`'s frames: a RIFF header, the source's `fmt ` chunk, and the data.
    pub fn trimmed(&self, keep: Keep) -> Vec<u8> {
        let cut = self.located.cut(keep);
        let mut out = cut.header;
        out.extend_from_slice(&self.bytes[cut.data.start as usize..cut.data.end as usize]);
        if cut.pad {
            out.push(0);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 8_000;
    const CHANNELS: u16 = 1;
    const BITS: u16 = 16;

    /// One second of a 16-bit mono ramp (sample i holds i), with a LIST chunk before the data as editors write.
    fn ramp() -> Vec<u8> {
        let frames = RATE as usize;
        let data: Vec<u8> = (0..frames).flat_map(|i| (i as i16).to_le_bytes()).collect();
        let list = b"INFOISFT\x05\0\0\0trim\0\0"; // an odd-sized sub-chunk, padded
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&1u16.to_le_bytes()); // PCM
        fmt.extend_from_slice(&CHANNELS.to_le_bytes());
        fmt.extend_from_slice(&RATE.to_le_bytes());
        fmt.extend_from_slice(&(RATE * u32::from(CHANNELS) * u32::from(BITS) / 8).to_le_bytes());
        fmt.extend_from_slice(&(CHANNELS * BITS / 8).to_le_bytes());
        fmt.extend_from_slice(&BITS.to_le_bytes());
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF\0\0\0\0WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        out.extend_from_slice(&fmt);
        out.extend_from_slice(b"LIST");
        out.extend_from_slice(&(list.len() as u32).to_le_bytes());
        out.extend_from_slice(list);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        let riff = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&riff.to_le_bytes());
        out
    }

    #[test]
    fn parses_layout_past_other_chunks() {
        let bytes = ramp();
        let wav = Wav::parse(&bytes).unwrap();
        assert_eq!(
            wav.layout,
            Layout {
                channels: 1,
                sample_rate: RATE,
                bits_per_sample: 16,
                block_align: 2
            }
        );
        assert_eq!(wav.frames(), RATE as usize);
        assert!((wav.duration() - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn trims_to_the_exact_samples() {
        let bytes = ramp();
        let wav = Wav::parse(&bytes).unwrap();
        let cut = wav.trimmed(Keep {
            start: 0.25,
            end: 0.5,
        });
        let again = Wav::parse(&cut).unwrap();
        assert_eq!(again.layout, wav.layout);
        assert_eq!(again.frames(), 2_000);
        // The first kept sample is the ramp's sample at a quarter second, and the header sizes are consistent.
        assert_eq!(
            i16::from_le_bytes([again.samples()[0], again.samples()[1]]),
            2_000
        );
        assert_eq!(u32_at(&cut, 4) as usize, cut.len() - 8);
        assert_eq!(
            cut.len(),
            RIFF_HEADER + CHUNK_HEADER + FMT_MIN + CHUNK_HEADER + 4_000
        );
    }

    #[test]
    fn a_cut_past_the_end_stops_at_the_end() {
        let bytes = ramp();
        let wav = Wav::parse(&bytes).unwrap();
        let cut = wav.trimmed(Keep {
            start: 0.9,
            end: 5.0,
        });
        assert_eq!(Wav::parse(&cut).unwrap().frames(), 800);
    }

    /// `ramp()` with its `fmt ` chunk's format tag set to `tag`, and, for an extensible header, its sub-format.
    fn with_format(tag: u16, subformat: Option<u16>) -> Vec<u8> {
        let mut bytes = ramp();
        let fmt_at = RIFF_HEADER + CHUNK_HEADER;
        bytes[fmt_at..fmt_at + 2].copy_from_slice(&tag.to_le_bytes());
        let Some(subformat) = subformat else {
            return bytes;
        };
        // WAVE_FORMAT_EXTENSIBLE: cbSize 22, valid bits, channel mask, then the sub-format GUID.
        let mut extension = Vec::new();
        extension.extend_from_slice(&EXTENSIBLE_EXTRA.to_le_bytes());
        extension.extend_from_slice(&BITS.to_le_bytes());
        extension.extend_from_slice(&0u32.to_le_bytes());
        extension.extend_from_slice(&subformat.to_le_bytes());
        extension.extend_from_slice(&SUBFORMAT_TAIL);
        let size_at = RIFF_HEADER + 4;
        let size = u32_at(&bytes, size_at) as usize + extension.len();
        bytes[size_at..size_at + 4].copy_from_slice(&(size as u32).to_le_bytes());
        let end = fmt_at + FMT_MIN;
        bytes.splice(end..end, extension);
        bytes
    }

    #[test]
    fn takes_pcm_and_float_and_refuses_compressed_formats() {
        // IMA ADPCM, whose block align counts compressed blocks, not sample frames.
        const ADPCM: u16 = 0x0011;
        assert!(Wav::parse(&with_format(FORMAT_PCM, None)).is_ok());
        assert!(Wav::parse(&with_format(FORMAT_FLOAT, None)).is_ok());
        assert!(Wav::parse(&with_format(FORMAT_EXTENSIBLE, Some(FORMAT_PCM))).is_ok());
        assert!(Wav::parse(&with_format(FORMAT_EXTENSIBLE, Some(FORMAT_FLOAT))).is_ok());
        assert_eq!(
            Wav::parse(&with_format(ADPCM, None)).err(),
            Some(Error::Unsupported(ADPCM))
        );
        assert_eq!(
            Wav::parse(&with_format(FORMAT_EXTENSIBLE, Some(ADPCM))).err(),
            Some(Error::Unsupported(FORMAT_EXTENSIBLE))
        );
        // An extensible header too short to hold its sub-format.
        assert_eq!(
            Wav::parse(&with_format(FORMAT_EXTENSIBLE, None)).err(),
            Some(Error::Unsupported(FORMAT_EXTENSIBLE))
        );
    }

    #[test]
    fn refuses_what_isnt_wav() {
        assert_eq!(
            Wav::parse(b"RIFF\0\0\0\0AVI LIST").err(),
            Some(Error::NotWav)
        );
        assert_eq!(
            Wav::parse(b"RIFF\0\0\0\0WAVEdata\x02\0\0\0ab").err(),
            Some(Error::NoFormat)
        );
    }

    #[test]
    fn a_recording_cut_short_keeps_its_whole_frames() {
        // 16-bit stereo, so a frame is 4 bytes; a crash leaves the data chunk's stated size past the end.
        let mut bytes = ramp();
        let block_at = RIFF_HEADER + CHUNK_HEADER + 12;
        bytes[block_at..block_at + 2].copy_from_slice(&4u16.to_le_bytes());
        bytes.truncate(bytes.len() - 3);
        let wav = Wav::parse(&bytes).unwrap();
        assert_eq!(wav.frames(), (2 * RATE as usize - 3) / 4);
        // A chunk the file holds in full but in part-frames is still refused.
        let mut odd = ramp();
        odd[block_at..block_at + 2].copy_from_slice(&3u16.to_le_bytes());
        assert_eq!(Wav::parse(&odd).err(), Some(Error::BadBlocks));
    }

    #[test]
    fn a_file_of_empty_chunks_gives_up_after_the_cap() {
        let mut bytes = b"RIFF\0\0\0\0WAVE".to_vec();
        for _ in 0..MAX_CHUNKS {
            bytes.extend_from_slice(b"JUNK\0\0\0\0");
        }
        let ramp = ramp();
        bytes.extend_from_slice(&ramp[RIFF_HEADER..]);
        // fmt and data come only after the cap, so the walk stops before them.
        assert_eq!(Wav::parse(&bytes).err(), Some(Error::NoFormat));
        assert!(Wav::parse(&ramp).is_ok());
    }
}
