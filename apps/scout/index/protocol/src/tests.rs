//! Round trips, every limit at its edge and one past, each malformed case, the header's layout pinned byte for
//! byte, and a fuzz pass over valid frames that must never panic or allocate past the caps.
use crate::*;
use std::io::Cursor;

fn search() -> Search {
    Search {
        wait_current: true,
        order: Order::RecentFirst,
        kind: Kind::Extensions(vec!["png".into(), "jpg".into()]),
        cap: 10_000,
        terms: vec![
            Term {
                role: Role::Path,
                text: "windowsill".into(),
            },
            Term {
                role: Role::Excluded,
                text: "target".into(),
            },
            Term {
                role: Role::Name,
                text: "Résumé".into(),
            },
        ],
        size: None,
    }
}

/// A results frame with `rows` rows, the last with a non-ASCII name.
fn results_frame(rows: usize, total: u64) -> Vec<u8> {
    let mut frame = Vec::new();
    let mut w = ResultsWriter::new(&mut frame, State::Rebuilding, 42);
    for i in 0..rows {
        let path = format!(r"C:\Users\ellis\file{i}\Résumé {i}.pdf");
        let name = format!("Résumé {i}.pdf");
        assert!(w.row(
            Some(1_700_000_000 + i as i64),
            i % 2 == 0,
            name.len(),
            |b| { b.extend_from_slice(path.as_bytes()) }
        ));
    }
    w.finish(total, 0);
    frame
}

fn split(frame: &[u8]) -> (Header, &[u8]) {
    let (header, payload) = frame.split_at(HEADER_BYTES);
    (
        Header::from_bytes(header.try_into().unwrap()).unwrap(),
        payload,
    )
}

#[test]
fn the_header_layout_is_pinned() {
    let bytes = Header::new(kind::SEARCH, flags::WAIT_CURRENT, 0x0102_0304).to_bytes();
    assert_eq!(
        bytes,
        [b'S', b'C', b'I', b'X', 1, 0, 1, 1, 0x04, 0x03, 0x02, 0x01]
    );
    assert_eq!(Header::from_bytes(&bytes).unwrap().length, 0x0102_0304);
}

#[test]
fn a_search_round_trips() {
    let search = search();
    let (flags, payload) = search.encode().unwrap();
    assert_eq!(Search::decode(flags, &payload).unwrap(), search);
    for kind in [Kind::Any, Kind::Folders, Kind::Files] {
        let s = Search {
            kind,
            wait_current: false,
            ..search.clone()
        };
        let (flags, payload) = s.encode().unwrap();
        assert_eq!(flags, 0);
        assert_eq!(Search::decode(flags, &payload).unwrap(), s);
    }
    // Through a stream, as the server reads it.
    let mut stream = Vec::new();
    let (flags, payload) = search.encode().unwrap();
    write_frame(&mut stream, kind::SEARCH, flags, &payload).unwrap();
    let (header, read) = read_frame(&mut Cursor::new(&stream), MAX_REQUEST_BYTES).unwrap();
    assert_eq!((header.kind, header.flags), (kind::SEARCH, flags));
    assert_eq!(Search::decode(header.flags, &read).unwrap(), search);
}

/// A size range rides at the end of the payload under `flags::SIZE`; a search without one is byte for byte
/// what a service from before sizes reads. An inverted range, a cut one, and one without its flag are refused.
#[test]
fn a_size_range_round_trips_behind_its_flag() {
    let plain = search();
    let (plain_flags, plain_payload) = plain.encode().unwrap();
    let sized = Search {
        size: Some(SizeRange {
            min: 10 << 20,
            max: u64::MAX,
        }),
        ..plain.clone()
    };
    let (flags, payload) = sized.encode().unwrap();
    assert_eq!(flags, plain_flags | flags::SIZE);
    assert_eq!(payload[..plain_payload.len()], plain_payload[..]);
    assert_eq!(payload.len(), plain_payload.len() + 16);
    assert_eq!(Search::decode(flags, &payload).unwrap(), sized);
    let page = PagedSearch {
        skip: 7,
        search: sized.clone(),
    };
    let (page_flags, page_payload) = page.encode().unwrap();
    assert_eq!(
        PagedSearch::decode(page_flags, &page_payload).unwrap(),
        page
    );

    assert!(
        Search::decode(plain_flags, &payload)
            .unwrap_err()
            .contains("left over")
    );
    assert!(Search::decode(flags, &payload[..payload.len() - 1]).is_err());
    let mut inverted = payload.clone();
    let max_at = payload.len() - 8;
    inverted[max_at..].copy_from_slice(&1u64.to_le_bytes());
    assert!(
        Search::decode(flags, &inverted)
            .unwrap_err()
            .contains("size range")
    );
    let backwards = Search {
        size: Some(SizeRange { min: 2, max: 1 }),
        ..plain
    };
    assert!(backwards.encode().is_err());
}

