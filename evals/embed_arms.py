#!/usr/bin/env python3
"""Offline embedding arms for the task-level eval (model selection; GPU via PyTorch).

  embed_arms.py WORKDIR --tasks TASKS.jsonl --model NAME [--max-tokens 512] [--batch 32]

Reads WORKDIR/corpus (rows per revision + the content-addressed text store written by
`xtask taskeval --corpus-dir`) and WORKDIR/out-lexical.jsonl (the tasks and their
revisions). Embeds every DISTINCT text once (cache: WORKDIR/emb/<model>.{npy,keys}),
then ranks each task's own revision rows by cosine to the query and writes
WORKDIR/extra-<model>.jsonl lines {"task","config","arm","ids"} for `taskeval.py score
--extra`. Arms per model:
  <model>/dense        cosine only (semantic-only retrieval)
  <model>/rrf          RRF(k=60) of the dense list with Vorpal's production list
  <model>/rrf+graph    the rrf list, then each top-10 hit's 1-hop structural neighbours
                       (calls/refs/implements/of_type/overrides, both directions) scored
                       by the dense cosine and merged under the hit (graph expansion)
Models (sentence-transformers names): see MODELS.
"""
import argparse
import json
import math
import os
import re
import sys
import time

import numpy as np

MODELS = {
    "coderankembed": dict(
        hf="nomic-ai/CodeRankEmbed", trust=True,
        q="Represent this query for searching relevant code: ", d=""),
    "jina-code-0.5b": dict(
        hf="jinaai/jina-code-embeddings-0.5b", trust=True,
        q="Find the most relevant code snippet given the following query:\n", d="Candidate code snippet:\n"),
    "jina-code-1.5b": dict(
        hf="jinaai/jina-code-embeddings-1.5b", trust=True,
        q="Find the most relevant code snippet given the following query:\n", d="Candidate code snippet:\n"),
    "qwen3-emb-0.6b": dict(
        hf="Qwen/Qwen3-Embedding-0.6B", trust=False,
        q="Instruct: Given a description of a code change, retrieve the code that has to change\nQuery: ", d=""),
}


def load_model(name, max_tokens):
    import torch
    from sentence_transformers import SentenceTransformer

    spec = MODELS[name]
    kw = dict(trust_remote_code=spec["trust"], device="cuda")
    kw["model_kwargs"] = {"torch_dtype": torch.float16}
    m = SentenceTransformer(spec["hf"], **kw)
    m.max_seq_length = max_tokens
    return m, spec


def embed(model, texts, batch):
    return model.encode(texts, batch_size=batch, normalize_embeddings=True, convert_to_numpy=True,
                        show_progress_bar=False).astype(np.float16)


STOP = set("the a an of to in on for and or is are be it its this that with by as at from into when not no".split())


def tokens(text):
    out = []
    for w in re.findall(r"[A-Za-z0-9]+", text):
        parts = re.findall(r"[A-Z]+(?=[A-Z][a-z])|[A-Z]?[a-z]+|[A-Z]+|[0-9]+", w) or [w]
        out += [p.lower() for p in parts if len(p) > 1]
        if len(parts) > 1:
            out.append(w.lower())
    return [t for t in out if t not in STOP]


class BM25:
    """Okapi BM25 (k1 1.2, b 0.75) over code-aware tokens of the same texts the encoder sees."""

    def __init__(self, docs, k1=1.2, b=0.75):
        from collections import Counter

        self.k1, self.b = k1, b
        self.tf = [Counter(tokens(d)) for d in docs]
        self.len = np.array([sum(c.values()) for c in self.tf], dtype=np.float32)
        self.avg = float(self.len.mean()) if len(docs) else 1.0
        self.post = {}
        for i, c in enumerate(self.tf):
            for t, f in c.items():
                self.post.setdefault(t, []).append((i, f))
        self.n = len(docs)

    def scores(self, query):
        s = np.zeros(self.n, dtype=np.float32)
        for t in set(tokens(query)):
            plist = self.post.get(t)
            if not plist:
                continue
            idf = math.log(1 + (self.n - len(plist) + 0.5) / (len(plist) + 0.5))
            for i, f in plist:
                s[i] += idf * f * (self.k1 + 1) / (f + self.k1 * (1 - self.b + self.b * self.len[i] / self.avg))
        return s


def rrf(lists, k=60):
    score = {}
    for lst in lists:
        for rank, nid in enumerate(lst):
            score[nid] = score.get(nid, 0.0) + 1.0 / (k + rank)
    return sorted(score, key=lambda n: (-score[n], n))


