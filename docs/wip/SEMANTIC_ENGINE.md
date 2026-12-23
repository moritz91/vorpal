# Semantic engine — revision-aware hybrid retrieval and context assembly

Status: ALL EIGHT MILESTONES DONE (2026-12-20, main 6db61a6c), milestone 6 as narrowed by the
owner (§10, "Milestone 6"). The owner approved D1–D5 (§9) as recommended. Progress per
milestone is recorded in §10; what is left, deferred or dropped is listed in §11. Numbers in §3 come from `evals/taskmine.py`, `evals/knowmine.py`,
`cargo xtask taskeval`, `evals/taskeval.py` and `evals/embed_arms.py` (this branch).

Guiding principle: **semantic retrieval discovers where to look; the graph establishes
what is actually connected and how.** A similarity score is never a dependency, never a
behavioural equivalence, never a verified fact.

## 1. What exists (verified in code, 2026-12-16, main 6ad3ffed)

Retrieval (crates/index, crates/ann):
- `vorpal search` = RRF (K=60) over up to six channels — name (exact / token-equal /
  token-subset over names), vector (hashed lexical 256-d, or the learned static tier),
  graph (name hits re-sorted by in-degree; no traversal), bm25 (over **name tokens
  only**, fused only when a warm-time known-item self-probe enables it), dense
  (CodeRankEmbed sidecar, opt-in), body (trigram, **only when name and BM25 are both
  empty**, conjunctive over all query tokens). Optional encoder rerank of positions 1..k.
- The embedded surface is name ×2 + signature + file basename (SEMANTIC_TIER.md §2a);
  the dense sidecar adds the leading comment and first paragraph of the body.
- ANN: flat exact ≤ 65 536 rows, Vamana (i8 codes, exact rerank) above; FreshDiskANN-style
  in-memory overlay in the daemon. wgpu is used for encoder GEMMs; no CUDA anywhere.
- No docstring attribute in the outline model; no per-text embedding cache (tiers are
  gated per generation stamp).

Index and revisions (crates/index, crates/kg):
- Generations are content-addressed (`gen/<id>`), published by staging → rename →
  `CURRENT` (tmp + fsync + rename); incremental builds converge to the scratch build's id;
  unchanged buckets hard-link across generations. Sidecars (ANN, postings, trigrams) are
  outside the generation id, stamp-gated.
- **Gap:** only `CURRENT.tmp` is fsynced. Generation artifacts, the staging directory
  before its rename, and the root after the swap are not — a power loss (or WSL VM kill)
  can publish a `CURRENT` naming a generation whose files never reached disk. A process
  crash is safe (page cache survives). The index is reconstructible, so this is a recovery
  issue, not data loss; milestone 4 closes it with a crash test.
- No VCS revision, branch or workspace concept: one index = one tree. eids are
  tree-relative `blake3(path, entity_path)`; overloadable kinds include the signature, so a
  signature change is a new eid (caches must not key on eid alone).
- MCP: stdio, 23 tools, `format` lean|toon|ids, paging; no token budget parameter.

Consumers (Loom, read-only survey):
- Loom links vorpal-index/kg/ann as crates and keeps **one index per daemon, of main**.
  Every agent's Vorpal MCP reads that index; agents never see their own copy.
  **Defect:** Loom's knowledge gate and (surgical) revert index *non-main* trees into the
  same index while agents query it — a query can silently see another tree.
- Loom owns a knowledge layer (2 821 statements in `.knowledge/*.md`, 12 categories,
  provenance ladder open < inferred < verified < documented < confirmed, eid anchors,
  staleness basis, its own hybrid search and a budgeted `knowledge_context` MCP tool).

GPU (this machine): RTX 3080 10 GB (~4 GB held by the display), driver CUDA 13.3, no
toolkit. cuVS 26.12 (pip `cuvs-cu13`, NVIDIA index) runs in WSL: brute force over
200 000 × 768 f32 builds in 65 ms and answers 1 000 queries in 128 ms; CAGRA builds and
runs. The Rust `cuvs` crate (26.12) exists; the wheel ships `include/` and `lib64/`, so a
build without conda looks possible (unverified until milestone 5).

## 2. Agreements already made

With the Loom knowledge-layer session (2026-12-16) and the owner:
1. Loom is the only writer and the authority for knowledge statements. Vorpal never
   writes statements and never stores model output as fact.
2. Vorpal may read `.knowledge/*.md` read-only per Loom Knowledge.md §2–§4 and
   `Entry::parse`; it never reinterprets id, category, provenance, confirmed, retired,
   contradicts/supersedes or basis; anchors match on eid (name+path fallback only as Loom
   re-binds); `lines … #FROM-TO` counts from the definition's first line.
3. A statement's status (current/stale/moved/disputed/drift/orphaned) is **Loom's verdict,
   passed through**; the basis algorithm is not ported. Without a status source Vorpal
   does not present a statement as established.
4. **One agent-facing context tool, in Loom** (owner's decision): Loom's
   `knowledge_context` keeps statements + status and calls Vorpal as a library for the
   code part (implementation, upstream/downstream, tests, similar code) under one shared
   budget. Vorpal's own MCP `context` serves non-Loom users.
5. Per-workspace index roots are welcome; main's index keeps its role (what Loom's UI and
   gate read); changes to Loom's `CodeGraph` trait go through the knowledge-layer session.

## 3. Baseline evaluation (milestone 1)

### 3.1 Method

Two task classes from real project history, each scored against the revision the
question is asked on:

- **Commit localisation** (`taskmine.py`): every non-merge commit modifying 1–6 existing
  source files (≤ 400 changed lines, subject ≥ 4 words, no bookkeeping) is a task: query =
  subject, answer = the definitions the commit changed, located **in the parent
  revision** (innermost enclosing definition of each changed pre-image range; grade 3 =
  most changed bytes, 2 = ≥ 10 %, else 1). Each parent is checked out and indexed
  incrementally; no "still exists at HEAD" bias. A `clean` variant strips milestone codes
  and section references.
- **Concept → code** (`knowmine.py`, Loom only): a knowledge statement anchored to one
  definition; query = its title, answer = the anchored eid; `clean` variant = the title
  with the anchored name (and qualifier) removed. Caveat: statements were written by
  agents who read that code, so wording overlap is higher than for a real question; an
  independent question set is being written by the knowledge-layer session.

Metrics: hit@1/5/10 of the grade-3 definition, MRR (first grade ≥ 2), recall@10,
nDCG@10 (gain 2^g − 1), file@5 (a top-5 hit lies in a changed file); split ident (the
subject quotes a labelled name) / prose.

Arms: Vorpal production (`Searcher::records`, = `vorpal search` / MCP `search`) under the
lexical, learned and encoder configurations; each channel alone; and offline arms on the
same rows: `bm25text` (Okapi over code-aware tokens of name + signature + path +
leading comment + body, ≤ 4 KiB), `<model>/dense` (cosine over the same text),
`hyb-score` (cosine + 0.3 · BM25/max — weight fixed before measuring), `hyb-rrf`,
`hyb+name` (exact-name hits pinned), `hyb+graph` (1-hop structural expansion: ≤ 2
neighbours under each top-10 hit within 0.05 of its fused score).

### 3.2 Results

Machine: 64 cores, 31 GB, RTX 3080 10 GB. Vorpal = this branch's release build (main
6ad3ffed + the eval seam). MRR with 95 % bootstrap intervals (1 000 resamples); `n` =
labelled tasks. Offline arms embed `code` text (≤ 512 tokens) on the GPU.

**Concept → code** (Loom main b255c8c, 3 281 definitions; `clean` = name removed, n = 246;
`subject` n = 279):

