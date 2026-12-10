//! agentlytics-rulite-backend — EXPERIMENTAL optional analytics
//! backend for agentlytics, built on rullite (AIKitLLC/rul-sqlite).
//!
//! SQLite (better-sqlite3, in `cache.js`) remains the default and
//! the source of truth. This binary snapshots the `chats` and
//! `chat_stats` tables into rullite columns and answers the
//! dashboard's aggregation queries with rullite kernels.
//!
//! Scope, honestly: the dashboard SQL uses `substr(date(...))`,
//! `strftime`, `COALESCE`, `IS NOT NULL` and `LIKE` — all OUTSIDE
//! rullite's SQL subset. The adapter therefore derives numeric
//! columns at snapshot-build time (month / hour / weekday codes are
//! computed by SQLite itself, with the project's own expressions,
//! during the load query — so timezone semantics match by
//! construction) and encodes NULL as a sentinel code. Aggregations
//! then run as columnar kernel passes. Anything not listed in
//! `QUERIES` below stays on SQLite.
//!
//! Modes:
//!   bench [--rows N] [--runs K]   generate a synthetic cache DB,
//!                                 gate on exact equality vs the
//!                                 project's own SQL, then time both
//!   overview <db-path>            print overview aggregates (JSON)
//!                                 computed from a snapshot of a
//!                                 real agentlytics cache DB

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use rulite_columns::{Dictionary, SplitMix64};
use rulite_kernels::{
    agg_over_indices, cmp_eq, cmp_ge, filter_agg_multi, group_by_codes, group_by_multi,
    hash_join_pairs, AggSet, PredSpec,
};
use rusqlite::{params, Connection};

const SOURCES: [&str; 8] = [
    "cursor", "claude", "copilot", "windsurf", "zed", "devin", "opencode", "antigravity",
];
const MODES: [&str; 4] = ["agent", "chat", "composer", "plan"];
const SENTINEL: f64 = -1.0;

// ---------------------------------------------------------------------------
// Snapshot
// ---------------------------------------------------------------------------

struct Snapshot {
    n: usize,
    source: Vec<f64>,
    mode: Vec<f64>,
    folder: Vec<f64>,
    eff_ts: Vec<f64>,
    month_upd: Vec<f64>, // (year*12 + month-1) of last_updated_at, UTC; SENTINEL if NULL
    hour: Vec<f64>,      // hour of COALESCE(updated, created), SQLite localtime exprs
    dow: Vec<f64>,
    ones: Vec<f64>,
    mode_null: u32,
    folder_null: u32,
    source_dict: Dictionary,
    mode_dict: Dictionary,
    folder_dict: Dictionary,
    // chat_stats, joined-ready
    stats_chat: Vec<f64>,
    stats_in: Vec<f64>,
    stats_out: Vec<f64>,
    stats_cr: Vec<f64>,
    stats_cw: Vec<f64>,
    chat_codes: Vec<f64>, // row index as f64, the join key for chats
}

