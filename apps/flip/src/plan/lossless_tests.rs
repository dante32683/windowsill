//! The move table of "Smaller, no loss", row by row, for both `typeChanges` settings.
use super::*;
use crate::{
    chunks::{FLAC_PADDING, FLAC_PICTURE, FLAC_SEEKTABLE, FLAC_STREAMINFO, FLAC_VORBIS_COMMENT},
    settings::TypeChanges::{self, Everywhere, Never},
};

fn detection(source: &str) -> Detection {
    let kind = match source {
        "png" | "jpg" | "webp" => Kind::Image,
        "wav" | "flac" => Kind::Audio,
        _ => Kind::Video,
    };
    Detection {
        kind,
        source: source.into(),
        animated: false,
    }
}
fn chunks(kinds: &[&[u8; 4]]) -> Vec<[u8; 4]> {
    kinds.iter().map(|kind| **kind).collect()
}
/// An 8-bit still PNG of ordinary size with the given chunk types between IHDR and IEND.
fn png(extra: &[&[u8; 4]]) -> Facts {
    let mut kinds: Vec<&[u8; 4]> = vec![b"IHDR", b"IDAT"];
    kinds.extend_from_slice(extra);
    kinds.push(b"IEND");
    Facts {
        width: 800,
        height: 600,
        bit_depth: 8,
        chunks: chunks(&kinds),
        srgb_signaling_only: true,
        ..Facts::default()
    }
}
fn wav(bits: u8, format: SampleFormat, extra: &[&[u8; 4]]) -> Facts {
    let mut kinds: Vec<&[u8; 4]> = vec![b"fmt ", b"data"];
    kinds.extend_from_slice(extra);
    Facts {
        bit_depth: bits,
        sample_format: format,
        chunks: chunks(&kinds),
        ..Facts::default()
    }
}
fn pick(source: &str, facts: &Facts, setting: TypeChanges) -> Move {
    lossless_move(&detection(source), facts, setting)
}
fn is_no_move(found: Move) -> bool {
    matches!(found, Move::NoMove(_))
}

#[test]
fn plain_8_bit_png_becomes_webp_unless_type_changes_are_off() {
    assert_eq!(pick("png", &png(&[]), Everywhere), Move::PngToWebp);
    assert_eq!(
        pick("png", &png(&[]), Never),
        Move::PngOptimize { reductions: true }
    );
}

#[test]
fn png_chunks_webp_keeps_still_allow_the_webp_move() {
    let facts = png(&[
        b"tRNS", b"iCCP", b"eXIf", b"sRGB", b"gAMA", b"cHRM", b"iDOT",
    ]);
    assert_eq!(pick("png", &facts, Everywhere), Move::PngToWebp);
}

#[test]
fn png_with_text_or_phys_uses_oxipng_not_webp() {
    for chunk in [b"tEXt", b"pHYs", b"iTXt", b"tIME", b"zTXt"] {
        assert_eq!(
            pick("png", &png(&[chunk]), Everywhere),
            Move::PngOptimize { reductions: true },
            "{}",
            String::from_utf8_lossy(chunk)
        );
    }
}

#[test]
fn png_signaling_that_is_not_srgb_uses_oxipng() {
    let mut facts = png(&[b"gAMA"]);
    facts.srgb_signaling_only = false;
    assert_eq!(
        pick("png", &facts, Everywhere),
        Move::PngOptimize { reductions: true }
    );
}

#[test]
fn png_with_bkgd_sbit_or_hist_turns_reductions_off() {
    for chunk in [b"bKGD", b"sBIT", b"hIST"] {
        for setting in [Everywhere, Never] {
            assert_eq!(
                pick("png", &png(&[chunk]), setting),
                Move::PngOptimize { reductions: false },
                "{}",
                String::from_utf8_lossy(chunk)
            );
        }
    }
}

#[test]
fn png_with_a_c2pa_manifest_or_animation_has_no_move() {
    for setting in [Everywhere, Never] {
        assert!(is_no_move(pick("png", &png(&[b"caBX"]), setting)));
        let mut apng = png(&[b"acTL"]);
        apng.animated = true;
        assert!(is_no_move(pick("png", &apng, setting)));
    }
}

#[test]
fn sixteen_bit_and_large_pngs_stay_png() {
    let mut deep = png(&[]);
    deep.bit_depth = 16;
    let mut wide = png(&[]);
    wide.width = WEBP_MAX_SIDE_PIXELS + 1;
    let mut at_limit = png(&[]);
    at_limit.width = WEBP_MAX_SIDE_PIXELS;
    at_limit.height = WEBP_MAX_SIDE_PIXELS;
    assert_eq!(
        pick("png", &deep, Everywhere),
        Move::PngOptimize { reductions: true }
    );
    assert_eq!(
        pick("png", &wide, Everywhere),
        Move::PngOptimize { reductions: true }
    );
    assert_eq!(pick("png", &at_limit, Everywhere), Move::PngToWebp);
}