#[test]
fn a_paged_search_round_trips_and_checks_its_skip() {
    let page = PagedSearch {
        skip: 30_000,
        search: search(),
    };
    let (flags, payload) = page.encode().unwrap();
    assert_eq!(flags, flags::WAIT_CURRENT);
    assert_eq!(payload[..8], 30_000u64.to_le_bytes());
    assert_eq!(PagedSearch::decode(flags, &payload).unwrap(), page);
    let over = PagedSearch {
        skip: MAX_SKIP + 1,
        search: search(),
    };
    assert!(over.encode().is_err());
    let mut bytes = (MAX_SKIP + 1).to_le_bytes().to_vec();
    bytes.extend_from_slice(&payload[8..]);
    assert!(PagedSearch::decode(flags, &bytes).is_err());
    // A payload shorter than the skip, and one with no search after it.
    assert!(PagedSearch::decode(0, &payload[..5]).is_err());
    assert!(PagedSearch::decode(0, &payload[..8]).is_err());
    // A paged reply sets MORE only when matches remain after its rows.
    let mut frame = Vec::new();
    let mut w = ResultsWriter::new(&mut frame, State::Ready, 0);
    assert!(w.row(None, false, 1, |b| b.extend_from_slice(b"C:\\a")));
    w.finish(5, 4);
    assert_eq!(split(&frame).0.flags, 0);
    let mut w = ResultsWriter::new(&mut frame, State::Ready, 0);
    assert!(w.row(None, false, 1, |b| b.extend_from_slice(b"C:\\a")));
    w.finish(5, 3);
    assert_eq!(split(&frame).0.flags, flags::MORE);
}

#[test]
fn results_round_trip_with_names_and_more() {
    let frame = results_frame(3, 3);
    let (header, payload) = split(&frame);
    assert_eq!(header.kind, kind::RESULTS);
    assert_eq!(header.length as usize, payload.len());
    let results = Results::decode(header.flags, payload).unwrap();
    assert!(!results.more);
    assert_eq!(
        (results.state, results.lag_ms, results.total),
        (State::Rebuilding, 42, 3)
    );
    assert_eq!(results.rows.len(), 3);
    assert_eq!(results.rows[2].name(), "Résumé 2.pdf");
    assert_eq!(results.rows[2].path, r"C:\Users\ellis\file2\Résumé 2.pdf");
    assert!(results.rows[0].directory && !results.rows[1].directory);
    assert_eq!(results.rows[1].modified, Some(1_700_000_001));
    // More matches than rows sets MORE.
    let frame = results_frame(2, 5);
    let (header, payload) = split(&frame);
    assert_eq!(header.flags, flags::MORE);
    assert!(Results::decode(header.flags, payload).unwrap().more);
    // A row without a date.
    let mut frame = Vec::new();
    let mut w = ResultsWriter::new(&mut frame, State::Ready, 0);
    w.row(None, false, 1, |b| b.extend_from_slice(b"C:\\x"));
    w.finish(1, 0);
    let (header, payload) = split(&frame);
    assert_eq!(
        Results::decode(header.flags, payload).unwrap().rows[0].modified,
        None
    );
}

