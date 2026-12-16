#!/usr/bin/env python3
"""Task-level retrieval eval driver: run (`run`) and score (`score`).

  run   REPO TASKS.jsonl WORKDIR --configs lexical,learned[,encoder] [--limit N]
        Clones REPO into WORKDIR/clone (never touches REPO's checkout), and for every
        distinct parent revision, oldest first: checks it out, refreshes one index root
        per config (incrementally, as a daemon would), and calls
        `xtask taskeval ... --warm` with the tasks asked against that revision. The
        lexical config also dumps the corpus (rows, edges, content-addressed texts) for
        the offline embedding arms. Timings go to WORKDIR/timings.jsonl.
  score WORKDIR [--arms a,b,...] [--extra FILE.jsonl ...]
        Per-arm metrics over all labelled tasks; `--extra` adds arms computed offline
        (lines of {"task", "config", "arm", "ids"}).

Configs: lexical = Vorpal's default (what Loom's agents get today); learned =
`semantic.tier` learned; encoder = learned + CodeRankEmbed (`encoder.dir`, needs
`VORPAL_HOME` with `vorpal enable semantic-f16` done; the dense channel and the rerank).

Metrics per arm (labels from the parent revision; P = the grade-3 definition):
  hit@1/5/10 of P, MRR (first grade>=2), recall@10 (grade>=2), nDCG@10 (gain 2^g-1),
  file@5 (a top-5 hit lies in a changed file). Reported for all tasks and split by
  `ident` (the subject quotes a labelled definition's name) vs `prose`.
"""
import argparse
import json
import math
import os
import re
import subprocess
import sys
import time
from collections import defaultdict

HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_TARGET = os.environ.get("VORPAL_TARGET", os.path.join(HERE, "..", "target", "release"))

CODE_PREFIX = re.compile(r"^\s*([A-Za-z]*\d[\w.]*(\s+(step|v)\s*\w+)*|[a-z]+\([\w./-]+\))\s*:\s*")
SECTION_REF = re.compile(r"[;,]?\s*§\s*\d+[a-z]?(\s*,\s*ROADMAP)?")


def clean_query(q):
    """The subject without milestone codes and section references ("9e: x; §13" -> "x")."""
    q = CODE_PREFIX.sub("", q)
    q = SECTION_REF.sub("", q)
    return re.sub(r"\s+", " ", q).strip(" ;,") or q


def sh(*cmd, cwd=None, env=None):
    return subprocess.run(cmd, cwd=cwd, env=env, check=True, capture_output=True, text=True).stdout


def load_tasks(path):
    with open(path) as f:
        lines = [json.loads(l) for l in f if l.strip()]
    return lines[0], lines[1:]


