#!/usr/bin/env python3
"""cuVS side of the vector-backend comparison (docs/wip/SEMANTIC_ENGINE.md milestone 5).

  cuvs_bench.py prepare OUT_DIR ROWS NPY [NPY ...]   real vectors; beyond them, noisy repeats
  cuvs_bench.py run OUT_DIR ROWS[,ROWS..] TAKE       after the CPU example wrote OUT_DIR/cpu.*

Times include copying the queries to the device and the results back. Data is float16 on
the device. Recall@10 is against exact float32 inner product.
"""
import os
import sys
import time

import numpy as np


def prepare(out, rows, files):
    real = np.unique(np.concatenate([np.load(f) for f in files]).astype(np.float32), axis=0)
    rng = np.random.default_rng(5)
    rng.shuffle(real)
    norm = lambda m: m / np.linalg.norm(m, axis=1, keepdims=True)
    queries, real = norm(real[:1024]), norm(real[1024:])
    queries.tofile(f"{out}/queries.f32")
    with open(f"{out}/base.f32", "wb") as f:
        real[:rows].tofile(f)
        done = len(real)
        while done < rows:
            part = real[: rows - done]
            noise = rng.standard_normal(part.shape, dtype=np.float32) * (0.35 / part.shape[1] ** 0.5)
            norm(part + noise).astype(np.float32).tofile(f)
            done += len(part)
    print(f"{len(real)} real rows, {len(queries)} queries, dim {real.shape[1]}")


def run(out, sizes, take, dim=768):
    import cupy as cp
    from cuvs.neighbors import brute_force, cagra

    q = np.fromfile(f"{out}/queries.f32", np.float32).reshape(-1, dim)
    qh = q.astype(np.float16)
    sync = cp.cuda.Device().synchronize
    for rows in sizes:
        base = np.fromfile(f"{out}/base.f32", np.float32, count=rows * dim).reshape(-1, dim)
        x = cp.asarray(base.astype(np.float16))
        truth = np.zeros((len(q), 10), np.int64)
        qd = cp.asarray(q)
        for i in range(0, len(q), 64):
            s = cp.zeros((min(64, len(q) - i), rows), cp.float32)
            for j in range(0, rows, 50000):
                s[:, j : j + 50000] = qd[i : i + 64] @ x[j : j + 50000].astype(cp.float32).T
            truth[i : i + 64] = cp.asnumpy(cp.argpartition(-s, 10, axis=1)[:, :10])
            del s
        recall = lambda ids: np.mean([len(set(a[:10]) & set(b)) / 10 for a, b in zip(ids, truth)])
        cpu = f"{out}/cpu.{rows}"
        if os.path.exists(cpu):
            print(f"rows {rows}: cpu recall@10 {recall(np.fromfile(cpu, np.uint32).reshape(-1, 10)):.4f}")

        def timed(name, search):
            for b in (1, 64, 256):
                search(qh[:b])
            alone = []
            for i in range(200):
                t = time.perf_counter(); search(qh[i : i + 1]); alone.append(1e3 * (time.perf_counter() - t))
            alone.sort()
            line = f"{name} rows {rows}: alone p50 {alone[100]:.2f} ms p99 {alone[198]:.2f} ms"
            for b in (64, 256):
                t = time.perf_counter()
                for i in range(0, 4 * b, b):
                    search(qh[i : i + b])
                s = time.perf_counter() - t
                line += f"; batch {b} {4 * b / s:.0f} q/s ({s / 4 * 1e3:.1f} ms/batch)"
            ids = np.concatenate([search(qh[i : i + 256]) for i in range(0, len(qh), 256)])
            print(f"{line}; recall@10 {recall(ids):.4f}", flush=True)

        t = time.perf_counter(); bf = brute_force.build(x, metric="inner_product"); sync(); t = time.perf_counter() - t
        print(f"brute force rows {rows}: build {t:.2f} s")
        timed("brute force", lambda v: cp.asnumpy(cp.asarray(brute_force.search(bf, cp.asarray(v), take)[1])))
        del bf
        try:
            t = time.perf_counter(); g = cagra.build(cagra.IndexParams(metric="inner_product"), x); sync(); t = time.perf_counter() - t
            print(f"cagra rows {rows}: build {t:.2f} s")
            p = cagra.SearchParams(itopk_size=max(64, (take + 31) // 32 * 32))
            timed("cagra", lambda v: cp.asnumpy(cp.asarray(cagra.search(p, g, cp.asarray(v), take)[1])))
            del g
        except Exception as e:
            print(f"cagra rows {rows}: failed: {str(e).splitlines()[0][:200]}")
        del x, qd
        cp.get_default_memory_pool().free_all_blocks()


if __name__ == "__main__":
    if sys.argv[1] == "prepare":
        prepare(sys.argv[2], int(sys.argv[3]), sys.argv[4:])
    else:
        run(sys.argv[2], [int(r) for r in sys.argv[3].split(",")], int(sys.argv[4]))