#[test]
fn a_reply_that_would_pass_the_limit_stops_and_sets_more() {
    let mut frame = Vec::new();
    let mut w = ResultsWriter::new(&mut frame, State::Ready, 0);
    let path = "x".repeat(1 << 20);
    let mut added = 0;
    while w.row(None, false, 1, |b| b.extend_from_slice(path.as_bytes())) {
        added += 1;
    }
    // 8 MiB holds seven 1 MiB rows with their fixed parts, not eight.
    assert_eq!(added, 7);
    assert!(
        !w.row(None, false, 1, |b| b.push(b'y')),
        "a full reply stays full"
    );
    w.finish(added, 0);
    let (header, payload) = split(&frame);
    assert!(payload.len() <= MAX_REPLY_BYTES as usize);
    assert_eq!(header.flags, flags::MORE);
    assert_eq!(
        Results::decode(header.flags, payload).unwrap().rows.len(),
        7
    );
}

#[test]
fn errors_and_status_round_trip() {
    for code in [
        ErrorCode::BadRequest,
        ErrorCode::TooLarge,
        ErrorCode::UnsupportedVersion,
        ErrorCode::Unavailable,
        ErrorCode::Busy,
        ErrorCode::Internal,
    ] {
        let reply = ErrorReply::new(code, "the first build is running");
        assert_eq!(ErrorReply::decode(0, &reply.encode()).unwrap(), reply);
    }
    let version = ErrorReply::new(ErrorCode::UnsupportedVersion, "");
    assert_eq!(version.versions, Some((VERSION, VERSION)));
    // A long message is cut at a character boundary.
    let long = ErrorReply::new(ErrorCode::Internal, "é".repeat(2_000));
    let decoded = ErrorReply::decode(0, &long.encode()).unwrap();
    assert!(decoded.message.len() <= 1 << 10 && decoded.message.chars().all(|c| c == 'é'));
    assert_eq!(decode_status(0, b"{\"ok\":1}").unwrap(), "{\"ok\":1}");
    assert!(decode_status(0, &[0xff]).is_err());
    assert!(decode_status(1, b"{}").is_err());
}

#[test]
fn every_limit_holds_at_its_edge_and_fails_one_past() {
    let at = |cap, terms: usize, extensions: usize, term_bytes: usize| Search {
        wait_current: false,
        order: Order::Name,
        kind: Kind::Extensions((0..extensions).map(|i| format!("e{i}")).collect()),
        cap,
        terms: (0..terms)
            .map(|i| Term {
                role: Role::Name,
                text: if i == 0 {
                    "a".repeat(term_bytes)
                } else {
                    "t".into()
                },
            })
            .collect(),
        size: None,
    };
    let ok = |s: Search| {
        let (flags, payload) = s.encode().unwrap();
        assert_eq!(Search::decode(flags, &payload).unwrap(), s);
    };
    ok(at(MAX_CAP, 1, 1, 1));
    ok(at(1, MAX_TERMS, 1, 1));
    ok(at(1, 1, MAX_EXTENSIONS, 1));
    ok(at(1, 1, 1, MAX_TERM_BYTES));
    assert!(at(MAX_CAP + 1, 1, 1, 1).encode().is_err());
    assert!(at(1, MAX_TERMS + 1, 1, 1).encode().is_err());
    assert!(at(1, 1, MAX_EXTENSIONS + 1, 1).encode().is_err());
    assert!(at(1, 1, 1, MAX_TERM_BYTES + 1).encode().is_err());
    // Past the request size: four terms of 1 KiB with their fixed parts.
    let big = Search {
        terms: (0..4)
            .map(|_| Term {
                role: Role::Path,
                text: "p".repeat(MAX_TERM_BYTES),
            })
            .collect(),
        ..at(1, 0, 0, 0)
    };
    assert!(big.encode().is_err());

    // The decoder holds the same limits when a client skips `encode`'s checks.
    let (flags, mut payload) = at(MAX_CAP, 1, 1, 1).encode().unwrap();
    payload[2..6].copy_from_slice(&(MAX_CAP + 1).to_le_bytes());
    assert!(Search::decode(flags, &payload).unwrap_err().contains("cap"));

    // A frame at the request limit is read; one byte over is refused without reading the payload.
    let mut stream = Vec::new();
    write_frame(
        &mut stream,
        kind::SEARCH,
        0,
        &vec![0; MAX_REQUEST_BYTES as usize],
    )
    .unwrap();
    assert!(read_frame(&mut Cursor::new(&stream), MAX_REQUEST_BYTES).is_ok());
    let header = Header::new(kind::SEARCH, 0, MAX_REQUEST_BYTES + 1).to_bytes();
    assert!(matches!(
        read_frame(&mut Cursor::new(&header), MAX_REQUEST_BYTES),
        Err(FrameError::TooLarge(_))
    ));
    // A reply's limit depends on its kind.
    let status = Header::new(kind::STATUS_REPLY, 0, MAX_STATUS_BYTES + 1).to_bytes();
    assert!(matches!(
        read_frame_with(&mut Cursor::new(&status), reply_limit),
        Err(FrameError::TooLarge(_))
    ));
    let unknown = Header::new(77, 0, 0).to_bytes();
    assert!(matches!(
        read_frame_with(&mut Cursor::new(&unknown), reply_limit),
        Err(FrameError::UnknownKind(_))
    ));
}

