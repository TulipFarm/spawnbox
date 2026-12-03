#!/usr/bin/env python3
import argparse
import io
import json
import re
import subprocess
import sys
import tokenize
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_RATCHET = REPO_ROOT / "scripts" / "comment-ratchet.json"

SOURCE_EXTENSIONS = {".rs", ".sh", ".py", ".ts", ".js", ".mjs"}
IGNORED_PARTS = {
    ".git",
    "target",
    "node_modules",
    "dist",
    ".venv",
    "__pycache__",
    ".agents",
    ".claude",
    ".codex",
}

RUST_DIRECTIVE_RE = re.compile(r"^//\s*SAFETY:\s+\S")
PY_DIRECTIVE_RE = re.compile(
    r"^#\s*(?:noqa\b|type:\s*ignore\b|pyright:|pragma:|fmt:|ruff:|pylint:|mypy:)",
    re.IGNORECASE,
)
SH_DIRECTIVE_RE = re.compile(r"^#\s*shellcheck\b")
TS_DIRECTIVE_RE = re.compile(
    r"^(?://\s*(?:@ts-expect-error\b|@ts-ignore\b|@ts-nocheck\b|oxlint-disable\b|eslint-disable\b|biome-ignore\b)|///\s*<reference\b|/\*\s*(?:oxlint-disable\b|eslint-disable\b|v8\s+ignore\b|istanbul\s+ignore\b))",
    re.IGNORECASE,
)


def is_ignored(rel_path: str) -> bool:
    return any(part in IGNORED_PARTS for part in Path(rel_path).parts)


def scan_rust(text: str) -> list[tuple[int, str]]:
    comments: list[tuple[int, str]] = []
    i = 0
    n = len(text)
    line = 1

    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        prev = text[i - 1] if i > 0 else ""
        prev_ident = prev.isalnum() or prev == "_"

        if not prev_ident and (ch == "r" or (ch in ("b", "c") and nxt == "r")):
            j = i + (2 if ch in ("b", "c") else 1)
            hashes = 0
            while j < n and text[j] == "#":
                hashes += 1
                j += 1
            if j < n and text[j] == '"':
                j += 1
                closing = '"' + "#" * hashes
                end = text.find(closing, j)
                stop = n if end == -1 else end + len(closing)
                line += text[i:stop].count("\n")
                i = stop
                continue

        if not prev_ident and ch in ("b", "c") and nxt == '"':
            j = i + 2
            while j < n:
                if text[j] == "\\":
                    if j + 1 < n and text[j + 1] == "\n":
                        line += 1
                    j += 2
                    continue
                if text[j] == "\n":
                    line += 1
                if text[j] == '"':
                    j += 1
                    break
                j += 1
            i = j
            continue

        if ch == '"':
            j = i + 1
            while j < n:
                if text[j] == "\\":
                    if j + 1 < n and text[j + 1] == "\n":
                        line += 1
                    j += 2
                    continue
                if text[j] == "\n":
                    line += 1
                if text[j] == '"':
                    j += 1
                    break
                j += 1
            i = j
            continue

        if (not prev_ident and ch == "b" and nxt == "'") or ch == "'":
            q = i + 1 if ch == "b" else i
            if q + 2 < n:
                if text[q + 1] == "\\":
                    j = q + 2
                    while j < n and j < q + 12 and text[j] not in ("'", "\n"):
                        j += 1
                    if j < n and text[j] == "'":
                        i = j + 1
                        continue
                elif text[q + 1] not in ("'", "\n") and text[q + 2] == "'":
                    i = q + 3
                    continue

        if ch == "/" and nxt == "/":
            start = i
            start_line = line
            i += 2
            while i < n and text[i] != "\n":
                i += 1
            comment = text[start:i]
            if not RUST_DIRECTIVE_RE.match(comment):
                comments.append((start_line, comment))
            continue

        if ch == "/" and nxt == "*":
            start = i
            start_line = line
            depth = 1
            i += 2
            while i < n and depth > 0:
                if text[i] == "\n":
                    line += 1
                    i += 1
                elif text[i] == "/" and i + 1 < n and text[i + 1] == "*":
                    depth += 1
                    i += 2
                elif text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            comments.append((start_line, text[start:i]))
            continue

        if ch == "\n":
            line += 1
        i += 1

    return comments