fn load_snapshot(conn: &Connection) -> rusqlite::Result<Snapshot> {
    let mut source_dict = Dictionary::new();
    let mut mode_dict = Dictionary::new();
    let mut folder_dict = Dictionary::new();
    // Reserve code 0 in the mode/folder dictionaries for SQL NULL
    // (group_by_codes casts codes with `as u32`, so a -1.0 sentinel
    // would saturate to 0 and collide with a real code — a reserved
    // dictionary code is the safe encoding). The placeholder string
    // is never decoded for output; queries filter the code out,
    // exactly like `IS NOT NULL`.
    let mode_null = mode_dict.intern("\u{0}NULL");
    let folder_null = folder_dict.intern("\u{0}NULL");
    let mut id_dict: HashMap<String, u32> = HashMap::new();

    let mut stmt = conn.prepare(
        "SELECT id, source, mode, folder, \
                COALESCE(last_updated_at, created_at), \
                CAST(strftime('%Y', datetime(last_updated_at/1000, 'unixepoch')) AS INTEGER), \
                CAST(strftime('%m', datetime(last_updated_at/1000, 'unixepoch')) AS INTEGER), \
                CAST(strftime('%H', datetime(COALESCE(last_updated_at, created_at)/1000, 'unixepoch', 'localtime')) AS INTEGER), \
                CAST(strftime('%w', datetime(COALESCE(last_updated_at, created_at)/1000, 'unixepoch', 'localtime')) AS INTEGER) \
         FROM chats",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<i64>>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, Option<i64>>(6)?,
            r.get::<_, Option<i64>>(7)?,
            r.get::<_, Option<i64>>(8)?,
        ))
    })?;

    let mut s = Snapshot {
        n: 0,
        source: vec![],
        mode: vec![],
        folder: vec![],
        eff_ts: vec![],
        month_upd: vec![],
        hour: vec![],
        dow: vec![],
        ones: vec![],
        mode_null,
        folder_null,
        source_dict: Dictionary::new(),
        mode_dict: Dictionary::new(),
        folder_dict: Dictionary::new(),
        stats_chat: vec![],
        stats_in: vec![],
        stats_out: vec![],
        stats_cr: vec![],
        stats_cw: vec![],
        chat_codes: vec![],
    };
    for (idx, row) in rows.enumerate() {
        let (id, source, mode, folder, eff, y, mo, hh, dow) = row?;
        id_dict.insert(id, idx as u32);
        s.source.push(source_dict.intern(&source) as f64);
        s.mode.push(mode.map(|m| mode_dict.intern(&m) as f64).unwrap_or(mode_null as f64));
        s.folder.push(folder.map(|f| folder_dict.intern(&f) as f64).unwrap_or(folder_null as f64));
        s.eff_ts.push(eff.map(|v| v as f64).unwrap_or(SENTINEL));
        s.month_upd.push(match (y, mo) {
            (Some(y), Some(m)) => (y * 12 + (m - 1)) as f64,
            _ => SENTINEL,
        });
        s.hour.push(hh.map(|v| v as f64).unwrap_or(SENTINEL));
        s.dow.push(dow.map(|v| v as f64).unwrap_or(SENTINEL));
        s.ones.push(1.0);
        s.chat_codes.push(idx as f64);
        s.n += 1;
    }
    s.source_dict = source_dict;
    s.mode_dict = mode_dict;
    s.folder_dict = folder_dict;

    let mut stmt = conn.prepare(
        "SELECT chat_id, total_input_tokens, total_output_tokens, total_cache_read, total_cache_write FROM chat_stats",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, Option<i64>>(3)?,
            r.get::<_, Option<i64>>(4)?,
        ))
    })?;
    for row in rows {
        let (chat_id, i, o, cr, cw) = row?;
        if let Some(&code) = id_dict.get(&chat_id) {
            s.stats_chat.push(code as f64);
            s.stats_in.push(i.unwrap_or(0) as f64);
            s.stats_out.push(o.unwrap_or(0) as f64);
            s.stats_cr.push(cr.unwrap_or(0) as f64);
            s.stats_cw.push(cw.unwrap_or(0) as f64);
        }
    }
    Ok(s)
}

// ---------------------------------------------------------------------------
// Queries (rullite side)
// ---------------------------------------------------------------------------

/// A1: SELECT source, COUNT(*) FROM chats GROUP BY source
fn q_by_source(s: &Snapshot) -> Vec<(String, i64)> {
    let mut out: Vec<(String, i64)> = group_by_codes(&s.source, &s.ones)
        .into_iter()
        .map(|(c, n, _)| (s.source_dict.value(c).unwrap_or("?").to_string(), n))
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    out
}