def run(a):
    os.makedirs(a.workdir, exist_ok=True)
    clone = os.path.join(a.workdir, "clone")
    if not os.path.isdir(clone):
        sh("git", "clone", "--quiet", "--no-checkout", a.repo, clone)
    else:
        sh("git", "-C", clone, "fetch", "--quiet", a.repo, "+refs/heads/*:refs/remotes/src/*")
    head, tasks = load_tasks(a.tasks)
    for t in tasks:
        t.setdefault("query_clean", clean_query(t["query"]))
    by_parent = defaultdict(list)
    for t in tasks:
        by_parent[t["parent"]].append(t)
    when = {
        p: int(sh("git", "-C", clone, "log", "-1", "--format=%ct", p).strip()) for p in by_parent
    }
    parents = sorted(by_parent, key=lambda p: when[p])
    if a.limit:
        parents = parents[-a.limit :]
    vorpal = os.path.join(a.target, "vorpal")
    xtask = os.path.join(a.target, "xtask")
    configs = a.configs.split(",")
    for cfg in configs:
        root = os.path.join(a.workdir, f"idx-{cfg}")
        os.makedirs(root, exist_ok=True)
        if cfg in ("learned", "encoder"):
            with open(os.path.join(root, "semantic.tier"), "w") as f:
                json.dump({"tier": "learned"}, f)
        if cfg == "encoder":
            model = a.encoder_dir or os.path.join(os.environ.get("VORPAL_HOME", ""), "models", "coderankembed-f16")
            with open(os.path.join(root, "encoder.dir"), "w") as f:
                f.write(model + "\n")
    timings = open(os.path.join(a.workdir, "timings.jsonl"), "a")
    done = set()
    for cfg in configs:
        out = os.path.join(a.workdir, f"out-{cfg}.jsonl")
        if os.path.exists(out):
            done |= {(cfg, json.loads(l)["revision"]) for l in open(out)}
    for i, p in enumerate(parents):
        sh("git", "-C", clone, "checkout", "--quiet", "--force", "--detach", p)
        sh("git", "-C", clone, "clean", "-qfdx")
        tf = os.path.join(a.workdir, "tasks-current.json")
        with open(tf, "w") as f:
            json.dump(by_parent[p], f)
        for cfg in configs:
            if (cfg, p[:12]) in done:
                continue
            root = os.path.join(a.workdir, f"idx-{cfg}")
            t0 = time.time()
            sh(vorpal, "index", clone, "--out", root)
            t1 = time.time()
            cmd = [xtask, "taskeval", root, clone, tf, os.path.join(a.workdir, f"out-{cfg}.jsonl"),
                   "--revision", p[:12], "--warm", "--depth", str(a.depth)]
            if a.context:
                cmd += ["--context", a.context]
            if cfg == configs[0]:
                cmd += ["--corpus-dir", os.path.join(a.workdir, "corpus")]
            log = sh(*cmd)
            t2 = time.time()
            timings.write(json.dumps({"cfg": cfg, "revision": p[:12], "index_s": round(t1 - t0, 3),
                                      "eval_s": round(t2 - t1, 3), "log": log.strip()}) + "\n")
            timings.flush()
        print(f"[{i + 1}/{len(parents)}] {p[:12]} {len(by_parent[p])} task(s)", file=sys.stderr)


# ---------------------------------------------------------------- scoring


def metrics(ids, labels, rows_path=None, changed_files=None):
    rank = {nid: r for r, nid in enumerate(ids)}
    grades = {l["id"]: l["grade"] for l in labels}
    primary = [l["id"] for l in labels if l["grade"] == 3]
    p_rank = min((rank[i] for i in primary if i in rank), default=None)
    rel2 = [i for i, g in grades.items() if g >= 2]
    first2 = min((rank[i] for i in rel2 if i in rank), default=None)
    dcg = sum((2 ** grades[n] - 1) / math.log2(r + 2) for r, n in enumerate(ids[:10]) if n in grades)
    ideal = sorted(grades.values(), reverse=True)[:10]
    idcg = sum((2 ** g - 1) / math.log2(r + 2) for r, g in enumerate(ideal))
    m = {
        "hit@1": float(p_rank is not None and p_rank < 1),
        "hit@5": float(p_rank is not None and p_rank < 5),
        "hit@10": float(p_rank is not None and p_rank < 10),
        "mrr": 0.0 if first2 is None else 1.0 / (first2 + 1),
        "recall@10": sum(1 for i in rel2 if rank.get(i, 99) < 10) / max(1, len(rel2)),
        "ndcg@10": dcg / idcg if idcg else 0.0,
        "recall@all": sum(1 for i in rel2 if i in rank) / max(1, len(rel2)),
    }
    if changed_files is not None and rows_path is not None:
        m["file@5"] = float(any(rows_path.get(n) in changed_files for n in ids[:5]))
    return m


def is_ident(query, labels):
    toks = set(re.findall(r"[A-Za-z_][A-Za-z0-9_]{3,}", query))
    return any(l["name"] in toks for l in labels)