def scan_python(text: str) -> list[tuple[int, str]]:
    comments: list[tuple[int, str]] = []
    for tok in tokenize.generate_tokens(io.StringIO(text).readline):
        if tok.type != tokenize.COMMENT:
            continue
        ln = tok.start[0]
        s = tok.string
        if ln == 1 and s.startswith("#!"):
            continue
        if PY_DIRECTIVE_RE.match(s):
            continue
        comments.append((ln, s))
    return comments


def scan_shell(text: str) -> list[tuple[int, str]]:
    comments: list[tuple[int, str]] = []
    heredoc_end: str | None = None
    heredoc_strip = False

    for idx, ln in enumerate(text.splitlines(), 1):
        if heredoc_end is not None:
            candidate = ln.lstrip("\t") if heredoc_strip else ln
            if candidate == heredoc_end:
                heredoc_end = None
            continue

        in_sq = False
        in_dq = False
        comment_at: int | None = None
        heredoc_pos: int | None = None
        i = 0
        while i < len(ln):
            c = ln[i]
            if c == "\\" and not in_sq:
                i += 2
                continue
            if c == "'" and not in_dq:
                in_sq = not in_sq
            elif c == '"' and not in_sq:
                in_dq = not in_dq
            elif c == "#" and not in_sq and not in_dq:
                if i == 0 or ln[i - 1] in " \t;|(&":
                    comment_at = i
                    break
            elif (
                heredoc_pos is None
                and not in_sq
                and not in_dq
                and c == "<"
                and i + 1 < len(ln)
                and ln[i + 1] == "<"
                and (i + 2 >= len(ln) or ln[i + 2] != "<")
            ):
                heredoc_pos = i
            i += 1

        code_part = ln[:comment_at] if comment_at is not None else ln
        if comment_at is not None:
            s = ln[comment_at:]
            if not (idx == 1 and comment_at == 0 and s.startswith("#!")):
                if not SH_DIRECTIVE_RE.match(s):
                    comments.append((idx, s))

        if heredoc_pos is not None:
            m = re.match(
                r"<<(-?)\s*(?:\\?['\"]?)([A-Za-z_][A-Za-z0-9_]*)(?:['\"]?)",
                code_part[heredoc_pos:],
            )
            if m:
                heredoc_strip = m.group(1) == "-"
                heredoc_end = m.group(2)

    return comments


def scan_ts_js(text: str) -> list[tuple[int, str]]:
    comments: list[tuple[int, str]] = []
    i = 0
    n = len(text)
    line = 1

    if text.startswith("#!"):
        nl = text.find("\n")
        if nl == -1:
            return comments
        i = nl + 1
        line = 2

    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""

        if ch in ('"', "'"):
            q = ch
            i += 1
            while i < n:
                if text[i] == "\\":
                    if i + 1 < n and text[i + 1] == "\n":
                        line += 1
                    i += 2
                    continue
                if text[i] == "\n":
                    line += 1
                if text[i] == q:
                    i += 1
                    break
                i += 1
            continue

        if ch == "`":
            i += 1
            while i < n:
                if text[i] == "\\":
                    if i + 1 < n and text[i + 1] == "\n":
                        line += 1
                    i += 2
                    continue
                if text[i] == "\n":
                    line += 1
                if text[i] == "`":
                    i += 1
                    break
                i += 1
            continue

        if ch == "/" and nxt == "/":
            start = i
            start_line = line
            i += 2
            while i < n and text[i] != "\n":
                i += 1
            comment = text[start:i]
            if not TS_DIRECTIVE_RE.match(comment):
                comments.append((start_line, comment))
            continue

        if ch == "/" and nxt == "*":
            start = i
            start_line = line
            i += 2
            while i < n:
                if text[i] == "\n":
                    line += 1
                if text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    i += 2
                    break
                i += 1
            comment = text[start:i]
            if not TS_DIRECTIVE_RE.match(comment):
                comments.append((start_line, comment))
            continue

        if ch == "/" and nxt not in ("/", "*"):
            prev_idx = i - 1
            while prev_idx >= 0 and text[prev_idx] in " \t\r\n":
                prev_idx -= 1
            prev_ch = text[prev_idx] if prev_idx >= 0 else ""
            if prev_ch in ("", "=", "(", ",", ":", "[", "!", "&", "|", "?", "{", "}", ";"):
                j = i + 1
                in_class = False
                closed = False
                while j < n and text[j] != "\n":
                    if text[j] == "\\":
                        j += 2
                        continue
                    if text[j] == "[":
                        in_class = True
                    elif text[j] == "]":
                        in_class = False
                    elif text[j] == "/" and not in_class:
                        j += 1
                        while j < n and text[j].isalpha():
                            j += 1
                        closed = True
                        break
                    j += 1
                if closed:
                    i = j
                    continue

        if ch == "\n":
            line += 1
        i += 1

    return comments


