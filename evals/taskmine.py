#!/usr/bin/env python3
"""Mine engineering tasks from a repository's own history (the task-level retrieval eval).

Every kept commit C becomes one task: the commit subject is the query an engineer (or an
agent) would have asked before the change, and the code C changed is the answer — measured
in C's PARENT revision, which is the revision the question is asked against. The output
carries pre-image byte ranges per file; `cargo xtask taskeval` maps them to the innermost
enclosing definitions of the parent's index, so labels are exact and revision-faithful
(no "the symbol still exists at HEAD" bias).

Filters (deliberately conservative, printed in the header line of the output):
  * non-merge, one parent;
  * 1..MAX_FILES modified source files that already existed in the parent (pure
    additions answer no "where" question);
  * subject of >= 4 words, not a merge/revert/release/format/knowledge-bookkeeping line;
  * at most MAX_CHANGED changed pre-image lines (large refactors are not localisation).

Each task is classified for reporting: `ident` when the subject names an identifier that
occurs verbatim in a changed definition's name (an agent quoting a symbol), else `prose`.
That classification happens in taskeval, where the definitions are known.

Usage: taskmine.py REPO [--rev-range main~400..main] [--max N] [--out tasks.jsonl]
"""
import argparse
import json
import re
import subprocess
import sys

CODE_EXT = {
    ".rs", ".py", ".ts", ".tsx", ".js", ".cjs", ".mjs", ".jsx", ".go", ".c", ".cc", ".cpp",
    ".cxx", ".h", ".hpp", ".hh", ".java", ".kt", ".swift", ".rb", ".cs", ".scala", ".php",
    ".lua", ".zig", ".html",
}
SKIP_SUBJECT = re.compile(
    r"^(merge|revert|release|bump|fmt|format|rustfmt|chore|wip|knowledge|working folder|"
    r"docs?:|readme|changelog|status|roadmap)\b",
    re.I,
)
MAX_FILES = 6
MAX_CHANGED = 400
HUNK = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+\d+(?:,\d+)? @@")


def git(repo, *args, binary=False):
    out = subprocess.run(["git", "-C", repo, *args], check=True, capture_output=True)
    return out.stdout if binary else out.stdout.decode("utf-8", "replace")


def ext_of(path):
    dot = path.rfind(".")
    return path[dot:].lower() if dot > path.rfind("/") else ""


def line_offsets(blob):
    """Byte offset of each line start (0-based line index), plus the end sentinel."""
    offs = [0]
    for i, b in enumerate(blob):
        if b == 0x0A:
            offs.append(i + 1)
    if offs[-1] != len(blob):
        offs.append(len(blob))
    return offs


def pre_image_ranges(repo, parent, commit, path):
    """Changed pre-image line ranges of one file as byte ranges in the parent's blob.
    A pure insertion (old count 0) becomes a zero-width point at the following line, so
    the enclosing definition still receives the credit."""
    diff = git(repo, "diff", "-U0", "--no-color", "--no-ext-diff", parent, commit, "--", path)
    blob = git(repo, "show", f"{parent}:{path}", binary=True)
    offs = line_offsets(blob)
    ranges, changed = [], 0
    for line in diff.splitlines():
        m = HUNK.match(line)
        if not m:
            continue
        start, count = int(m.group(1)), int(m.group(2) or "1")
        if count == 0:
            # Insertion after line `start` (1-based): point at the next line's start.
            at = offs[min(start, len(offs) - 1)]
            ranges.append([at, at])
        else:
            lo = offs[min(start - 1, len(offs) - 1)]
            hi = offs[min(start - 1 + count, len(offs) - 1)]
            ranges.append([lo, hi])
            changed += count
    return ranges, changed


def mine(repo, rev_range, limit):
    log = git(repo, "log", "--no-merges", "--format=%H%x09%P%x09%s", rev_range)
    kept, seen = [], 0
    for row in log.splitlines():
        commit, parents, subject = row.split("\t", 2)
        seen += 1
        if " " in parents.strip() or not parents.strip():
            continue
        if len(subject.split()) < 4 or SKIP_SUBJECT.match(subject.strip()):
            continue
        parent = parents.strip()
        status = git(repo, "diff", "--name-status", "--no-renames", parent, commit)
        modified = [
            l.split("\t", 1)[1]
            for l in status.splitlines()
            if l.startswith("M\t") and ext_of(l.split("\t", 1)[1]) in CODE_EXT
        ]
        if not 1 <= len(modified) <= MAX_FILES:
            continue
        files, total = [], 0
        for path in modified:
            ranges, changed = pre_image_ranges(repo, parent, commit, path)
            if ranges:
                files.append({"path": path, "ranges": ranges})
                total += changed
        if not files or total > MAX_CHANGED:
            continue
        body = git(repo, "log", "-1", "--format=%b", commit).strip()
        kept.append(
            {
                "id": commit[:12],
                "commit": commit,
                "parent": parent,
                "query": subject.strip(),
                "body": body[:2000],
                "files": files,
                "changed_lines": total,
            }
        )
        if len(kept) >= limit:
            break
    return kept, seen


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("repo")
    ap.add_argument("--rev-range", default="HEAD")
    ap.add_argument("--max", type=int, default=150)
    ap.add_argument("--out", default="-")
    a = ap.parse_args()
    tasks, seen = mine(a.repo, a.rev_range, a.max)
    out = sys.stdout if a.out == "-" else open(a.out, "w")
    head = {
        "taskmine": 1,
        "repo_head": git(a.repo, "rev-parse", "HEAD").strip(),
        "rev_range": a.rev_range,
        "commits_seen": seen,
        "tasks": len(tasks),
        "filters": {"max_files": MAX_FILES, "max_changed": MAX_CHANGED},
    }
    out.write(json.dumps(head) + "\n")
    for t in tasks:
        out.write(json.dumps(t) + "\n")
    print(f"{len(tasks)} tasks from {seen} commits", file=sys.stderr)


if __name__ == "__main__":
    main()