#[test]
fn malformed_frames_and_payloads_are_rejected() {
    // Frames.
    let mut bad_magic = Header::new(kind::STATUS, 0, 0).to_bytes();
    bad_magic[0] = b'X';
    assert!(matches!(
        read_frame(&mut Cursor::new(&bad_magic), MAX_REQUEST_BYTES),
        Err(FrameError::BadMagic)
    ));
    let mut other_version = Header::new(kind::STATUS, 0, 9_999_999).to_bytes();
    other_version[4] = 2;
    assert!(matches!(
        read_frame(&mut Cursor::new(&other_version), MAX_REQUEST_BYTES),
        Err(FrameError::Version(h)) if h.version == 2
    ));
    let header = Header::new(kind::STATUS, 0, 0).to_bytes();
    assert!(matches!(
        read_frame(&mut Cursor::new(&header[..7]), MAX_REQUEST_BYTES),
        Err(FrameError::Truncated)
    ));
    let mut short = Header::new(kind::SEARCH, 0, 10).to_bytes().to_vec();
    short.extend_from_slice(&[0; 4]);
    assert!(matches!(
        read_frame(&mut Cursor::new(&short), MAX_REQUEST_BYTES),
        Err(FrameError::Truncated)
    ));

    // Search payloads.
    let (flags, good) = search().encode().unwrap();
    let expect_bad = |flags: u8, payload: &[u8], what: &str| {
        let error = Search::decode(flags, payload).unwrap_err();
        assert!(error.contains(what), "{what}: {error}");
    };
    expect_bad(flags | 0x80, &good, "flags");
    expect_bad(flags, &[&good[..], &[0]].concat(), "left over");
    expect_bad(flags, &good[..good.len() - 1], "ends inside");
    let mut order = good.clone();
    order[0] = 9;
    expect_bad(flags, &order, "order");
    let mut kind = good.clone();
    kind[1] = 9;
    expect_bad(flags, &kind, "kind");
    let mut role = good.clone();
    // The first term's role: after order, kind, cap, the extension count, and two 3-byte extensions.
    let first_term = 2 + 4 + 1 + 2 * 4 + 1;
    role[first_term] = 9;
    expect_bad(flags, &role, "role");
    let mut utf8 = good.clone();
    utf8[first_term + 3] = 0xff;
    expect_bad(flags, &utf8, "UTF-8");
    let mut nul = good.clone();
    nul[first_term + 3] = 0;
    expect_bad(flags, &nul, "NUL");
    let mut stray = good.clone();
    stray[1] = 0;
    expect_bad(flags, &stray, "extensions without");

    // Results payloads.
    let frame = results_frame(2, 2);
    let (header, payload) = split(&frame);
    let rows_bad = |payload: &[u8], what: &str| {
        let error = Results::decode(header.flags, payload).unwrap_err();
        assert!(error.contains(what), "{what}: {error}");
    };
    rows_bad(&[payload, &[1]].concat(), "left over");
    let mut count = payload.to_vec();
    count[13..17].copy_from_slice(&u32::MAX.to_le_bytes());
    rows_bad(&count, "can't fit");
    let mut name = payload.to_vec();
    // The first row's name length, past its path; then one that splits the "é".
    name[17 + 13..17 + 15].copy_from_slice(&u16::MAX.to_le_bytes());
    rows_bad(&name, "name");
    let mut split_char = payload.to_vec();
    let first_name = "Résumé 0.pdf".len() as u16;
    split_char[17 + 13..17 + 15].copy_from_slice(&(first_name - 2).to_le_bytes());
    rows_bad(&split_char, "name");
    let mut total = payload.to_vec();
    total[5..13].copy_from_slice(&1u64.to_le_bytes());
    rows_bad(&total, "below");
    let mut state = payload.to_vec();
    state[0] = 7;
    rows_bad(&state, "state");
    assert!(Results::decode(0x80, payload).is_err());
    assert!(ErrorReply::decode(0, &[99, 0]).is_err());
    assert!(ErrorReply::decode(0, &[3, 0, 1]).is_err());
}