/// A2: by (month of last_updated_at, source), NULL updated excluded
fn q_by_month_source(s: &Snapshot) -> Vec<((i64, String), i64)> {
    let idx: Vec<u32> = (0..s.n as u32)
        .filter(|&i| s.month_upd[i as usize] != SENTINEL)
        .collect();
    let months = rulite_kernels::gather_f64(&idx, &s.month_upd);
    let sources = rulite_kernels::gather_f64(&idx, &s.source);
    let ones = rulite_kernels::gather_f64(&idx, &s.ones);
    let mut out: Vec<((i64, String), i64)> = group_by_multi(&[&months, &sources], &ones)
        .into_iter()
        .map(|(keys, n, _)| {
            (
                (
                    keys[0] as i64,
                    s.source_dict.value(keys[1] as u32).unwrap_or("?").to_string(),
                ),
                n,
            )
        })
        .collect();
    out.sort();
    out
}

/// by mode, NULL mode excluded (the project's `WHERE mode IS NOT NULL`)
fn q_by_mode(s: &Snapshot) -> Vec<(String, i64)> {
    group_by_codes(&s.mode, &s.ones)
        .into_iter()
        .filter(|(c, _, _)| *c != s.mode_null)
        .map(|(c, n, _)| (s.mode_dict.value(c).unwrap_or("?").to_string(), n))
        .collect()
}

/// A3: top-20 folders by count, NULL folder excluded
fn q_top_folders(s: &Snapshot) -> Vec<(String, i64)> {
    let mut out: Vec<(String, i64)> = group_by_codes(&s.folder, &s.ones)
        .into_iter()
        .filter(|(c, _, _)| *c != s.folder_null)
        .map(|(c, n, _)| (s.folder_dict.value(c).unwrap_or("?").to_string(), n))
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    out.truncate(20);
    out
}

/// A4/A5: counts by hour / weekday over rows with an effective ts
fn q_by_code(s: &Snapshot, col: &[f64]) -> Vec<(i64, i64)> {
    // Rows with SENTINEL have no effective timestamp (both
    // timestamps NULL) — the SQL filters them with IS NOT NULL.
    // Gather first: group_by_codes casts codes via `as u32`, where
    // -1.0 would saturate to 0 and collide with hour/dow 0.
    let idx: Vec<u32> = (0..s.n as u32).filter(|&i| col[i as usize] != SENTINEL).collect();
    let codes = rulite_kernels::gather_f64(&idx, col);
    let ones = rulite_kernels::gather_f64(&idx, &s.ones);
    let mut out: Vec<(i64, i64)> = group_by_codes(&codes, &ones)
        .into_iter()
        .map(|(c, n, _)| (c as i64, n))
        .collect();
    out.sort();
    out
}

/// A6: token totals via hash join chat_stats ⋈ chats
fn q_token_totals(s: &Snapshot) -> (f64, f64, f64, f64) {
    let pairs = hash_join_pairs(&s.stats_chat, &s.chat_codes);
    let sum = |col: &[f64]| agg_over_indices(&pairs.left, col).sum;
    (
        sum(&s.stats_in),
        sum(&s.stats_out),
        sum(&s.stats_cr),
        sum(&s.stats_cw),
    )
}

/// A7: filtered count — source = X AND eff_ts >= T
fn q_filtered_count(s: &Snapshot, source: &str, from_ms: f64) -> i64 {
    let code = match s.source_dict.code(source) {
        Some(c) => c as f64,
        None => return 0,
    };
    let preds = [
        PredSpec { col: &s.source, cmp: cmp_eq, thr: code },
        PredSpec { col: &s.eff_ts, cmp: cmp_ge, thr: from_ms },
    ];
    filter_agg_multi(&preds, &s.ones).count
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("overview") => overview(&args[2]),
        _ => bench(&args),
    }
}