def score(a):
    corpus = os.path.join(a.workdir, "corpus", "rev")
    paths_by_rev = {}

    def paths(rev):
        if rev not in paths_by_rev:
            m = {}
            fp = os.path.join(corpus, f"{rev}.rows.jsonl")
            if os.path.exists(fp):
                for l in open(fp):
                    r = json.loads(l)
                    m[r["id"]] = r["path"]
            paths_by_rev[rev] = m
        return paths_by_rev[rev]

    results = defaultdict(lambda: defaultdict(list))  # arm -> split -> [metrics]
    labelled = unlabelled = 0
    task_info = {}
    for fn in sorted(os.listdir(a.workdir)):
        if not (fn.startswith("out-") and fn.endswith(".jsonl")):
            continue
        cfg = fn[4:-6]
        for l in open(os.path.join(a.workdir, fn)):
            r = json.loads(l)
            if not r["labels"]:
                if cfg == "lexical":
                    unlabelled += 1
                continue
            if cfg == "lexical":
                labelled += 1
            changed = {lab["path"] for lab in r["labels"]}
            task_info[r["task"]] = (r["revision"], r["labels"], changed)
            for arm, ids in r["arms"].items():
                variant = arm.split("/")[0]
                q = r.get("query", "")
                m = metrics(ids, r["labels"], paths(r["revision"]), changed)
                key = f"{cfg}:{arm}"
                results[key]["all"].append(m)
                results[key]["ident" if is_ident(task_query(a, r["task"]), r["labels"]) else "prose"].append(m)
    for extra in a.extra or []:
        for l in open(extra):
            e = json.loads(l)
            if e["task"] not in task_info:
                continue
            rev, labels, changed = task_info[e["task"]]
            m = metrics(e["ids"], labels, paths(rev), changed)
            key = f"{e['config']}:{e['arm']}"
            results[key]["all"].append(m)
            results[key]["ident" if is_ident(task_query(a, e["task"]), labels) else "prose"].append(m)
    keys = sorted(results)
    if a.arms:
        want = a.arms.split(",")
        keys = [k for k in keys if any(re.fullmatch(re.escape(w).replace(r"\*", ".*"), k) for w in want)]
    cols = ["hit@1", "hit@5", "hit@10", "mrr", "recall@10", "ndcg@10", "file@5", "recall@all"]
    print(f"labelled tasks {labelled}, unlabelled {unlabelled}")
    for split in ("all", "prose", "ident"):
        print(f"\n### {split}\n")
        print("| arm | n | " + " | ".join(cols) + " |")
        print("|---|---:|" + "---:|" * len(cols))
        for k in keys:
            ms = results[k][split]
            if not ms:
                continue
            avg = [sum(m.get(c, 0.0) for m in ms) / len(ms) for c in cols]
            cells = [f"{v:.3f}" for v in avg]
            if a.ci:
                import random
                rng = random.Random(1)
                for ci_col in ("hit@5", "mrr"):
                    j = cols.index(ci_col)
                    vals = [m.get(ci_col, 0.0) for m in ms]
                    boots = sorted(sum(rng.choice(vals) for _ in vals) / len(vals) for _ in range(1000))
                    cells[j] += f" [{boots[25]:.2f},{boots[974]:.2f}]"
            print(f"| {k} | {len(ms)} | " + " | ".join(cells) + " |")


_QUERIES = {}


def task_query(a, task_id):
    if not _QUERIES:
        tf = a.tasks or os.path.join(a.workdir, "tasks.jsonl")
        if os.path.exists(tf):
            for t in load_tasks(tf)[1]:
                _QUERIES[t["id"]] = t["query"]
    return _QUERIES.get(task_id, "")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("repo")
    r.add_argument("tasks")
    r.add_argument("workdir")
    r.add_argument("--configs", default="lexical,learned")
    r.add_argument("--limit", type=int, default=0)
    r.add_argument("--depth", type=int, default=100)
    r.add_argument("--target", default=DEFAULT_TARGET)
    r.add_argument("--encoder-dir", default=None)
    r.add_argument("--context", default=None, help="token budgets for context arms, e.g. 2000,4000,8000")
    s = sub.add_parser("score")
    s.add_argument("workdir")
    s.add_argument("--tasks", default=None)
    s.add_argument("--arms", default=None)
    s.add_argument("--extra", action="append")
    s.add_argument("--ci", action="store_true", help="95%% bootstrap intervals for hit@5 and MRR")
    a = ap.parse_args()
    (run if a.cmd == "run" else score)(a)


if __name__ == "__main__":
    main()