| arm | clean hit@5 | clean MRR | subject hit@5 | subject MRR |
|---|---:|---|---:|---|
| Vorpal production, lexical (today's default) | 0.057 | 0.035 [0.02,0.05] | 0.258 | 0.186 [0.15,0.22] |
| Vorpal production, learned tier | 0.041 | 0.023 | 0.158 | 0.108 |
| Vorpal production, CodeRankEmbed enabled | 0.362 | 0.228 [0.19,0.27] | 0.814 | 0.574 [0.53,0.62] |
| — its dense channel alone | 0.703 | 0.559 [0.51,0.61] | 0.842 | 0.782 [0.74,0.83] |
| BM25 over name tokens (existing channel) | 0.106 | 0.071 | 0.534 | 0.391 |
| `bm25text` (no model) | 0.691 | 0.551 [0.52,0.58] | 0.835 | 0.682 [0.66,0.71] |
| CodeRankEmbed 137M dense | — | 0.606 [0.56,0.66] | — | 0.814 [0.77,0.85] |
| CodeRankEmbed hybrid (`hyb-score`) | — | 0.634 [0.58,0.69] | — | 0.806 [0.77,0.84] |
| Jina Code 0.5B hybrid | 0.797 | 0.635 [0.59,0.69] | 0.935 | 0.821 [0.79,0.86] |
| Jina Code 1.5B dense | 0.711 | 0.554 [0.50,0.60] | 0.882 | 0.750 [0.71,0.79] |
| Qwen3-Embedding 0.6B hybrid | 0.793 | 0.603 [0.56,0.65] | 0.910 | 0.766 [0.73,0.81] |
| naive RRF of Jina dense with production | 0.370 | 0.223 | 0.670 | 0.505 |

**Commit localisation** (subject → definitions the commit changed, in the parent):

| arm | vcs-lab clean (n 57) MRR | vcs-lab file@5 | Loom (n 111) MRR | Loom file@5 | Vorpal (n 113) MRR | Vorpal file@5 |
|---|---|---:|---|---:|---|---:|
| Vorpal production (lexical) | 0.018 [0.00,0.04] | 0.30 | 0.092 [0.05,0.14] | 0.37 | 0.025 [0.01,0.05] | 0.17 |
| `bm25text` | 0.219 [0.17,0.27] | 0.77 | 0.231 [0.19,0.27] | 0.79 | 0.162 [0.13,0.19] | 0.67 |
| CodeRankEmbed dense | 0.138 [0.07,0.21] | 0.65 | 0.222 [0.16,0.29] | 0.76 | 0.172 [0.12,0.23] | 0.55 |
| CodeRankEmbed hybrid | 0.186 [0.11,0.27] | 0.70 | 0.259 [0.20,0.33] | 0.75 | 0.192 [0.14,0.25] | 0.64 |
| Jina Code 0.5B hybrid | 0.226 [0.15,0.31] | 0.77 | 0.282 [0.22,0.35] | 0.82 | 0.203 [0.15,0.27] | 0.64 |
| Qwen3-Embedding 0.6B hybrid | 0.197 [0.12,0.28] | 0.75 | 0.247 [0.19,0.31] | 0.77 | 0.190 [0.14,0.25] | 0.66 |
| hybrid + 1-hop graph (Jina) | 0.224 | 0.77 | 0.283 | 0.82 | 0.201 | 0.64 |

**Cost** (this machine):

| path | throughput / latency |
|---|---|
| Vorpal production search, lexical | p50 4.4 ms, p95 38 ms per query |
| Vorpal production search, CodeRankEmbed (CPU, avx2; wgpu finds no adapter in WSL) | p50 1.6 s, p95 9.3 s per query; sidecar fill 11 definitions/s (referenced definitions only: 1 739 of 3 281) |
| GPU (PyTorch f16): CodeRankEmbed / Jina 0.5B / Qwen3 0.6B / Jina 1.5B | 157–223 / 176–200 / 113–128 / 88 texts/s; query 23–55 / 40–80 / 63–97 / 50 ms |
| Incremental index between neighbouring revisions (25 k definitions) | 2.5–2.9 s (cold 20.6 s) |
| New definition texts between neighbouring revisions | 13–17 of ~25 200 (99.9 % reuse) |

Licences: CodeRankEmbed MIT; Qwen3-Embedding Apache-2.0; **Jina Code CC-BY-NC-4.0
(non-commercial — cannot be a default of a public tool).**

### 3.3 What the baseline says

1. **Today's production search barely localises descriptive questions.** The name channel
   is empty for sentences, BM25 is name-only and gated off by a known-item self-probe,
   and the body channel only fires when both are empty — so a sentence query reduces to
   the 256-d hashed vector of names. MRR 0.02–0.09 on commits, 0.035 on concepts.
2. **Indexing the definition's text is most of the gain, and needs no model.** `bm25text`
   lifts concept MRR 0.035 → 0.551 and commit file@5 0.30–0.37 → 0.77–0.79.
3. **Embeddings add on top, never alone.** Dense alone loses to `bm25text` on the
   domain-heavy vcs-lab vocabulary; the score-fused hybrid is best or tied-best on every
   set. Rank fusion (RRF) is worse than score fusion here, and naive RRF with today's
   list *halves* a good dense channel (0.728 → 0.370 hit@5): fusion must be planned.
4. **The model is not the bottleneck.** CodeRankEmbed (137 M, MIT, already run by
   Vorpal's own code) is statistically indistinguishable from Jina 0.5B / Qwen3 0.6B /
   Jina 1.5B on all three sets at ~4–11× less compute. Production loses its value through
   fusion (0.703 → 0.362), surface (referenced definitions only) and CPU latency.
5. **Graph expansion is a small, positive effect** on multi-definition commit tasks and
   neutral on single-answer ones; it belongs in context assembly (callers, callees,
   tests) more than in ranking.
6. **Content addressing pays off immediately**: 99.9 % of definition texts are unchanged
   between neighbouring revisions, so a revision costs seconds of embedding, not minutes.
7. **The GPU's value at this scale is the encoder, not the vector search**: exact cosine
   over 3–25 k rows is ~1 ms on CPU; the CPU encoder costs 1.6 s per query and 11
   definitions/s to fill. Vector search on the GPU (cuVS) becomes relevant for batched
   concurrent agents and kernel-scale corpora; to be measured in milestone 5.

## 4. Architecture

### 4.1 Retrieval units and representations

The unit is a graph entity, never an arbitrary chunk. Each entity has one or more
**representations**, each independently searchable:

| representation | text | provenance class |
|---|---|---|
| `head` | name, owner, signature, path | verified (source) |
| `code` | leading doc comment + source span (capped) | verified (source) |
| `doc` | the doc comment alone, when present | documented |
| `statement` | a Loom statement's title + body, ABOUT its anchors | Loom's provenance + status |

Later (milestone 6): `summary` — a model-written description, stored only as `inferred`,
with the basis (text hash of the code it describes) so it goes stale mechanically; never
returned as fact, never fused above verified evidence of the same entity.

### 4.2 Content-addressed vector store

`$VORPAL_HOME/vectors/<model-key>/` — one store per machine, shared by every index root.
- Key: `blake3(model_id ‖ weights_hash ‖ recipe_version ‖ representation ‖ text)`. Text
  includes everything that affects the meaning (the representation recipe is versioned),
  so the same text under a new model or recipe is a new key; a renamed or moved but
  textually identical definition reuses its vector.
- Append-only segments of fixed-width f16 rows with a checksummed record per row; a torn
  tail is discarded on open; a hash → (segment, row) table is rebuilt from the segments
  if lost. Writers take an advisory lock per segment; readers never lock.
- GC by reachability from the live generations' representation tables (the index roots
  registered with the store), with a grace period like generation GC.
- Measured reuse (§3): between neighbouring revisions of this repository 13–17 of
  ~25 200 definition texts are new (99.9 % reuse).

### 4.3 Revision-bound generations and workspaces

- A generation records the source identity it was built from (`source.json`: VCS kind,
  revision or tree id, dirty flag, the workspace name). Every answer carries
  `{generation, revision}`; callers may pin either; a mismatch refuses, never mixes.
- A generation's **representation table** (entity → keys into the vector store) and the
  lexical text index are generation artifacts (inside the content id), so graph, lexical
  and semantic views are published atomically together. ANN structures stay sidecars
  (reconstructible acceleration, never authority).
- Workspaces: one index root per workspace (Loom: per agent copy), seeded from main's root
  (products + hard-linked buckets); parse products and vectors are shared by content, so a
  workspace pays only for its own changed files. Isolation follows from the row set: a
  query reads exactly one generation's table; another workspace's uncommitted entities
  are not in it. (Vectors of uncommitted text sit in the shared store under their content
  hash; they are unreachable without the text.)
- Vector search over a workspace = main's ANN (immutable) + an overlay of the workspace's
  delta rows with tombstones for its deleted/changed entities (the existing `AnnOverlay`
  design), or exact search when the row count is small enough (§4.5).
- Publication closes the fsync gap of §1 (artifacts, staging dir, root), with a crash test.

### 4.4 Query planning and context assembly

`plan(query)`: an identifier-bearing query keeps today's name supremacy (exact name hits
pinned); descriptive queries run `bm25text` and dense together and fuse by score, not by
rank (§3); relational questions ("who calls", "what breaks if") go to graph traversal
seeded by the retrieval hits. Graph expansion is targeted (§3: helps multi-definition
tasks, neutral for single-answer ones) and always labelled as a graph step with its edge
grade.