#[test]
fn jpeg_transcodes_unless_it_has_app11() {
    for setting in [Everywhere, Never] {
        assert_eq!(pick("jpg", &Facts::default(), setting), Move::JpegTranscode);
        let with_jumbf = Facts {
            jpeg_app11: true,
            ..Facts::default()
        };
        assert!(is_no_move(pick("jpg", &with_jumbf, setting)));
    }
}

#[test]
fn webp_moves_only_for_one_lossless_frame() {
    let lossless = Facts {
        lossless_webp: true,
        ..Facts::default()
    };
    let animated = Facts {
        lossless_webp: true,
        animated: true,
        ..Facts::default()
    };
    for setting in [Everywhere, Never] {
        assert_eq!(pick("webp", &lossless, setting), Move::WebpRecompress);
        assert!(is_no_move(pick("webp", &animated, setting)));
        assert!(is_no_move(pick("webp", &Facts::default(), setting)));
    }
}

#[test]
fn wav_becomes_flac_only_when_samples_and_chunks_fit() {
    for bits in [16, 24] {
        assert_eq!(
            pick("wav", &wav(bits, SampleFormat::Integer, &[]), Everywhere),
            Move::WavToFlac
        );
    }
    let tagged = wav(16, SampleFormat::Integer, &[b"INFO", b"JUNK", b"fact"]);
    assert_eq!(pick("wav", &tagged, Everywhere), Move::WavToFlac);
    assert!(is_no_move(pick(
        "wav",
        &wav(32, SampleFormat::Integer, &[]),
        Everywhere
    )));
    assert!(is_no_move(pick(
        "wav",
        &wav(32, SampleFormat::Float, &[]),
        Everywhere
    )));
    assert!(is_no_move(pick(
        "wav",
        &wav(16, SampleFormat::Unknown, &[]),
        Everywhere
    )));
    // With type changes off a WAV has no move at all.
    assert!(is_no_move(pick(
        "wav",
        &wav(16, SampleFormat::Integer, &[]),
        Never
    )));
}

#[test]
fn wav_with_a_chunk_flac_cannot_hold_has_no_move() {
    for chunk in [
        b"cue ", b"smpl", b"bext", b"iXML", b"axml", b"id3 ", b"LIST",
    ] {
        assert!(
            is_no_move(pick(
                "wav",
                &wav(16, SampleFormat::Integer, &[chunk]),
                Everywhere
            )),
            "{}",
            String::from_utf8_lossy(chunk)
        );
    }
}

#[test]
fn flac_recompresses_unless_it_has_cuesheet_or_application_blocks() {
    let plain = Facts {
        flac_blocks: vec![
            FLAC_STREAMINFO,
            FLAC_VORBIS_COMMENT,
            FLAC_PICTURE,
            FLAC_SEEKTABLE,
            FLAC_PADDING,
        ],
        ..Facts::default()
    };
    for setting in [Everywhere, Never] {
        assert_eq!(pick("flac", &plain, setting), Move::FlacRecompress);
        for block in [2u8, 5u8] {
            // APPLICATION is 2, CUESHEET is 5.
            let mut facts = plain.clone();
            facts.flac_blocks.push(block);
            assert!(is_no_move(pick("flac", &facts, setting)));
        }
    }
}

#[test]
fn video_containers_remux_and_everything_else_has_no_move() {
    for source in ["mp4", "mov", "mkv", "webm"] {
        for setting in [Everywhere, Never] {
            assert_eq!(pick(source, &Facts::default(), setting), Move::Remux);
        }
    }
    for source in ["gif", "avif", "mp3", "m4a", "opus", "txt", "md"] {
        assert!(
            is_no_move(pick(source, &Facts::default(), Everywhere)),
            "{source}"
        );
    }
}

#[test]
fn the_move_names_the_format_it_writes() {
    assert_eq!(Move::PngToWebp.format(Format::Png), Format::Webp);
    assert_eq!(Move::WavToFlac.format(Format::Wav), Format::Flac);
    assert_eq!(Move::Remux.format(Format::Mkv), Format::Mkv);
    assert_eq!(Move::NoMove("x").format(Format::Gif), Format::Gif);
}

#[test]
fn saving_floor_is_one_percent_and_4096_bytes_each_side_of_both() {
    // The byte floor binds on a small file: 4096 of 100,000 is 4.1%.
    assert!(lossless_saving_enough(100_000, 100_000 - 4096));
    assert!(!lossless_saving_enough(100_000, 100_000 - 4095));
    // The percent floor binds on a large one: 1% of 10,000,000 is 100,000.
    assert!(lossless_saving_enough(10_000_000, 10_000_000 - 100_000));
    assert!(!lossless_saving_enough(10_000_000, 10_000_000 - 99_999));
    // A candidate no smaller, or larger, never qualifies.
    assert!(!lossless_saving_enough(10_000, 10_000));
    assert!(!lossless_saving_enough(10_000, 20_000));
    assert!(!lossless_saving_enough(0, 0));
}
