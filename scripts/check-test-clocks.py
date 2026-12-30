#!/usr/bin/env python3
"""Flag test waits bounded by how fast the machine is.

Run from anywhere: python scripts/check-test-clocks.py [--root <checkout>]
Exit 0 means no site was found, 1 means sites were found (each printed as file:line), and 2 means the scan failed.

The rule (docs/testing.md, intro): a positive wait in a test exists only to end a hang, so every one uses the
crate's one long bound, `UNHURRIED` (60 s); a test that means "this is fast" counts work instead of reading the
clock. Gates run several at a time on one loaded PC, where 100 ms to 10 s bounds sized for an idle machine failed.

In test code (a `tests.rs`, anything under a `tests/` folder, or below a `#[cfg(test)]` line) it flags
- `elapsed()` compared with `<` or `<=`, and
- `recv_timeout(...)` followed by `.unwrap()` or `.expect(`, and
- a bound written as a literal `Duration::from_*(..)` in a deadline (`Instant::now() + ...`), `wait_for(...)`, or
  `recv_timeout(...)`, unless the call is followed by `.is_err()` (a wait that must time out),
unless the statement names `UNHURRIED` or carries `// clock: <reason>` (a test of a deadline itself, a wait that
must time out, a fixed-length run, or a far deadline that isn't a wait), on its own lines or in a comment line right
above. Lower bounds (`elapsed() >=`) are not in the class. A bound held in a named constant whose result is bound to
a name and checked later is out of its reach: give those `UNHURRIED` by hand.
"""

import argparse
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys

RULE = "a positive test wait must use UNHURRIED (or count work, or say `// clock: <reason>`)"
TEST_CFG = re.compile(r"^\s*#\[cfg\((?:all\()?test\b")
ELAPSED_BELOW = re.compile(r"\.elapsed\(\)\s*<(?!<)")
RECV = re.compile(r"\brecv_timeout\(")
POSITIVE = re.compile(r"\s*\.(?:unwrap\(\)|expect\()")
EXEMPT = re.compile(r"UNHURRIED|// clock: \S")
LITERAL_DEADLINE = re.compile(r"Instant::now\(\)\s*\+\s*(?:std::time::)?Duration::from_\w+\(")
LITERAL_CALL = re.compile(r"\b(?:wait_for|recv_timeout)\((?=\s*(?:std::time::)?Duration::from_\w+\()")
MUST_TIME_OUT = re.compile(r"\s*\.is_err\(\)")


def rust_files(root):
    """Tracked and new (not ignored) .rs files, so build output is skipped."""
    out = subprocess.run(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", "*.rs"],
                         cwd=root, check=True, stdout=subprocess.PIPE).stdout
    return sorted({PurePosixPath(p.decode("utf-8")) for p in out.split(b"\0") if p})


def closing_paren(text, open_at):
    """The index just past the parenthesis that closes the one at `open_at`, or None."""
    depth = 0
    for i in range(open_at, len(text)):
        depth += {"(": 1, ")": -1}.get(text[i], 0)
        if depth == 0:
            return i + 1
    return None


def sites(path, text):
    """Line numbers of flagged waits in one file."""
    lines = text.splitlines()
    whole_file = path.name == "tests.rs" or "tests" in path.parts[:-1]
    test_from = 0 if whole_file else next((n for n, l in enumerate(lines) if TEST_CFG.match(l)), len(lines))
    starts = [0]
    for line in lines:
        starts.append(starts[-1] + len(line) + 1)
    line_of = lambda at: next(n for n in range(len(lines)) if starts[n + 1] > at)
    found = set()
    for m in ELAPSED_BELOW.finditer(text):
        found.add((line_of(m.start()), line_of(m.start())))
    for m in RECV.finditer(text):
        end = closing_paren(text, m.end() - 1)
        tail = POSITIVE.match(text, end) if end else None
        if tail:
            found.add((line_of(m.start()), line_of(tail.end())))
    for m in LITERAL_DEADLINE.finditer(text):
        found.add((line_of(m.start()), line_of(m.start())))
    for m in LITERAL_CALL.finditer(text):
        end = closing_paren(text, m.end() - 1)
        if end and not MUST_TIME_OUT.match(text, end):
            found.add((line_of(m.start()), line_of(end)))
    flagged = set()
    for first, last in found:
        above = first - 1 if first > 0 and lines[first - 1].lstrip().startswith("//") else first
        statement = "\n".join(lines[above:last + 1])
        if first >= test_from and not lines[first].lstrip().startswith("//") and not EXEMPT.search(statement):
            flagged.add(first + 1)
    return sorted(flagged)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1], help="checkout to scan")
    root = parser.parse_args().root
    try:
        found = [(p, n) for p in rust_files(root) for n in sites(p, (root / p).read_text(encoding="utf-8"))]
    except (OSError, UnicodeDecodeError, subprocess.CalledProcessError) as error:
        print(f"check-test-clocks: scan failed: {error}", file=sys.stderr)
        return 2
    for path, number in found:
        print(f"{path}:{number}: {RULE}")
    print(f"check-test-clocks: {len(found)} site(s)")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