def count_file_comments(path: Path) -> list[tuple[int, str]]:
    text = path.read_text(encoding="utf-8")
    ext = path.suffix
    if ext == ".rs":
        return scan_rust(text)
    if ext == ".py":
        return scan_python(text)
    if ext == ".sh":
        return scan_shell(text)
    return scan_ts_js(text)


def list_tracked_files(root: Path) -> list[str]:
    out = subprocess.check_output(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard"],
        cwd=root,
        text=True,
    )
    files: list[str] = []
    for rel in sorted(set(out.splitlines())):
        if not rel or is_ignored(rel):
            continue
        p = root / rel
        if p.suffix in SOURCE_EXTENSIONS and p.is_file():
            files.append(rel)
    return files


def scan_repo(root: Path) -> dict[str, int]:
    counts: dict[str, int] = {}
    for rel in list_tracked_files(root):
        found = count_file_comments(root / rel)
        if found:
            counts[rel] = len(found)
    return counts


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description="Enforce the no-comments ratchet across repo source files."
    )
    parser.add_argument("--update", action="store_true")
    parser.add_argument("--init", action="store_true")
    args = parser.parse_args(argv)

    counts = scan_repo(REPO_ROOT)

    if args.update:
        existing: dict[str, int] = {}
        if DEFAULT_RATCHET.exists():
            existing = json.loads(DEFAULT_RATCHET.read_text(encoding="utf-8"))
        if not args.init:
            for file, count in counts.items():
                prev = existing.get(file, 0)
                if count > prev:
                    print(
                        f"Cannot ratchet up {file} from {prev} to {count}. "
                        "Remove new comments instead of raising the baseline.",
                        file=sys.stderr,
                    )
                    return 1
        DEFAULT_RATCHET.write_text(
            json.dumps(counts, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )
        print(f"Updated scripts/comment-ratchet.json ({len(counts)} files).")
        return 0

    ratchet: dict[str, int] = json.loads(DEFAULT_RATCHET.read_text(encoding="utf-8"))
    problems: list[str] = []
    for file in sorted(set(counts) | set(ratchet)):
        actual = counts.get(file, 0)
        has_entry = file in ratchet
        allowed = ratchet.get(file, 0)
        if actual > allowed:
            problems.append(
                f"{file}: found {actual} comment(s), ratchet allows {allowed}. "
                "Remove comments or record decisions in docs/adr/."
            )
        elif has_entry and actual < allowed:
            problems.append(
                f"{file}: ratchet allows {allowed} comment(s), but only {actual} remain. "
                "Run `python3 scripts/check-comments.py --update` to ratchet down."
            )

    if problems:
        print("Comment ratchet check failed:", file=sys.stderr)
        for problem in problems:
            print(f"  {problem}", file=sys.stderr)
        return 1

    print(f"Comment ratchet passed ({len(counts)} files remaining).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