/// A small deterministic generator (xorshift), so a failure reproduces.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Rounds of the fuzz pass, as `persist/tests.rs` runs over a saved index.
const FUZZ_ROUNDS: usize = 5_000;

#[test]
fn damaged_frames_never_panic_or_allocate_past_the_caps() {
    let (flags, search) = search().encode().unwrap();
    let mut request = Vec::new();
    write_frame(&mut request, kind::SEARCH, flags, &search).unwrap();
    let results = results_frame(40, 41);
    let error = {
        let mut f = Vec::new();
        let e = ErrorReply::new(ErrorCode::UnsupportedVersion, "nope");
        write_frame(&mut f, kind::ERROR, 0, &e.encode()).unwrap();
        f
    };
    let frames = [request, results, error];
    let mut rng = Rng(0x5C1D_1DE5);
    let (mut decoded, mut rejected) = (0, 0);
    for round in 0..FUZZ_ROUNDS {
        let mut bytes = frames[round % frames.len()].clone();
        if round % 4 == 3 {
            bytes.truncate(rng.below(bytes.len()));
        } else {
            for _ in 0..1 + rng.below(4) {
                let at = rng.below(bytes.len());
                bytes[at] ^= 1 << rng.below(8);
            }
        }
        let Ok((header, payload)) = read_frame_with(&mut Cursor::new(&bytes), reply_limit)
            .or_else(|_| read_frame(&mut Cursor::new(&bytes), MAX_REQUEST_BYTES))
        else {
            rejected += 1;
            continue;
        };
        assert!(payload.len() <= MAX_REPLY_BYTES as usize);
        let ok = match header.kind {
            kind::SEARCH => Search::decode(header.flags, &payload).is_ok(),
            kind::RESULTS => match Results::decode(header.flags, &payload) {
                Ok(r) => {
                    // Rows can't outnumber what the payload holds.
                    assert!(r.rows.len() <= payload.len() / message::ROW_FIXED);
                    true
                }
                Err(_) => false,
            },
            kind::ERROR => ErrorReply::decode(header.flags, &payload).is_ok(),
            _ => false,
        };
        if ok {
            decoded += 1;
        } else {
            rejected += 1;
        }
    }
    assert!(
        decoded > 0 && rejected > 0,
        "{decoded} decoded, {rejected} rejected"
    );
}

#[cfg(windows)]
#[test]
fn only_system_and_administrators_are_trusted_pipe_owners() {
    use crate::is_trusted_owner;
    assert!(is_trusted_owner("S-1-5-18"));
    assert!(is_trusted_owner("S-1-5-32-544"));
    // A standard user, LocalService, NetworkService, and Users.
    assert!(!is_trusted_owner(
        "S-1-5-21-1004336348-1177238915-682003330-1001"
    ));
    assert!(!is_trusted_owner("S-1-5-19"));
    assert!(!is_trusted_owner("S-1-5-20"));
    assert!(!is_trusted_owner("S-1-5-32-545"));
    assert!(!is_trusted_owner(""));
}
