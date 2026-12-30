#!/usr/bin/env python3
"""Check the agent docs: AGENTS.md size, no dated stamps, and working relative links.

Run from anywhere: python scripts/check-docs.py
Exit 0 means every check passed, 1 means a check failed, and 2 means the scan itself failed.

Checks, and why:
- Each AGENTS.md is at most 200 lines: Claude Code's guidance for always-loaded files is under 200 lines, and longer
  files are followed less.
- The AGENTS.md files an agent loads together (the root one, then each one down to a working folder) total at most
  24 KiB: some agents stop loading them at 32 KiB, and the rest is silently lost.
- No AGENTS.md holds a YYYY-MM-DD date: dates mark status or who-said-what, which belong in docs/ (decisions.md,
  validation.md), not in rules.
- Every relative Markdown link in an AGENTS.md or a docs/ file resolves, including its #heading anchor when the
  target is a Markdown file.
- In a prior-art ledger (LEDGER_DIR), each entry's heading carries its current status: an entry with a
  "- Fixed in" line can't still say "gap" in its heading, and a heading that says "fixed" needs a "- Fixed in" line.
  Headings that kept "(gap)" after the fix landed made agents report fixed work as open.
"""

import argparse
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[1]
MAX_AGENTS_LINES = 200
MAX_LOADED_BYTES = 24 * 1024
DATE = re.compile(r"\b\d{4}-\d{2}-\d{2}\b")
# [text](target) and ![alt](target); the target ends at whitespace (a title may follow) or the closing parenthesis.
LINK = re.compile(r"!?\[[^\]]*\]\(\s*<?([^)\s>]+)>?(?:\s+\"[^\"]*\")?\s*\)")
# [text](<target with spaces>), the angle-bracket form, which may hold spaces.
ANGLE_LINK = re.compile(r"!?\[[^\]]*\]\(\s*<([^>]+)>")
# A reference definition, `[label]: target`, used by `[text][label]` links.
REFERENCE = re.compile(r"^\s{0,3}\[[^\]]+\]:\s*<?([^>\s]+)>?")
INLINE_CODE = re.compile(r"`+[^`]*`+")
LEDGER_DIR = PurePosixPath("docs/prior-art")
LEDGER_ENTRY = "### "
FIXED_LINE = re.compile(r"^- Fixed in\b")
# The status sits in the heading's parentheses, before ", severity": "(gap)", "(fixed)", "(partly fixed)", "(handled)".
HEADING_STATUS = re.compile(r"\(([^()]*)\)(?=,\s*severity|\s*$)")
EXTERNAL = re.compile(r"^[a-zA-Z][a-zA-Z0-9+.-]*:")  # http:, https:, mailto:, file:, and other schemes
HEADING = re.compile(r"^#{1,6}\s+(.*?)\s*#*\s*$")


def listed_files():
    """Tracked and new (not ignored) files, so build output and scratch folders are skipped."""
    result = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=ROOT, check=True, stdout=subprocess.PIPE,
    )
    paths = {PurePosixPath(p.decode("utf-8")) for p in result.stdout.split(b"\0") if p}
    return sorted(p for p in paths if (ROOT / p).is_file())


def prose_lines(text, keep_code=False):
    """Yields (line number, line) outside fenced code blocks, with inline code removed unless `keep_code`."""
    fenced = False
    for number, line in enumerate(text.splitlines(), 1):
        if line.lstrip().startswith(("```", "~~~")):
            fenced = not fenced
            continue
        if not fenced:
            yield number, line if keep_code else INLINE_CODE.sub("", line)


def slug(heading):
    """GitHub's anchor for a heading: lowercase, punctuation dropped, spaces to hyphens."""
    text = INLINE_CODE.sub(lambda m: m[0].strip("`"), heading).strip().lower()
    text = re.sub(r"[^\w\- ]", "", text)
    return text.replace(" ", "-")


_anchors_by_file = {}


def anchors(path):
    """The heading anchors of a Markdown file, numbered for repeats the way GitHub does."""
    cache = _anchors_by_file
    if path not in cache:
        found, seen = set(), {}
        # Headings keep their inline code: GitHub's anchor includes the code's text.
        for _, line in prose_lines(path.read_text(encoding="utf-8"), keep_code=True):
            match = HEADING.match(line)
            if match:
                base = slug(match[1])
                count = seen.get(base, 0)
                seen[base] = count + 1
                found.add(base if count == 0 else f"{base}-{count}")
        cache[path] = found
    return cache[path]


