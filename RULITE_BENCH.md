# Optional rullite snapshot backend — bench report

**Status: experimental, opt-in (`AGENTLYTICS_RULLITE=1`). SQLite
(better-sqlite3, `cache.js`) remains the default and the source of
truth. Nothing changes unless the env flag is set AND the backend
binary has been built.**

## What was added

- `rulite-backend/` — a small Rust binary (rusqlite + the
  `rulite-kernels`/`rulite-columns` crates from
  [rullite](https://github.com/AIKitLLC/rul-sqlite)) that snapshots
  `chats` + `chat_stats` into columns and answers the dashboard's
  aggregation queries with columnar kernels. Modes: `overview
  <db>` (JSON aggregates) and `bench` (gate + timing harness).
- `rulite-cache.js` — JS adapter; `cache.js#getCachedOverview`
  delegates to it only for the **unfiltered** overview and only
  when the flag is on; any error falls back to SQLite.
- `bench/rulite-bench.mjs` — generates a synthetic cache DB via
  better-sqlite3, times the project's SQL in Node, then runs the
  backend against the **same DB file**.

## The honest scope problem (and how it is handled)

The dashboard SQL uses `substr(date(...))`, `strftime`,
`COALESCE`, `IS NOT NULL`, `LIKE` — **outside rullite's SQL
subset**. The adapter does not approximate them at query time:
month / hour / weekday codes are computed **by SQLite itself,
with the project's own expressions, during the snapshot load
query** (so `localtime` semantics match by construction), NULLs
become a reserved dictionary code, and the aggregations then run
as kernel passes over those derived columns. Filtered queries
(editor/folder/date-range, `LIKE`) stay on SQLite.

One gate subtlety: `ORDER BY count DESC LIMIT 20` (top folders)
leaves membership of *tied* counts at the cut-off unspecified in
the original SQL. The gate therefore verifies A3 against the full
grouping (identical count profile, every returned pair exact,
nothing outside beats the cut-off) instead of demanding one
particular tie-break.

## Results (200,000 chats + 200,000 chat_stats, medians of 7)

Machine: shared sandbox VM, 1.5 vCPU class, other tenants active.
Three runs (two Rust-generated datasets spanning 12 months, one
JS-generated dataset spanning ~25 days — the gate compares both
engines on the *same file* in every run):

| Query (from `cache.js`) | SQLite (ms) | rullite (ms) | Speedup |
|---|---|---|---|
| A1 count by source | 12.8–13.5 | 3.5–6.1 | 2.2–3.8× |
| A2 count by month × source | 408–514 | 10.2–17.4 | 23.5–39.9× |
| A3 top-20 folders | 216–301 | 3.7–3.9 | 55.7–81.8× |
| A4 count by hour | 401–422 | 4.1–4.4 | 91.6–102.9× |
| A5 count by weekday | 364–403 | 4.1–4.3 | 88.6–95.2× |
| A6 token totals (join) | 276–309 | 94–107 | 2.7–3.0× |
| A7 filtered count | 18.7–31.7 | 1.3–1.5 | 12.5–21.1× |
| **Full overview set (A1–A7)** | **1813–1859** | **131–138** | **13.3–14.2×** |
| Snapshot load (one-time) | — | 1589–1766 | — |

Exact-equality gate: **PASS** in all runs (A1–A7; A3 tie-aware as
described). Cross-check: better-sqlite3 in Node timed A1/A2/A3/A6
at 12.0 / 419 / 289 / 304 ms on the JS dataset — consistent with
the rusqlite baseline (same C SQLite engine).

Reading the numbers honestly:

- The big wins (A2–A5) are the queries where SQLite re-runs
  `strftime`/`date()` over every row on **every** dashboard load;
  the snapshot pays that cost once. A1/A6/A7 show the honest
  floor: ~3×, ~3×, ~13–21×.
- Snapshot load is heavy (~1.6–1.8 s at 200k chats — dominated by
  the date-derivation load query and dictionary interning). It
  breaks even after ~1 full dashboard refresh; for a single
  one-shot query, SQLite is the right tool. This backend only
  makes sense where the dashboard is re-rendered repeatedly
  against a cache DB that changes slowly.
- 200k chats is larger than most real agentlytics caches; the
  shape of the result (fixed-cost elimination) matters more than
  the exact multiples.

Reproduce: `node bench/rulite-bench.mjs 200000` (after
`npm install` and `cd rulite-backend && cargo build --release`).