`context(task, budget_tokens, workspace?)` returns a structured pack, smallest first:
the anchor definitions (signature + doc + body for the top hits), their upstream callees
and downstream callers (signatures, call-site lines, edge grade), related tests (callers
classified `test`), applicable statements (only with Loom's status), similar code
(labelled `inferred`, from `SIMILAR_TO` and embedding similarity), each item with eid,
path:lines, generation/revision, retrieval provenance (channels + scores) and why it was
included. Packing is greedy by marginal value per token with per-section floors.

### 4.5 Vector backends (CPU first, CUDA optional)

`VectorBackend` in vorpal-ann: `CpuExact` (existing flat), `CpuVamana` (existing),
`CudaBruteForce` and `CudaCagra` (cuVS) behind a cargo feature `cuda`, never in the
default build; selected per (rows, batch, device) by a measured crossover persisted like
`ann.calib`; a daemon-side micro-batcher coalesces concurrent agents' queries. The CAGRA
proximity graph is an ANN artifact, never part of the knowledge graph.

Expected role (to be measured in milestone 5, not assumed): at project scale (10³–10⁵
rows) a single query is sub-millisecond on CPU and the GPU's value is **embedding
throughput** (document side); vector search on the GPU pays off for batches of
concurrent queries and for kernel-scale corpora (10⁶+ rows).

### 4.6 Embedding runtime

See decision D1 (§9). Whatever runs the model, vectors are addressed by content and
model identity, so the runtime can change without invalidating stored vectors of the same
model, and results are reproducible from the store.

## 5. Contracts (fixed from milestone 2 on)

- **Revision consistency:** an answer is computed from exactly one generation; it names
  that generation and its source revision; entities, edges, lexical hits and vectors in
  it all belong to that generation. Pinning a generation that is gone is an error.
- **Workspace isolation:** a query in workspace W reads W's generation only; nothing
  written by another workspace is reachable except content-addressed artifacts whose key
  requires the content.
- **Provenance:** every returned item carries its class (verified source / documented /
  Loom statement with status / inferred) and its retrieval path (channels, scores, graph
  steps with edge grades). Similarity never appears as a relation of the code graph.
- **Freshness:** a superseded entity is never returned as current; a statement without a
  status verdict is never returned as established.

## 6. Milestones and acceptance

1. Investigation + baseline — this document §1–§3; harness on this branch.
2. Semantic foundation — representations (§4.1), vector store (§4.2), `bm25text`
   channel, model runtime (D1), CPU exact search over the store. Accept: the taskeval
   numbers of §3's offline hybrid reproduced by the in-engine path (± noise), byte-equal
   vectors from the store across runs, store crash test.
3. Hybrid retrieval + MCP — planner, score fusion, targeted expansion, `context` (library
   + Vorpal MCP), budgeted packing. Accept: taskeval hybrid ≥ the offline arms; context
   pack evaluation (evidence recall within budget) on both task classes; MCP listing
   still < 12 KB.
4. Revision-aware indexing — `source.json`, pinning, per-workspace roots, overlay,
   fsync fix, GC with the store. Accept: crash/recovery tests, concurrent-workspace
   isolation tests, renames/deletions/merges, storage amplification measured.
5. GPU — cuVS backends, batching, adaptive selection. Accept: end-to-end latency and
   throughput under N concurrent agents, CPU vs GPU, with retrieval quality unchanged.
6. Deep knowledge — statements as nodes, tests/invariants relations, inferred summaries
   with basis. Accept: no statement without status delivered; stale summaries never
   served.
7. Loom — library integration (through the knowledge-layer session), per-copy roots,
   UI (provenance, freshness, retrieval paths). Accept: Loom suites + the UI checks.
8. Qualification — the full matrix of the brief, including agent task runs.

## 7. Limitations of milestone 1

- Commit subjects are post-hoc descriptions; labels are the code a commit changed, not
  every place an engineer would look. Absolute numbers are low by construction; the
  comparison between arms is the result.
- The knowledge class overlaps in wording with the code it describes (see §3.1).
- The offline arms ran on the GPU in Python (sentence-transformers); the in-engine path
  is milestone 2's acceptance.
- CodeRankEmbed through sentence-transformers fails with the current `transformers`
  (remote code calls a removed API); it is measured through Vorpal's own encoder path
  instead.

## 8. Reproduce

```sh
python3 evals/taskmine.py REPO --max 120 --out tasks.jsonl
VORPAL_TARGET=target/release python3 evals/taskeval.py run REPO tasks.jsonl WORK --configs lexical,learned
python3 evals/embed_arms.py WORK --tasks tasks.jsonl --model qwen3-emb-0.6b      # GPU venv
python3 evals/taskeval.py score WORK --tasks tasks.jsonl --extra WORK/extra-qwen3-emb-0.6b.jsonl
```

## 9. Decisions for the owner

**D1 — Embedding model and runtime.** Recommended: keep **CodeRankEmbed** as the default
model and Vorpal's own forward pass as the runtime (owned end to end, as
SEMANTIC_TIER.md decided), add an **optional CUDA path** for its GEMMs (cuBLAS loaded at
run time, so the default build has no CUDA dependency and the same binary uses the GPU
when present), and keep the model swappable through the vector store's model key.
Alternatives: (b) Qwen3-Embedding 0.6B through a new in-house decoder forward pass
(no measured gain, ~4× compute); (c) an external embedding provider process (Python /
TEI) — light for Vorpal, but a second runtime to install and pin.

**D2 — Embedded surface for the dense tier.** Recommended: embed the `code`
representation (leading comment + body, ≤ 512 tokens) for **every** definition, not only
referenced ones; keep the hashed `head` tier as the cheap lexical vector. This revises
SEMANTIC_TIER.md §2a for the dense tier on the evidence of §3 (descriptive queries), while
name-like queries keep name supremacy (D3).

