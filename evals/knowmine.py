#!/usr/bin/env python3
"""Concept-to-code tasks from Loom-format knowledge statements (`.knowledge/*.md`).

Each statement anchored to one definition (`about: def NAME @ PATH = eid:HEX`) becomes a
task asked against the repository's HEAD: query = the statement title, label = the
anchored eid. `query_clean` is the title with the anchored name (and its camel/snake
parts as a whole word) removed — the "describe it without naming it" variant that
isolates conceptual retrieval from name matching. Sampled per category, seeded.

Usage: knowmine.py REPO [--per-category 40] [--seed 7] > tasks.jsonl
"""
import argparse, json, os, random, re, subprocess

ABOUT = re.compile(r"^about: def (?P<name>.+?) @ (?P<path>.+?) = (?P<eid>eid:[0-9a-f]{32})\s*$", re.M)


def front(text):
    if not text.startswith("---"):
        return {}
    end = text.find("\n---", 3)
    head = text[3:end]
    out = {}
    for line in head.splitlines():
        if ":" in line and not line.startswith(" "):
            k, v = line.split(":", 1)
            out[k.strip()] = v.strip()
    m = ABOUT.search(head)
    if m:
        out["_about"] = m.groupdict()
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("repo")
    ap.add_argument("--per-category", type=int, default=40)
    ap.add_argument("--seed", type=int, default=7)
    a = ap.parse_args()
    kdir = os.path.join(a.repo, ".knowledge")
    by_cat = {}
    for fn in sorted(os.listdir(kdir)):
        f = front(open(os.path.join(kdir, fn), encoding="utf-8", errors="replace").read())
        if "_about" not in f or f.get("retired") or not f.get("title"):
            continue
        by_cat.setdefault(f.get("category", "?"), []).append(f)
    head = subprocess.run(["git", "-C", a.repo, "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
    rng = random.Random(a.seed)
    tasks = []
    for cat in sorted(by_cat):
        pick = by_cat[cat][:]
        rng.shuffle(pick)
        for f in pick[: a.per_category]:
            name = f["_about"]["name"].split(".")[-1]
            masked = re.sub(rf"(\b\w+(::|\.))*\b{re.escape(name)}\b(\(\))?", "", f["title"])
            masked = re.sub(r"\s+", " ", masked).strip(" ,;:")
            tasks.append({"id": "k-" + f["id"][:40], "commit": head, "parent": head, "category": cat,
                          "provenance": f.get("provenance"), "query": f["title"], "query_clean": masked,
                          "files": [], "eids": [f["_about"]["eid"]]})
    print(json.dumps({"knowmine": 1, "repo_head": head, "tasks": len(tasks)}))
    for t in tasks:
        print(json.dumps(t))


if __name__ == "__main__":
    main()