def expand(ranked, nbr, pos, fused, head=10, per=2, slack=0.05):
    """1-hop structural expansion: under each of the top `head` hits, up to `per` graph
    neighbours whose fused score is within `slack` of the hit's own."""
    out, seen = [], set()
    for nid in ranked[:head]:
        if nid in seen:
            continue
        out.append(nid)
        seen.add(nid)
        if nid not in pos:
            continue
        cand = [c for c in nbr.get(nid, ()) if c not in seen and c in pos]
        cand.sort(key=lambda c: -fused[pos[c]])
        for c in cand[:per]:
            if fused[pos[c]] >= fused[pos[nid]] - slack:
                out.append(c)
                seen.add(c)
    out += [n for n in ranked[head:] if n not in seen]
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("workdir")
    ap.add_argument("--model", required=True, choices=sorted(MODELS))
    ap.add_argument("--tasks", required=True, help="the mined tasks .jsonl of this run")
    ap.add_argument("--max-tokens", type=int, default=512)
    ap.add_argument("--batch", type=int, default=32)
    ap.add_argument("--depth", type=int, default=100)
    a = ap.parse_args()
    corpus = os.path.join(a.workdir, "corpus")
    texts = {}
    for l in open(os.path.join(corpus, "texts.jsonl")):
        r = json.loads(l)
        texts[r["h"]] = r["t"]
    os.makedirs(os.path.join(a.workdir, "emb"), exist_ok=True)
    cache_npy = os.path.join(a.workdir, "emb", f"{a.model}-{a.max_tokens}.npy")
    cache_keys = cache_npy[:-4] + ".keys"
    keys, mat = [], None
    if os.path.exists(cache_npy):
        keys = open(cache_keys).read().split()
        mat = np.load(cache_npy)
    have = set(keys)
    todo = [h for h in texts if h not in have]
    model, spec = load_model(a.model, a.max_tokens)
    stats = {"model": a.model, "texts": len(texts), "cached": len(have), "embedded": len(todo)}
    if todo:
        # Longest first keeps padding waste low within a batch.
        todo.sort(key=lambda h: -len(texts[h]))
        t0 = time.time()
        new = embed(model, [spec["d"] + texts[h] for h in todo], a.batch)
        stats["embed_s"] = round(time.time() - t0, 1)
        stats["texts_per_s"] = round(len(todo) / max(1e-9, time.time() - t0), 1)
        keys += todo
        mat = new if mat is None else np.concatenate([mat, new])
        np.save(cache_npy, mat)
        open(cache_keys, "w").write("\n".join(keys))
    row_of = {h: i for i, h in enumerate(keys)}
    print(json.dumps(stats), file=sys.stderr)

    tasks = [json.loads(l) for l in open(os.path.join(a.workdir, "out-lexical.jsonl"))]
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    from taskeval import clean_query, load_tasks

    qtexts = {}
    for t in load_tasks(a.tasks)[1]:
        t.setdefault("query_clean", clean_query(t["query"]))
        qtexts[t["id"]] = t
    out = open(os.path.join(a.workdir, f"extra-{a.model}.jsonl"), "w")
    rows_cache = {}
    t_query = []

    def emit(task, arm, ids_):
        out.write(json.dumps({"task": task, "config": "lexical", "arm": arm, "ids": ids_[: a.depth]}) + "\n")

    for r in tasks:
        rev = r["revision"]
        if rev not in rows_cache:
            rows = [json.loads(l) for l in open(os.path.join(corpus, "rev", f"{rev}.rows.jsonl"))]
            ids = np.array([x["id"] for x in rows])
            m = mat[[row_of[x["h"]] for x in rows]].astype(np.float32)
            nbr = {}
            for x in rows:
                for to, _ in x["out"]:
                    nbr.setdefault(x["id"], set()).add(to)
                    nbr.setdefault(to, set()).add(x["id"])
            bm = BM25([" ".join([x["name"], x["sig"], x["path"], texts[x["h"]]]) for x in rows])
            rows_cache = {rev: (ids, m, nbr, bm)}  # one revision resident at a time
        ids, m, nbr, bm = rows_cache[rev]
        pos = {int(i): k for k, i in enumerate(ids)}
        for variant in ("subject", "clean"):
            prod = r["arms"].get(f"{variant}/vorpal")
            if prod is None:
                continue
            q = qtexts.get(r["task"], {}).get("query_clean" if variant == "clean" else "query")
            if q is None:
                continue
            t0 = time.time()
            qv = embed(model, [spec["q"] + q], 1)[0].astype(np.float32)
            sims = m @ qv
            t_query.append(time.time() - t0)
            dense = [int(ids[k]) for k in np.argsort(-sims)[: a.depth]]
            lex = bm.scores(q)
            bmtop = [int(ids[k]) for k in np.argsort(-lex, kind="stable")[: a.depth] if lex[k] > 0]
            pre = f"{variant}/{a.model}"
            emit(r["task"], f"{pre}/dense", dense)
            emit(r["task"], f"{variant}/bm25text", bmtop)
            emit(r["task"], f"{pre}/rrf", rrf([dense, prod]))
            hyb_rrf = rrf([dense, bmtop])
            emit(r["task"], f"{pre}/hyb-rrf", hyb_rrf)
            # Score fusion, weight fixed a priori (not tuned on these tasks).
            lmax = float(lex.max()) or 1.0
            fused = sims + 0.3 * (lex / lmax)
            hyb = [int(ids[k]) for k in np.argsort(-fused)[: a.depth]]
            emit(r["task"], f"{pre}/hyb-score", hyb)
            names = r["arms"].get(f"{variant}/name", [])[:3]
            pinned = names + [n for n in hyb if n not in names]
            emit(r["task"], f"{pre}/hyb+name", pinned)
            emit(r["task"], f"{pre}/hyb+graph", expand(pinned, nbr, pos, fused))
    if t_query:
        print(json.dumps({"query_ms_p50": round(1000 * float(np.median(t_query)), 2)}), file=sys.stderr)


if __name__ == "__main__":
    main()