**D3 — Change the default ranking for all users (public fork).** Recommended: add the
`bm25text` channel on by default, replace the BM25 self-probe gate by the query planner
(§4.4: identifier queries keep exact-name pinning; descriptive queries fuse `bm25text` +
dense by score), with the existing `xtask/labels` (name-like queries) as a **no-regression
gate** next to the task-level sets. This changes `vorpal search` results for everyone.

**D4 — cuVS now or when measured.** Recommended: implement the backend abstraction now
(CPU exact over the vector store), and the cuVS backends (brute force, CAGRA) in
milestone 5 behind a cargo feature `cuda`, built against NVIDIA's pip wheel (`libcuvs`),
default builds CPU-only; adopt for serving only where the concurrency/scale benchmark
shows an end-to-end gain. Alternative: build the cuVS backend first (milestone 2).

**D5 — Loom integration shape.** Recommended (agreed in principle with the knowledge-layer
session): per-agent-copy index roots seeded from main's (shared products and vectors),
built by Loom on fork and refreshed lazily before an agent's query; Vorpal's library
`context` used by Loom's `knowledge_context`. Needs a `CodeGraph` change in Loom, made by
or reviewed by that session.

## 10. Progress

### Milestone 2 — semantic foundation

- **`bm25text` tier (done, accepted):** `crates/index/src/textpostings.rs`, built at warm
  beside `postings.bin`, stamp-gated, verified source only. Rows = definitions carrying
  their own text (fields/enum members are part of their parent's text). Tokenizer =
  the measured one (parts + whole compound identifiers). Acceptance against the offline
  arm on the knowledge class (Loom b255c8c): concept MRR **0.551 [0.50,0.60]** in-engine
  vs 0.551 offline; subject MRR **0.686 [0.64,0.73]** vs 0.682. Also: HTML pages take the
  `//` comment family (their definitions are JavaScript), which feeds the dense surfaces
  too. The channel is computed and exposed (`Searcher::text_ranked`, eval arm `text`);
  it enters the default ranking with the planner (milestone 3, D3).
- **Content-addressed vector store (done, accepted):** `crates/index/src/vecstore.rs`,
  used by the dense fill. Partitions per (model, dim, numeric family); append-only
  checksummed segments; torn tails ignored and never appended into; fsync before use.
  End to end on Loom main (3 281 definitions, 1 739 covered, CPU encoder): first warm
  1 737 misses, 137.6 s; after editing one function body and re-indexing, the new
  generation's warm takes **1 738 rows from the store and embeds 1** — 2.7 s (≈50×).
  Since the CPU throughput GEMM is not bit-stable across thread counts, the store also
  makes rebuilt sidecars reproducible: a surface's first computed vector is reused.
- **D2 code surface, every definition (done, accepted):** `HeadDocCode` recipe under the
  `definitions` coverage rule. Loom main: 3 281 of 3 281 definitions (was 1 739),
  574 550 tokens. Dense channel in-engine — concept MRR **0.579 [0.53,0.63]** (was 0.559;
  offline CodeRankEmbed 0.606 [0.56,0.66]), subject **0.834 [0.80,0.87]** (was 0.782;
  offline 0.814). Production search still fuses it away (concept MRR 0.196, p50 1.8 s
  with the CPU rerank): milestone 3's planner.
- **D1 CUDA rung, first form (superseded in milestone 5 by the device-resident forward):** cuBLAS
  loaded at run time. Parity: min cosine 1.0000000 vs FixedOrder; run-to-run bitwise.
  Real fill (3 281 code surfaces, RTX 3080 under WSL): **138 s vs 194 s CPU (1.4×)** —
  only the six GEMMs per layer run on the device, with a host round trip each; attention,
  norms and the gate stay on the CPU. PyTorch runs the whole model ~10× faster on the
  same GPU, which is what milestone 5 closed.

### Milestone 3 — hybrid retrieval

- **Query planner in `Searcher::run` (done; D3 in effect for `vorpal search` and MCP
  `search`).** Exact names pinned (ordered by their own evidence); descriptive evidence
  fused by score — `cos + 0.3 · bm25text/max`, or the text score alone without a dense
  list; a name holding every query word adds the weight of the best text hit; the previous
  RRF fusion follows as the recall tail; no encoder rerank on planned rankings.
  `VORPAL_SEARCH_PLANNER=off` restores the old ranking. New channel `text` in every hit's
  provenance. A rank-fusion variant for the lexical case was measured and rejected
  (knowledge concept MRR 0.179 vs 0.551; gate NDCG 0.538 vs 0.648).
- **No-regression gate (xtask/labels/vorpal.json, 55 name-like queries), old → planner:**

  | config | NDCG@10 | MRR | recall@5 | mean latency |
  |---|---|---|---|---|
  | lexical (default) | 0.411 → **0.648** | 0.402 → **0.623** | 0.464 → **0.673** | 2.3 → 3.9 ms |
  | encoder (CodeRankEmbed, D2 sidecar) | 0.562 → **0.752** | 0.547 → **0.721** | 0.591 → **0.827** | 3.4 s → 0.36 s |

  Per class every class holds or improves except, in the lexical config, `conjunctive`
  recall@5 0.40 → 0.30 (its NDCG 0.257 → 0.309, MRR 0.240 → 0.350) and `exact` NDCG
  0.990 → 0.984 (MRR and recall unchanged at 1.0) — single-query moves in classes of 5
  and 8. Encoder `subset` MRR 0.774 → 0.702 is one query whose grade-2 label had ranked
  first and now follows its grade-3 label (NDCG 0.777 → 0.784, recall 0.786 → 0.857).
- **Unit suite `retrieval_eval` re-pinned** (paraphrase 0/8 → 1/22, sparse-name 0/6 →
  2/41, conjunctive 2/66 → 2/100; all other classes unchanged). `vorpal-index` +
  `vorpal-mcp`: 64 suites, 248 tests passed.
- **Task-level, production `vorpal search` on the lexical default:** knowledge class
  concept MRR 0.035 → **0.551 [0.50,0.60]**, subject 0.186 → **0.686 [0.64,0.73]**,
  p50 3.2 ms. old → planner, lexical default, MRR [95 % CI] and file@5 —
  vcs-lab (n 85) 0.013 → **0.150 [0.10,0.21]**, file@5 0.26 → 0.67; Loom (n 111) 0.092 →
  **0.229 [0.17,0.29]**, 0.37 → 0.78; Vorpal (n 113) 0.025 → **0.172 [0.12,0.23]**,
  0.17 → 0.68.
- **Independent concept questions** (written by the Loom knowledge-layer session for this
  purpose, worded away from the statements' text; Loom tests/eval/knowledge-retrieval.jsonl
  at c042356, 111 questions with a code node): old ranking MRR 0.023 [0.01,0.04];
  planner lexical **0.200 [0.14,0.26]** (hit@5 0.26); CodeRankEmbed dense alone 0.257;
  planner hybrid (encoder config) **0.299 [0.23,0.37]** (hit@5 0.42, file@5 0.75) — the
  hybrid beats either half, as in milestone 1. On the next Loom revision the vector store
  served 3 288 of 3 321 rows (33 embedded, fill 2.9 s).
- **Fields with callable values are definitions** (`onScroll = () => {…}`: JavaScript
  class-body and object-literal methods, which the extractor models as fields): text tier,
  dense coverage and eval labels. Found through 3 unresolved questions of the set above.
- **Query embedding 413 → 74 ms (same bits):** the fixed-order GEMM is weight-stationary
  and runs its eight lanes as one hardware FMA register (x86-64 AVX+FMA, runtime-detected);
  an embedding digest is identical for the old kernel, the new one, and one thread.
- **Context assembly (done):** `crates/index/src/context.rs` — `Searcher::context` and
  `vorpal_index::context_pack` (the library entry for Loom's context tool); in MCP a mode
  of `search` (`budget` in tokens), not a new tool: the brief prefers consolidation, and the
  tool listing's 12 000-byte gate had 4 bytes of room. Anchors = planner hits (20 + one per
  200 budget tokens); around the five strongest, callers (grade ≥ constrained), callees
  (exact first, then least-used — specific helpers, not ubiquitous utilities), tests and
  MinHash near-clones; signature lines first by value, then source upgrades.
  **Evidence recall** (share of a commit's changed definitions anywhere in the pack),
  lexical config, vs filling the same budget with ranked hits and their bodies:

  | budget | Loom context / fill | vcs-lab context / fill |
  |---|---|---|
  | 2 000 | **0.500** / 0.250 | **0.351** / 0.169 |
  | 4 000 | **0.518** / 0.321 | **0.355** / 0.222 |
  | 8 000 | **0.547** / 0.401 | **0.387** / 0.305 |

  At 2 000 tokens the pack holds more of the evidence than ranked bodies at 8 000.
  Attribution (ablation `VORPAL_CONTEXT_EXPAND=off`): signature-first packing of more
  anchors gives most of it; the graph expansion adds 0.06–0.09 on Loom, 0.01–0.02 on
  vcs-lab. Caveat: at small budgets many items are signature lines (locating, not reading).
- **With the encoder (measured 2026-12-20, main 680bfd5b):** the same commit tasks, asked
  at each parent revision, once with the lexical default and once with CodeRankEmbed
  (encoder config, CUDA), paired per task; 95 % bootstrap intervals of the difference.
  Search is `vorpal search` (MRR); context is evidence recall of the pack as above.

  | | Loom (n 112) | vcs-lab (n 85) | Vorpal (n 113) |
  |---|---|---|---|
  | search MRR, lexical → encoder | 0.225 → **0.272** (+0.047 [+0.003, +0.090]) | 0.150 → 0.146 (−0.004 [−0.046, +0.040]) | 0.172 → 0.191 (+0.018 [−0.015, +0.051]) |
  | context @ 2 000 | 0.490 → 0.532 (+0.042 [−0.006, +0.093]) | 0.343 → 0.380 (+0.037 [−0.039, +0.111]) | 0.453 → 0.439 (−0.014 [−0.077, +0.046]) |
  | context @ 4 000 | 0.507 → 0.539 (+0.031 [−0.017, +0.081]) | 0.354 → 0.423 (+0.068 [−0.002, +0.137]) | 0.473 → 0.499 (+0.025 [−0.033, +0.083]) |
  | context @ 8 000 | 0.535 → **0.589** (+0.054 [+0.002, +0.110]) | 0.386 → **0.497** (+0.111 [+0.038, +0.186]) | 0.515 → 0.545 (+0.030 [−0.021, +0.081]) |

  The lexical numbers reproduce milestone 3's on today's code (MRR 0.225 / 0.150 / 0.172;
  context @ 2 000 0.490 / 0.343). The encoder helps or holds almost everywhere, by small
  amounts: clearly on Loom's search and on the larger packs, where the dense channel's
  anchors bring in code the subject's words don't name; within noise elsewhere, and never
  clearly worse. It costs the model and a GPU (or 0.3 s per query on the CPU, §10
  milestone 8); the lexical default stays the default, the encoder an opt-in that pays at
  larger budgets. Statements in the pack: Loom's `knowledge_context` joins them with
  Vorpal's code pack (milestones 6 and 7).

### Milestone 4 — revision-aware indexing

- **Durable publication (done):** `commit_generation` fsyncs every staged artifact and
  directory before the rename into `gen/`, syncs `gen/` after it, and syncs the root after
  the `CURRENT` swap (Unix; Windows syncs files, NTFS journals directory entries). Cost on
  this repository (25 k definitions): cold index 1.81 s of 20.3 s; incremental 0.09 s of
  0.23 s (unchanged buckets are hard links to already-durable inodes). **Open:** a
  power-cut test (QEMU, as vcs-lab's campaigns do) — an in-process test cannot prove it.
- **Reuse by content, not by timestamp (done):** a cached product whose file has another
  mtime but the same bytes is re-stamped and replayed. A full copy of this repository with
  every mtime changed: 19.7 s → 3.2 s, 0 of 2 047 files parsed, and the same generation id
  as a scratch build.
- **Per-workspace roots (done):** `vorpal index --seed-from ROOT` / `seed_index_root`
  hard-links a root's current, immutable generation into a new root. The seed is never
  changed through it (tests/workspace_seed.rs).
- **Revision identity (done):** `source.rs`. `vorpal index --revision R [--workspace W]
  [--dirty]` (`build_index_from`) records the source against the generation that very
  build committed; context packs and MCP results carry it as `source`; an unlabelled
  rebuild answers "unknown". A `SourcePin` (generation and/or clean revision) is checked on
  the opened handle and refuses a mismatch (`context_pack_pinned`, `search_report_pinned`).
  The record is `sources.json` in the root rather than §4.3's per-generation `source.json`:
  a generation id is a function of content, and a revert must stay one generation.
- **Contract tests** (tests/revision_contracts.rs): labels and pins; six workspaces edited
  concurrently with identical wording never see each other's uncommitted code; a deleted
  and a renamed definition are never current, also while the tiers are still the carried
  ones.
- **Cost per workspace** (release build, lexical tiers, seeded from main):

  | repository | first index + warm | one real edit: index + warm | disk per workspace |
  |---|---|---|---|
  | Loom (3.3 k definitions) | 1.5 + 0.45 s | 0.39 + 0.44 s | 17–29 MB |
  | this one (25 k definitions) | 3.4–4.2 + 2.2–2.5 s | 0.65 + 2.2 s | 445 MB (main: 970 MB) |

  Most of the 445 MB are product packs rewritten because each product stores its file's
  mtime, which a fresh copy changes; a copy that keeps mtimes would share them.
- **Decision — no per-workspace vector overlay (revises §4.3).** A complete generation per
  workspace costs under a second per edit at Loom's size and keeps the simpler guarantee: a
  query reads exactly one immutable generation, with no base/delta merge to get wrong. The
  embedding work, the only expensive part, is already shared through the vector store. To be
  revisited if a kernel-size tree has to serve many workspaces.
- **Closed later:** the power-cut test (milestone 8); garbage collection of the vector store,
  which grew by about 3.1 KB per new definition text (116 revisions of this repository hold
  22 549 texts, ~70 MB), is now a size limit with least-recently-used segments dropped
  (milestone 8); the workspace lifecycle in Loom (`close_index`, milestone 8).

### Milestone 5 — GPU

- **Vector search, measured before integrating (D4).** `crates/ann/examples/
  vector_backend_bench.rs` (the production int8 scan + f16 rescore, 64 cores) against
  `evals/cuvs_bench.py` (cuVS 26.12, float16, RTX 3080 shared with the display), top 50,
  host↔device copies included. 33 139 real CodeRankEmbed rows; the larger sets repeat
  them with small noise, which clusters near-duplicates and is hard on CAGRA, so its
  recall there is indicative only.

  | rows | backend | one query p50 | 64 at once | recall@10 | build |
  |---|---|---|---|---|---|
  | 25 k | CPU (today) | 1.6 ms | 7.9 ms | 1.000 | — |
  | | cuVS brute force | 0.5 ms | 1.3 ms | 1.000 | 0 s |
  | | cuVS CAGRA | 2.5 ms | 3.2 ms | 0.997 | 1.6 s |
  | 250 k | CPU | 9.4 ms | 226 ms | 1.000 | — |
  | | cuVS brute force | 1.0 ms | 4.2 ms | 1.000 | 0 s |
  | | cuVS CAGRA | 2.4 ms | 3.1 ms | 0.908 | 3.1 s |
  | 1 M | CPU | 19.9 ms | 837 ms | 1.000 | — |
  | | cuVS brute force | 3.3 ms | 13.5 ms | 1.000 | 0 s |
  | | cuVS CAGRA | 2.4 ms | 3.1 ms | 0.549 | 9.7 s |

  **Reading.** At project size (3–25 k rows) the scan is 1–2 ms of a semantic query whose
  embedding takes 74 ms on the CPU: a GPU scan would save about 1 % end to end. The GPU
  wins clearly from a few hundred thousand rows with many queries in flight, and there
  exact brute force is the better backend: full recall, no build, cheap to refresh after
  an edit. CAGRA pays only near a million rows under high concurrency, and would need its
  search parameters tuned for recall on real data first. The GPU's leverage at today's
  sizes is the ENCODER (query embedding and fills), i.e. the device-resident forward left
  open under D1.

- **Decision (2026-12-16):** the encoder on the GPU first; cuVS exact (brute-force) search
  follows once an index reaches a few hundred thousand definitions.
- **Device-resident forward (done): `encoder/forward_cuda.rs` + `forward_cuda.cu`.** The
  whole model runs on the device: token ids in, CLS rows out. A batch is ordered by length
  and cut into parts of 12 288 tokens; projections and norms run over packed token rows,
  attention as strided-batched SGEMMs over groups of similar length with the padding masked
  in the softmax. cuBLAS does the products, seven small kernels compiled by NVRTC when the
  device is opened do the rest. Everything is still loaded at run time (driver, runtime,
  cuBLAS, NVRTC); a missing library, a failed allocation or a fault names its reason and
  the batch runs on the CPU. 547 MB resident, 0.6 s to open. It replaces the GEMM-only rung.

  Parity: cosine 1.0000000 against the fixed-order CPU forward on 108 texts of up to 1 700
  characters, run-to-run bitwise on one handle (`tests/encoder.rs`). On the independent question
  set (111 questions, Loom at c0423561) the ranking metrics of the dense channel and of the
  final ranking are the same to three digits with CPU rows, GPU rows, and GPU queries
  (MRR 0.299, recall@10 0.532).

  | RTX 3080 shared with a display, WSL | CPU (AVX2) | first CUDA rung | whole forward |
  |---|---|---|---|
  | fill Loom, 3 319 new texts, 583 k tokens | 246 s (194 s on 2026-12-16) | 138 s | **11.2 s** |
  | fill this repository, 21 710 new texts | — | — | **69.9 s** |
  | one semantic query end to end, p50 | 397 ms | — | **54 ms** |
  | one query's embedding | 74 ms (quiet machine) | — | **2.4 ms** |

  The machine was doing other work during these runs (load 3 to 34); the quiet-machine
  run is below (2026-12-19).
- **Queries on the device are opt-in: `VORPAL_QUERY_ENCODER=device`**, for a long-lived
  server. The default stays the fixed-order CPU forward: the same bits on every machine, and
  no 0.6 s device open or 0.5 GB of device memory for a one-shot command.
- **One query encoder per machine (built 2026-12-21): `vorpal serve-encoder`.** Every
  process with `device` opens its own CUDA context and keeps the model's f32 weights
  resident, about 820 MiB each: six agents, each with its own `vorpal mcp`, held 4.9 GB of
  the RTX 3080's 10. `vorpal_ann::encoder::shared` serves one copy over a Unix socket
  (`VORPAL_ENCODER_SOCKET`, else `$VORPAL_HOME/encoder.sock`, owner-only); clients set
  `VORPAL_QUERY_ENCODER=shared` and send the query text with their model's identity, which
  the server must hold or it refuses. Their queries meet in the server's combiner, so
  agents share forwards. Whenever the server cannot answer, the client embeds fixed-order
  on the CPU and says so once on stderr. Six client processes, 60 queries each, at once
  (`crates/ann/examples/query_client.rs`):

  | each process | device memory | p50 per query |
  |---|---|---|
  | `device`, its own copy | +4 927 MiB | 17.5–18.9 ms |
  | CPU (default) | 0 | 112–126 ms |
  | `shared`, one server | +821 MiB (the server) | 7.1–7.5 ms |

  A client's host memory: an f16 model's weights are converted to f32 at their first use,
  not at open (shapes are checked from the safetensors table), so a process whose queries
  the server answers holds the tokenizer and an untouched mapping: 11 MB resident against
  815 MB for a client that embeds on the CPU, 1.3 GB with its own device. A fallback to the
  CPU converts them then. Document fills go through the server too: with `shared`, a
  fill (a `__warm-ann` child, or any builder) sends its batches there while the server
  answers, and continues on its own rung if it stops. The rows are the same computation,
  byte for byte: a fill of Vorpal's own `crates/` (9 758 rows) wrote an identical
  `ann.dense` either way, recorded as `shared cuda-forward`; on its own the child added
  979 MiB on the device and took 11.0 s (most of it opening the device), through the
  server 22 MiB and 2.2 s. Tests: `crates/ann/tests/shared_encoder.rs`
  (CPU fallback bit for bit, served vectors equal the server's device ones, 16 concurrent
  clients, another model refused), gated on the model and CUDA.
- **One model per process (done): `CodeEncoder::open_shared`.** Every open index used to
  hold its own encoder, ≈ 0.5 GB of memory each and again on the device; with one index per
  workspace (D5) that multiplies. Handles on the same model directory now share one, found
  by path plus the files' lengths and times, so replacing a model opens the new one.
- **Not measured (left, §11):** the `wgpu` rung is still tried before CUDA. Where both open, the CUDA forward
  should be the faster one (no host round trips), but this machine has no `wgpu` adapter to
  measure that on.
- **cuVS exact search (built 2026-12-21; the owner revised the deferral: larger projects and
  many agents' indexes are expected).** `vorpal_ann::cuvs` loads `libcuvs_c` at run time
  (`VORPAL_CUVS_LIB_DIR`); no build needs CUDA. A sidecar's f16 rows go to the device once,
  keyed by their content, so agents' copies seeded from one root share one device copy
  (`VORPAL_CUVS_MAX_MB`, default 4096, least recently used first). A query sends its f16
  vector and, under a filter, a bitmap of admitted rows; the exact top `4 × pool` comes back
  and is rescored on the host by the CPU path's own law, so scores and order are the CPU's;
  only the candidates differ (all of the exact top, against the int8 scan's approximation).
  Concurrent queries are combined: whoever holds the device answers every queued query in
  one call. `VORPAL_VECTOR_BACKEND` = `cpu` (default) | `cuvs` | `auto` (from 25 000 rows).
  Per query, the dense scan alone (`examples/cuvs_crossover.rs`, synthetic rows):

  | rows | 1 at a time, CPU → GPU | 16 at once, CPU → GPU |
  |---|---|---|
  | 25 000 | 1.55 → 0.48 ms | 2.58 → 1.07 ms |
  | 100 000 | 4.81 → 0.73 ms | 23.4 → 3.1 ms |
  | 250 000 | 10.9 → 1.2 ms | 61.0 → 4.1 ms (p90 189 → 26) |

  End to end (`crates/index/examples/agents_bench.rs`: each agent its own root seeded from
  one, the production ranking with the encoder, queries embedded on the same GPU; Vorpal
  itself, then subsets of the Linux kernel), per query p50, first without and then with the
  GPU worker below (2026-12-21, both builds run back to back):

  | dense rows | 1 agent, CPU → GPU | 16 agents, CPU → GPU | 16 agents, queries/s |
  |---|---|---|---|
  | 25 530, before | 14.4 → 10.9 ms | 40 → 119 ms | 253 → 132 |
  | 25 530, worker | 13.9 → 11.2 ms | 35 → 35 ms (p90 110 → 84) | 282 → 339 |
  | 107 883, before | 16.6 → 13.7 ms | 51 → 97 ms | 298 → 165 |
  | 107 883, worker | 17.0 → 9.5 ms | 41 → 26 ms | 363 → 595 |
  | 515 629, before | 53.9 → 18.9 ms | 398 → 109 ms | 39 → 138 |
  | 515 629, worker | 54.5 → 18.2 ms | 414 → 61 ms | 39 → 235 |

  (An earlier run of the same bench, on another day, had the CPU at 272 ms on 515 629 rows
  and 16 agents; both builds measured 395–414 ms here, so the machine differed, not the
  code.)

  **The GPU worker (`crates/ann/src/gpu.rs`).** Without it the GPU path levelled off at
  about 130–170 queries a second at every size: each query's embedding ran alone under the
  encoder's lock, and cuVS's kernels interleaved with the encoder's, a stream of searches
  slowing a forward about fourfold (2.3 → 8.9 ms, `examples/gpu_contention.rs`). Now both
  kinds of device work go through a combiner: whoever reaches the device next runs every
  waiting request of its kind as one batch (up to 32 query embeddings in one forward, up to
  64 searches in one cuVS call), and each batch holds a process-wide device turn, so the
  encoder's and cuVS's batches follow one another. No thread is spawned; the callers take
  turns as the worker. A document batch takes one turn per part, so indexing lets searches
  in between. A batched query's embedding differs from a lone one's only in the GEMMs'
  summation order, the doc side's parity bound. With the ceiling lifted, `auto` starts at
  25 000 rows (it was 100 000), where the GPU ties the CPU under 16 agents and wins alone.
  Before the worker, cuVS on its own non-blocking stream and a workspace pool; neither changed
  the ceiling. Tests: `crates/ann/tests/cuvs.rs` (exact top, bitmaps, concurrent callers)
  and `dense::gpu_tests` (the sidecar's GPU answer against an exact scan and the CPU's
  head), run where cuVS loads, skipped elsewhere; CI has no GPU.
- **The CUDA encoder compiles its kernels to machine code (found on the way).** NVRTC made
  PTX, which a driver older than NVRTC refuses ("unsupported toolchain"): pip's CUDA 13.5
  libraries next to a 13.1 driver here. Machine code for the device's architecture loads on
  any driver of the major version; PTX stays the fallback.

### Milestone 6 — deep knowledge, as narrowed

- **Decided by the owner (2026-12-19):** statements as nodes in Vorpal and model-written
  summaries are dropped. Loom is the only writer of statements and already joins them with
  Vorpal's code in `knowledge_context`; a second store in Vorpal would duplicate it, and a
  summary is one more unverified text to keep fresh. §4.1's `summary` unit is not built.
- **Test links (done 2026-12-19):** `vorpal_index::tests_for` walks a definition's callers back
  to test code; context packs carry `test` items, MCP `graph` has `relation: "tests"`.
  Measured against coverage (`docs/TEST_LINKS.md`): at 3 calls back a right test is named for
  57% of 952 Rust functions (precision of the nearest 0.88) and 70% of 470 JavaScript functions
  (0.82). Calls the graph didn't see were the main loss; fixing them raised the Rust figure
  from 44%: package and crate names bind to their source, grouped Rust `use` lists, and calls
  inside Rust expression macros (`assert_eq!`, `vec!`, `matches!`, …), see
  `docs/CALL_EVIDENCE.md`.
- **Related code (2026-12-22, asked for by the owner):** `vorpal_index::related` finds the
  definitions of other files that resemble one, though nothing links them: a counterpart in another
  language, a second implementation of a rule. Context packs carry up to 5 as `related` items for a
  definition the caller names (8 in all for several), as signatures below every call and test; MCP
  `graph` has `relation: "related"` (near-clones included). They are computed for the question from
  the text tier, with the definition's own text as the query; its stored vector helps to order them.
  No encoder runs and nothing is stored. §4.5 stands: resemblance is no edge of the graph.
  - Why on demand and not a stored neighbour graph: exact neighbours cost milliseconds; CAGRA's
    edges (degree 16) are true top-16 neighbours only 50 to 57% of the time, and about 6% of them
    change when it is rebuilt on the same rows.
  - Measured on Loom: of the definitions in other files that agents cited as evidence for a
    statement about a definition (248 of them), 5 related items add 0.23 of recall to what the graph
    links (95% interval 0.18 to 0.27). Of the related items, 12 to 13% changed in the same step as
    the definition at some time on Loom, vcs-lab and this repository; of random definitions, 0.1 to
    0.9%.
  - A candidate needs a fifth of the definition's own BM25 score. The floor was set on Loom and
    vcs-lab and held here. What the vectors alone brought up was right 0 to 10% of the time and is
    left out.
  - Cost: 1.5 to 2.1 ms per definition there, 5.6 ms here with the grammars. No caller, callee or
    test left a pack for them; at 600 tokens 13 to 16% of the other items lost their source to a
    signature, at 1,500 tokens 6 to 9%.
  - Not measured: whether agents do better work with them.
- **Invariants of neighbouring code (in Loom):** statements are Loom's (the split of
  2026-12-16), so the relation lives there. `knowledge_context` brings statements about the
  named definitions and about their callers and callees one hop away, binding ones
  (invariant, constraint, decision, requirement at `documented` or higher) weighted first;
  `knowledge_impact` follows callers two hops over edges not guessed by name; a landing asks
  about statements one hop away from what it changed. Since 2026-12-20 (Loom 7d1e16c) both the
  context and an agent's start prompt also bring binding statements two and three calls away,
  over calls not guessed by name, nearer first, each with its chain ("through h, which calls g,
  which calls f"). Vorpal needed nothing new for it.

### Milestones 6 and 7 — recorded knowledge, Loom

- **An index for every agent's copy and one context tool in Loom (live 2026-12-17).** Loom's
  `knowledge_context` answers from the agent's own copy, uncommitted edits included, through
  `seed_index_root`, `build_index_from` and `context_pack_for` (`ContextFocus`: definitions,
  files, words). After an edit the index follows in 0.8 s on Loom and 2.9 s on this
  repository; an answer takes 2 to 20 ms.
- **Named definitions are packed first, source before anything around them,** cut at a line to an
  equal share of the budget where they don't all fit. Before, smaller neighbours could take the
  room and leave the definition asked for as a signature.
- **Recorded statements lead to code better than the question's words do.** Loom ranks the
  statements that match a question and puts the definitions the first 7 are about ahead of the
  hits for its words. Measured on its own code, lexical tiers only, statements ranked by BM25
  alone (Loom adds a learned tier), counting questions whose definition is in the first 10:

  | questions | n | words | statements first, then words | difference, 95 % interval |
  |---|---|---|---|---|
  | written from the statements | 111 | 41 | 75 | +0.22 to +0.40 |
  | commit messages, asked of code and statements as they were before the commit | 49 | 21 | 29 | +0.06 to +0.29 |

  The first set favours the route by construction; the second doesn't, and the gain holds at
  about half the size. Limits: one repository, 49 commits of one week, and code that is
  unusually well covered (a statement is about the changed code in 43 of the 49).

### Milestone 8 — production qualification

- **Several workspaces at once (done):** up to 16 simulated agents, each with its own index of a
  3 069-file project (21 697 definitions), editing and asking without pause. Every question was
  answered, none with another workspace's code. What it found here:
  - **The warm's BM25 self-probe runs in parallel.** Its 512 searches ran one after the other,
    2 s of a 3 s refresh. Verdict, evidence line and every file of the index are the same bytes
    (two corpora compared); a warm takes 1.0 s instead of 2.5 s there, 0.6 s instead of 1.1 s on
    this repository's crates.
  - **The process keeps one open index per root.** A newer generation replaces the one before
    it, and `close_index` closes a root whose workspace has ended. Before, up to eight stayed
    open whoever still needed them.
  - **Embedding Vorpal in a debug build needs `debug-assertions = false` for its crates.**
    `vorpal-core` checks on every adopted node that it belongs to the tree, by walking up to the
    root: 109 s instead of 2 s for a 6.8 MB source file. Release builds never had it.
  - **A long-lived host needs an allocator that returns memory.** With glibc's, 100 MB were in
    use and 2 GB held after eight agents; with jemalloc, as Vorpal's own binaries have it, the
    process settles at 0.4 GB.
- **Power cuts (done): `evals/powercut`.** In a VM, the disk is frozen without flushing at every
  fsync and around every rename of first builds, edits, added, removed and renamed files, warms
  and seeded copies, and checked as a power cut there would leave it: `CURRENT` names the last
  acknowledged generation or the next one, every file of it is byte-identical to an undisturbed
  build, a search answers from it, and the next index and warm end at exactly an undisturbed
  index. 1 179 cuts, none with damage; 80 kills of the whole VM at random moments, all survived.
  Two controls show that the test sees what it should: without syncs 305 cuts lose acknowledged
  work; with only directory syncs up to 119 files of a generation are damaged. The VM must not
  write back dirty pages by itself, or the checks' own duration hides a missing sync.
  Not covered: a disk that loses what it has acknowledged, and the vector store, whose torn and
  corrupt records are unit-tested.
- **The vector store has a limit (done):** 4 GiB over all models and numeric families, about
  1.3 million texts (`VORPAL_VECTOR_STORE_MAX_MB`, 0 for none). Past it, whole segments go, the
  one unused for longest first; a segment counts as used when a row of it is read or written, so
  the stable code of live projects stays. Segments roll at 64 MiB instead of 1 GiB to make that
  grain useful. What is dropped costs its embedding again if its text comes back.
- **Appends no longer read the store again (found on the way):** every batch of 256 re-read and
  checked all segments under the lock, 0.25 s per batch at 84 000 rows and growing with the
  store; a writer now reads only what others added since its last look: 0.5 ms at any size.
- **Quiet-machine timings (2026-12-19, milestone 8).** Load 1.3 at the start, no agents
  running, Vorpal main 1c77624a plus the head cap below; same RTX 3080, same Loom revision
  c0423561 (3,860 definitions, 686 k tokens after the cap):

  | | CPU (AVX2) | whole forward on CUDA |
  |---|---|---|
  | fill Loom | 261 s | **11.8 s** |
  | fill this repository, 25,530 definitions, 3.9 M tokens | — | **62.8 s** |
  | one semantic query end to end, p50 / p90 | 349 / 387 ms | **44 / 63 ms** (query on the device) |

  The CPU fill, with no other work on the machine, is no faster than under load (246 s on
  2026-12-17 for fewer texts): it is compute-bound on all cores either way. A query
  embedded on the CPU accounts for about 300 ms of the 349: the ranking channels take
  15 ms once the query is embedded on the device.
- **Over-long heads (fixed 2026-12-19).** The first quiet run showed Loom's GPU fill at
  149 s for 11.5 s of device work. `SURFACE_TOKEN_CAP` (398 tokens) cut only the doc and
  code text after a definition's head; a definition that is one line of minified or
  generated code is all head (its signature is the line), and stayed up to the model's
  2,048 tokens. The CUDA forward takes sequences of up to 1,024 tokens, so a batch of 256
  holding one such surface ran wholly on the CPU: 14 definitions of 3,860 (bundled
  Markdown and highlighting libraries, a base64 wasm blob) sent 6 of 15 batches there. The
  head is now cut to the cap as well. On Loom's 111 questions the final ranking is
  unchanged to three digits; the dense channel's recall over the whole list rose from
  0.766 to 0.775. Sidecars filled before keep those few rows until their definitions change.
- **macOS (2026-12-19):** the whole workspace passes on macOS 15 (`.github/workflows/macos.yml`,
  manual), with the tests' temp directory on a physical path (macOS's `/var` is a symlink, and
  C++ macro recovery refuses redirected source roots).

## 11. Left, deferred, dropped (2026-12-20)

- **Built since:** cuVS exact search, opt-in (§10 milestone 5, 2026-12-21). CAGRA stays out:
  it only pays near a million rows and lost recall there.
- **Built since:** one query encoder per machine, `vorpal serve-encoder` (§10 milestone 5,
  2026-12-21).
- **Built since:** the GPU worker batching query embeddings and searches on one device
  (§10 milestone 5, 2026-12-21): 16 agents on 515 629 rows at 235 queries a second, from 138.
- **Built since:** f16 weights converted at first use (a client of the shared server stays at
  11 MB), and document fills sent to the shared server (2026-12-21).
- **Changed by decision (2026-12-22):** the encoder is on by default wherever it is installed:
  with no global `encoder.dir`, the installed model is selected (f32 before f16), and
  `vorpal disable` writes `off`. Since the same day the `vorpal` binary downloads the f32
  weights in the background when the encoder is wanted and none is installed or selected
  (`crates/index/src/autoinstall.rs`: opt-outs `vorpal disable`, `VORPAL_AUTO_DOWNLOAD=0`, CI;
  libraries, bindings and hosts never download unasked). Queries and fills go
  to a running `vorpal serve-encoder` without `VORPAL_QUERY_ENCODER=shared`, silently falling
  back to the CPU when none answers. The milestone 3 and 8 cost case for the lexical default
  (a model per process, 0.3 s CPU queries) no longer holds once one server holds the model.
- **Dropped by decision:** statements as nodes and model-written summaries (milestone 6);
  calls through shared global objects in JavaScript, which only one project used
  (`docs/CALL_EVIDENCE.md`).
- **Measured since:** the commit-history task numbers and context-pack evidence recall with
  the encoder on (§10 milestone 3, 2026-12-20).
- **Not measured:** whether `wgpu` or CUDA should be tried
  first where both open (no `wgpu` adapter on the measuring machine: under WSL2 the GPU is
  reached through CUDA and Direct3D 12 only, and Ubuntu's Mesa has no Vulkan-on-D3D12
  driver); real agents' task
  outcomes with and without the context tool (milestone 8 ran simulated agents; in Loom, agents
  seldom call the tool unasked, which is Loom's to address).
- **Known limits, addressed 2026-12-22 (`docs/CALL_EVIDENCE.md`):** tracked files a `.gitignore`
  excludes are indexed (zod +10,017 call links); ES files that only export are modules; other
  macros' arguments parse when they are expressions; a name an HTML page's scripts import from
  two sources binds in each script to that script's import.
  Names a dynamic `import()` binds are imports since 2026-12-22 (Vite +11 call links, zod +28),
  and so are names destructured from `Promise.all([import(…), …])`, by position (Vite +4).
- **Fixed 2026-12-22 (`docs/CALL_EVIDENCE.md`):** a call on a JavaScript built-in object
  (`Promise.all`, `Array.from`, `Object.keys`, `Number.isInteger`, …) no longer binds to a
  project function of the same name, unless the file imports or defines that object itself
  (a polyfill). Calls through `window.` and `globalThis.` are not affected. 439 call links
  went across eight measured projects, all wrong; none was gained or moved.