fn jesc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn overview(path: &str) {
    let conn = Connection::open(path).expect("open db");
    let t = Instant::now();
    let s = load_snapshot(&conn).expect("snapshot");
    let load = t.elapsed();
    println!("{{");
    println!("  \"total_chats\": {},", s.n);
    println!("  \"snapshot_load_ms\": {:.3},", load.as_secs_f64() * 1e3);
    print!("  \"by_source\": {{");
    let parts: Vec<String> = q_by_source(&s).iter().map(|(k, v)| format!("\"{}\": {v}", jesc(k))).collect();
    println!("{} }},", parts.join(", "));
    print!("  \"by_mode\": {{");
    let parts: Vec<String> = q_by_mode(&s).iter().map(|(k, v)| format!("\"{}\": {v}", jesc(k))).collect();
    println!("{} }},", parts.join(", "));
    print!("  \"by_month\": [");
    let parts: Vec<String> = q_by_month_source(&s)
        .iter()
        .map(|((code, src), n)| {
            format!(
                "{{\"month\": \"{:04}-{:02}\", \"source\": \"{}\", \"count\": {n}}}",
                code / 12,
                code % 12 + 1,
                jesc(src)
            )
        })
        .collect();
    println!("{}],", parts.join(", "));
    print!("  \"top_folders\": [");
    let parts: Vec<String> = q_top_folders(&s).iter().map(|(k, v)| format!("{{\"folder\": \"{}\", \"count\": {v}}}", jesc(k))).collect();
    println!("{}],", parts.join(", "));
    let (i, o, cr, cw) = q_token_totals(&s);
    println!("  \"tokens\": {{\"input\": {i}, \"output\": {o}, \"cache_read\": {cr}, \"cache_write\": {cw}}},");
    // oldest / newest effective timestamp (sentinel rows excluded
    // by the >= 0 predicate; real epoch-ms values are positive)
    let ts_preds = [PredSpec { col: &s.eff_ts, cmp: cmp_ge, thr: 0.0 }];
    let ts_agg = filter_agg_multi(&ts_preds, &s.eff_ts);
    match (ts_agg.min, ts_agg.max) {
        (Some(mn), Some(mx)) => println!("  \"oldest_ts\": {}, \"newest_ts\": {}", mn as i64, mx as i64),
        _ => println!("  \"oldest_ts\": null, \"newest_ts\": null"),
    }
    println!("}}");
}

// ---------------------------------------------------------------------------
// Bench
// ---------------------------------------------------------------------------