def check_links(relative, text, problems):
    source = ROOT / relative
    for number, line in prose_lines(text):
        targets = [m[1] for m in LINK.finditer(line)] + [m[1] for m in ANGLE_LINK.finditer(line)]
        targets += [m[1] for m in REFERENCE.finditer(line)]
        for target in targets:
            if EXTERNAL.match(target):
                continue
            file_part, _, anchor = target.partition("#")
            resolved = (source.parent / unquote(file_part)).resolve() if file_part else source
            where = f"{relative}:{number}: link `{target}`"
            if not resolved.is_relative_to(ROOT):
                # A link out of the repo (Banners' test map points into the archived C# checkout) can't be
                # checked on a machine without that checkout, so only links inside the repo are checked.
                continue
            if not resolved.exists():
                problems.append(f"{where} points to a missing file.")
            elif anchor and resolved.suffix.lower() == ".md" and resolved.is_file():
                if unquote(anchor).lower() not in anchors(resolved):
                    problems.append(f"{where} names a heading `#{anchor}` that isn't in {resolved.name}.")


def check_ledger(relative, text, problems):
    entries = []  # [line number, heading, has a "- Fixed in" line]
    for number, line in enumerate(text.splitlines(), 1):
        if line.startswith(LEDGER_ENTRY):
            entries.append([number, line, False])
        elif line.startswith("## "):
            entries.append([number, "", False])  # a section heading ends the entry above it
        elif entries and FIXED_LINE.match(line):
            entries[-1][2] = True
    for number, heading, fixed in entries:
        match = HEADING_STATUS.search(heading)
        status = match.group(1).lower() if match else ""
        if fixed and "gap" in status:
            problems.append(
                f"{relative}:{number}: the entry has a \"- Fixed in\" line but its heading still says ({match.group(1)}); "
                "change it to (fixed), or (partly fixed) when part of the gap remains."
            )
        elif "fixed" in status and "no fix" not in status and not fixed:
            problems.append(f"{relative}:{number}: the heading says ({match.group(1)}) but the entry has no \"- Fixed in\" line.")


def check_agents(agents, sizes, problems):
    for relative in agents:
        text = (ROOT / relative).read_text(encoding="utf-8")
        lines = len(text.splitlines())
        if lines > MAX_AGENTS_LINES:
            problems.append(
                f"{relative} has {lines} lines; keep it to {MAX_AGENTS_LINES} by moving behavior and design into "
                "the app's docs/ with a trigger line here."
            )
        for number, line in enumerate(text.splitlines(), 1):
            for date in DATE.findall(line):
                problems.append(
                    f"{relative}:{number}: dated stamp {date}; record the decision in docs/decisions.md or the check "
                    "in docs/validation.md, and keep only the rule here."
                )
        # An agent joins every AGENTS.md from the root down to the working folder.
        chain = [a for a in agents if a.parent == PurePosixPath(".") or a.parent in (relative.parent, *relative.parents)]
        total = sum(sizes[a] for a in chain)
        if total > MAX_LOADED_BYTES:
            names = " + ".join(str(a) for a in chain)
            problems.append(
                f"{names} total {total:,} bytes, over {MAX_LOADED_BYTES:,} (agents load them together, and some stop at "
                "32 KiB); move material from the larger file into docs/."
            )


def main():
    argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter).parse_args()
    files = listed_files()
    agents = [p for p in files if p.name == "AGENTS.md"]
    docs = [p for p in files if p.suffix.lower() == ".md" and "docs" in p.parts[:-1]]
    # Count LF bytes: a CRLF checkout (autocrlf on Windows) would otherwise add a byte per line and trip the cap.
    sizes = {a: len((ROOT / a).read_bytes().replace(b"\r\n", b"\n")) for a in agents}
    problems = []
    check_agents(agents, sizes, problems)
    for relative in [*agents, *docs]:
        check_links(relative, (ROOT / relative).read_text(encoding="utf-8"), problems)
    for relative in docs:
        if relative.parent == LEDGER_DIR and relative.name != "README.md":
            check_ledger(relative, (ROOT / relative).read_text(encoding="utf-8"), problems)
    for problem in problems:
        print(problem)
    print(
        f"Checked {len(agents)} AGENTS.md and {len(docs)} docs files: {len(problems)} problems.",
        file=sys.stderr,
    )
    return 1 if problems else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, UnicodeError, subprocess.CalledProcessError) as error:
        print(f"Couldn't check the docs: {error}", file=sys.stderr)
        sys.exit(2)