fn gen_dataset(conn: &Connection, rows: usize) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE chats (id TEXT PRIMARY KEY, source TEXT NOT NULL, name TEXT, mode TEXT, \
         folder TEXT, created_at INTEGER, last_updated_at INTEGER, encrypted INTEGER DEFAULT 0, \
         bubble_count INTEGER DEFAULT 0, _meta TEXT);
         CREATE TABLE chat_stats (chat_id TEXT PRIMARY KEY, total_messages INTEGER DEFAULT 0, \
         user_messages INTEGER DEFAULT 0, assistant_messages INTEGER DEFAULT 0, \
         tool_messages INTEGER DEFAULT 0, system_messages INTEGER DEFAULT 0, \
         tool_calls TEXT DEFAULT '[]', models TEXT DEFAULT '[]', total_user_chars INTEGER DEFAULT 0, \
         total_assistant_chars INTEGER DEFAULT 0, total_input_tokens INTEGER DEFAULT 0, \
         total_output_tokens INTEGER DEFAULT 0, total_cache_read INTEGER DEFAULT 0, \
         total_cache_write INTEGER DEFAULT 0, analyzed_at INTEGER);
         CREATE INDEX idx_chats_source ON chats(source);
         CREATE INDEX idx_chats_updated ON chats(last_updated_at DESC);",
    )?;
    let mut rng = SplitMix64(0xA6E17);
    let base_ms: i64 = 1_735_689_600_000; // 2025-01-01T00:00:00Z
    let span_ms: i64 = 365 * 24 * 3600 * 1000;
    let folders: Vec<String> = (0..500).map(|i| format!("/home/user/project-{i}/src")).collect();
    let tx = conn.unchecked_transaction()?;
    {
        let mut ins = tx.prepare(
            "INSERT INTO chats (id, source, name, mode, folder, created_at, last_updated_at, bubble_count) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut ins_s = tx.prepare(
            "INSERT INTO chat_stats (chat_id, total_messages, total_input_tokens, total_output_tokens, total_cache_read, total_cache_write) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for i in 0..rows {
            let r = rng.next_u64();
            let source = SOURCES[(r % 8) as usize];
            let mode = if r % 5 == 0 { None } else { Some(MODES[((r >> 8) % 4) as usize]) };
            let folder = if r % 5 == 1 { None } else { Some(folders[((r >> 16) % 500) as usize].as_str()) };
            let created = base_ms + ((r >> 24) % (span_ms as u64)) as i64;
            let updated = if r % 7 == 0 { None } else { Some(created + ((r >> 40) % 86_400_000) as i64) };
            ins.execute(params![
                format!("chat-{i}"),
                source,
                format!("session {i}"),
                mode,
                folder,
                created,
                updated,
                (r % 40) as i64
            ])?;
            ins_s.execute(params![
                format!("chat-{i}"),
                (r % 120) as i64,
                ((r >> 8) % 50_000) as i64,
                ((r >> 16) % 20_000) as i64,
                ((r >> 24) % 80_000) as i64,
                ((r >> 32) % 10_000) as i64
            ])?;
        }
    }
    tx.commit()
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn bench(args: &[String]) {
    let mut rows = 200_000usize;
    let mut runs = 7usize;
    let mut db_arg: Option<String> = None;
    let mut it = args.iter().skip(2);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--rows" => rows = it.next().unwrap().parse().unwrap(),
            "--runs" => runs = it.next().unwrap().parse().unwrap(),
            "--db" => db_arg = Some(it.next().unwrap().clone()),
            _ => {}
        }
    }
    // With --db, gate + time against an existing cache DB (e.g. one
    // generated by bench/rulite-bench.mjs through better-sqlite3),
    // so both engines see the identical dataset.
    let conn = match &db_arg {
        Some(path) => {
            let conn = Connection::open(path).unwrap();
            let n: i64 = conn
                .query_row("SELECT COUNT(*) FROM chats", [], |r| r.get(0))
                .unwrap();
            println!("dataset: existing DB at {path} ({n} chats)");
            conn
        }
        None => {
            let dir = std::env::temp_dir().join(format!("agentlytics-rulite-bench-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let db_path = dir.join("cache.db");
            let _ = std::fs::remove_file(&db_path);
            let conn = Connection::open(&db_path).unwrap();
            let t = Instant::now();
            gen_dataset(&conn, rows).unwrap();
            println!("dataset: {rows} chats + {rows} chat_stats generated in {:?}", t.elapsed());
            conn
        }
    };

    // ---------- baseline (project's own SQL, via rusqlite — the
    // same C SQLite engine better-sqlite3 wraps) ----------
    let sql = |q: &str| -> Vec<Vec<String>> {
        let mut stmt = conn.prepare(q).unwrap();
        let cols = stmt.column_count();
        let rows = stmt
            .query_map([], |r| {
                let mut out = Vec::new();
                for i in 0..cols {
                    let v: rusqlite::types::Value = r.get(i)?;
                    out.push(match v {
                        rusqlite::types::Value::Integer(n) => n.to_string(),
                        rusqlite::types::Value::Real(f) => format!("{f}"),
                        rusqlite::types::Value::Text(s) => s,
                        rusqlite::types::Value::Null => "NULL".into(),
                        rusqlite::types::Value::Blob(_) => "BLOB".into(),
                    });
                }
                Ok(out)
            })
            .unwrap();
        rows.map(|r| r.unwrap()).collect()
    };
    let q1 = "SELECT source, COUNT(*) as count FROM chats GROUP BY source ORDER BY count DESC";
    let q2 = "SELECT substr(date(last_updated_at/1000, 'unixepoch'), 1, 7) as month, source, COUNT(*) as count FROM chats WHERE last_updated_at IS NOT NULL GROUP BY month, source ORDER BY month";
    let q3 = "SELECT folder, COUNT(*) as count FROM chats WHERE folder IS NOT NULL GROUP BY folder ORDER BY count DESC LIMIT 20";
    let q4 = "SELECT CAST(strftime('%H', datetime(COALESCE(last_updated_at, created_at)/1000, 'unixepoch', 'localtime')) AS INTEGER) as hour, COUNT(*) as count FROM chats WHERE (last_updated_at IS NOT NULL OR created_at IS NOT NULL) GROUP BY hour ORDER BY hour";
    let q5 = "SELECT CAST(strftime('%w', datetime(COALESCE(last_updated_at, created_at)/1000, 'unixepoch', 'localtime')) AS INTEGER) as dow, COUNT(*) as count FROM chats WHERE (last_updated_at IS NOT NULL OR created_at IS NOT NULL) GROUP BY dow ORDER BY dow";
    let q6 = "SELECT COALESCE(SUM(cs.total_input_tokens),0), COALESCE(SUM(cs.total_output_tokens),0), COALESCE(SUM(cs.total_cache_read),0), COALESCE(SUM(cs.total_cache_write),0) FROM chat_stats cs JOIN chats c ON cs.chat_id = c.id";
    let from_ms = 1_735_689_600_000.0 + 180.0 * 86_400_000.0;
    let q7 = format!(
        "SELECT COUNT(*) FROM chats WHERE source = 'claude' AND COALESCE(last_updated_at, created_at) >= {}",
        from_ms as i64
    );

    // ---------- snapshot ----------
    let t = Instant::now();
    let snap = load_snapshot(&conn).unwrap();
    let load_ms = t.elapsed().as_secs_f64() * 1e3;

    // ================= EXACT-EQUALITY GATE =================
    // A1
    let b = sql(q1);
    let r = q_by_source(&snap);
    assert_eq!(b.len(), r.len(), "A1 len");
    {
        let mut bs: Vec<(String, i64)> = b.iter().map(|x| (x[0].clone(), x[1].parse().unwrap())).collect();
        bs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        assert_eq!(bs, r, "A1 by-source");
    }
    // A2 — baseline month 'YYYY-MM' → code year*12+month-1
    let b = sql(q2);
    let r = q_by_month_source(&snap);
    assert_eq!(b.len(), r.len(), "A2 len");
    let mut bs: Vec<((i64, String), i64)> = b
        .iter()
        .map(|row| {
            let y: i64 = row[0][0..4].parse().unwrap();
            let m: i64 = row[0][5..7].parse().unwrap();
            ((y * 12 + (m - 1), row[1].clone()), row[2].parse().unwrap())
        })
        .collect();
    bs.sort();
    assert_eq!(bs, r, "A2 by month x source");
    // A3 — tie-aware gate. `ORDER BY count DESC LIMIT 20` leaves
    // the membership of tied counts at the cut-off UNSPECIFIED in
    // the original SQL (SQLite picks by group-by scan order; the
    // snapshot picks by name). So the gate verifies against the
    // FULL grouping: same count profile, every returned pair exact,
    // and nothing outside the list may beat the list's minimum.
    let b = sql(q3);
    let r = q_top_folders(&snap);
    assert_eq!(b.len(), r.len(), "A3 len");
    {
        let full = sql("SELECT folder, COUNT(*) as count FROM chats WHERE folder IS NOT NULL GROUP BY folder");
        let map: std::collections::HashMap<String, i64> = full
            .iter()
            .map(|x| (x[0].clone(), x[1].parse().unwrap()))
            .collect();
        let b_counts: Vec<i64> = b.iter().map(|x| x[1].parse().unwrap()).collect();
        let r_counts: Vec<i64> = r.iter().map(|x| x.1).collect();
        assert_eq!(b_counts, r_counts, "A3 count profile");
        for (folder, count) in &r {
            assert_eq!(map.get(folder), Some(count), "A3 pair {folder}");
        }
        let min_in = *r_counts.iter().min().unwrap();
        for (folder, count) in &map {
            if !r.iter().any(|(f, _)| f == folder) {
                assert!(*count <= min_in, "A3: {folder} ({count}) beats cut-off {min_in}");
            }
        }
    }
    // A4 / A5
    for (q, col, name) in [(q4, &snap.hour, "A4 hour"), (q5, &snap.dow, "A5 dow")] {
        let b = sql(q);
        let r = q_by_code(&snap, col);
        assert_eq!(b.len(), r.len(), "{name} len");
        for (i, row) in b.iter().enumerate() {
            assert_eq!(
                (row[0].parse::<i64>().unwrap(), row[1].parse::<i64>().unwrap()),
                r[i],
                "{name} row {i}"
            );
        }
    }
    // A6
    let b = sql(q6);
    let r = q_token_totals(&snap);
    let bt: Vec<f64> = b[0].iter().map(|x| x.parse().unwrap()).collect();
    assert_eq!(bt, vec![r.0, r.1, r.2, r.3], "A6 token totals");
    // A7
    let b = sql(&q7);
    let r = q_filtered_count(&snap, "claude", from_ms);
    assert_eq!(b[0][0].parse::<i64>().unwrap(), r, "A7 filtered count");
    println!("EXACT-EQUALITY GATE: PASS (A1..A7 vs project's own SQL)");

    // ================= TIMING =================
    let time_sql = |q: &str| -> f64 {
        sql(q);
        let mut ts = Vec::new();
        for _ in 0..runs {
            let t = Instant::now();
            sql(q);
            ts.push(t.elapsed().as_secs_f64() * 1e3);
        }
        median(ts)
    };
    let time_fn = |mut f: Box<dyn FnMut() + '_>| -> f64 {
        f();
        let mut ts = Vec::new();
        for _ in 0..runs {
            let t = Instant::now();
            f();
            ts.push(t.elapsed().as_secs_f64() * 1e3);
        }
        median(ts)
    };
    let hour_col = &snap.hour;
    let dow_col = &snap.dow;
    let rows_out = [
        ("A1 by source        ", time_sql(q1), time_fn(Box::new(|| { q_by_source(&snap); }))),
        ("A2 by month x source", time_sql(q2), time_fn(Box::new(|| { q_by_month_source(&snap); }))),
        ("A3 top-20 folders   ", time_sql(q3), time_fn(Box::new(|| { q_top_folders(&snap); }))),
        ("A4 by hour          ", time_sql(q4), time_fn(Box::new(|| { q_by_code(&snap, hour_col); }))),
        ("A5 by weekday       ", time_sql(q5), time_fn(Box::new(|| { q_by_code(&snap, dow_col); }))),
        ("A6 token totals join", time_sql(q6), time_fn(Box::new(|| { q_token_totals(&snap); }))),
        ("A7 filtered count   ", time_sql(&q7), time_fn(Box::new(|| { q_filtered_count(&snap, "claude", from_ms); }))),
    ];
    println!("\nmedian of {runs} runs, ms (snapshot load excluded):");
    println!("  snapshot load (one-time): {load_ms:9.3}");
    let mut tot_b = 0.0;
    let mut tot_r = 0.0;
    for (name, b, r) in rows_out {
        tot_b += b;
        tot_r += r;
        println!("  {name} SQLite {b:9.3} | rullite {r:9.3} | {:.1}x", b / r);
    }
    println!("  TOTAL SQLite {tot_b:.3} ms | rullite {tot_r:.3} ms | {:.1}x", tot_b / tot_r);
    if tot_b > tot_r {
        println!(
            "  break-even: snapshot pays off after ~{:.1} full dashboard refreshes",
            load_ms / (tot_b - tot_r)
        );
    }
    let _ = HashSet::<u32>::new();
}
