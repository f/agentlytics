// Bench driver for the rullite backend comparison.
//
//   node bench/rulite-bench.mjs [rows]
//
// Generates a synthetic agentlytics cache DB with better-sqlite3
// (the project's own driver), times the dashboard's overview SQL
// on it, then runs the rullite backend binary (which gates on
// exact equality against the same SQL before timing itself).
// Requires: npm install (better-sqlite3) and a release build of
// rulite-backend/ (cargo build --release).
import Database from 'better-sqlite3';
import { execFileSync } from 'child_process';
import fs from 'fs';
import os from 'os';
import path from 'path';
import { fileURLToPath } from 'url';

const rows = parseInt(process.argv[2] || '200000', 10);
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'agentlytics-bench-'));
const dbPath = path.join(dir, 'cache.db');
const db = new Database(dbPath);
db.exec(`
  CREATE TABLE chats (id TEXT PRIMARY KEY, source TEXT NOT NULL, name TEXT, mode TEXT,
    folder TEXT, created_at INTEGER, last_updated_at INTEGER, encrypted INTEGER DEFAULT 0,
    bubble_count INTEGER DEFAULT 0, _meta TEXT);
  CREATE TABLE chat_stats (chat_id TEXT PRIMARY KEY, total_messages INTEGER DEFAULT 0,
    user_messages INTEGER DEFAULT 0, assistant_messages INTEGER DEFAULT 0,
    tool_messages INTEGER DEFAULT 0, system_messages INTEGER DEFAULT 0,
    tool_calls TEXT DEFAULT '[]', models TEXT DEFAULT '[]', total_user_chars INTEGER DEFAULT 0,
    total_assistant_chars INTEGER DEFAULT 0, total_input_tokens INTEGER DEFAULT 0,
    total_output_tokens INTEGER DEFAULT 0, total_cache_read INTEGER DEFAULT 0,
    total_cache_write INTEGER DEFAULT 0, analyzed_at INTEGER);
  CREATE INDEX idx_chats_source ON chats(source);
  CREATE INDEX idx_chats_updated ON chats(last_updated_at DESC);
`);
const SOURCES = ['cursor', 'claude', 'copilot', 'windsurf', 'zed', 'devin', 'opencode', 'antigravity'];
const MODES = ['agent', 'chat', 'composer', 'plan'];
let seed = 0xa6e17n;
const rnd = () => { seed = (seed * 6364136223846793005n + 1442695040888963407n) & ((1n << 64n) - 1n); return Number(seed >> 33n); };
// NOTE: deterministic LCG mirroring the Rust generator's *shape*
// (distributions), not its exact stream — the Rust harness is the
// gate of record; this script times the JS/SQLite side only.
const base = 1735689600000, span = 365 * 24 * 3600 * 1000;
const ins = db.prepare('INSERT INTO chats (id, source, name, mode, folder, created_at, last_updated_at, bubble_count) VALUES (?,?,?,?,?,?,?,?)');
const insS = db.prepare('INSERT INTO chat_stats (chat_id, total_messages, total_input_tokens, total_output_tokens, total_cache_read, total_cache_write) VALUES (?,?,?,?,?,?)');
db.transaction(() => {
  for (let i = 0; i < rows; i++) {
    const r = rnd();
    const created = base + (r % span);
    ins.run(`chat-${i}`, SOURCES[r % 8], `session ${i}`, r % 5 === 0 ? null : MODES[(r >> 3) % 4],
      r % 5 === 1 ? null : `/home/user/project-${(r >> 5) % 500}/src`, created,
      r % 7 === 0 ? null : created + (r % 86400000), r % 40);
    insS.run(`chat-${i}`, r % 120, r % 50000, (r >> 4) % 20000, (r >> 6) % 80000, (r >> 8) % 10000);
  }
})();
const QUERIES = {
  A1: 'SELECT source, COUNT(*) as count FROM chats GROUP BY source ORDER BY count DESC',
  A2: "SELECT substr(date(last_updated_at/1000, 'unixepoch'), 1, 7) as month, source, COUNT(*) as count FROM chats WHERE last_updated_at IS NOT NULL GROUP BY month, source ORDER BY month",
  A3: 'SELECT folder, COUNT(*) as count FROM chats WHERE folder IS NOT NULL GROUP BY folder ORDER BY count DESC LIMIT 20',
  A6: 'SELECT COALESCE(SUM(cs.total_input_tokens),0), COALESCE(SUM(cs.total_output_tokens),0), COALESCE(SUM(cs.total_cache_read),0), COALESCE(SUM(cs.total_cache_write),0) FROM chat_stats cs JOIN chats c ON cs.chat_id = c.id',
};
const median = (a) => a.sort((x, y) => x - y)[a.length >> 1];
console.log(`better-sqlite3 side, ${rows} chats (median of 7, ms):`);
for (const [name, q] of Object.entries(QUERIES)) {
  const stmt = db.prepare(q);
  stmt.all();
  const ts = [];
  for (let k = 0; k < 7; k++) { const t = performance.now(); stmt.all(); ts.push(performance.now() - t); }
  console.log(`  ${name}: ${median(ts).toFixed(3)}`);
}
db.close();
const bin = path.join(path.dirname(fileURLToPath(import.meta.url)), '..', 'rulite-backend', 'target', 'release', 'agentlytics-rulite-backend');
if (fs.existsSync(bin)) {
  console.log('\nrullite side (SAME dataset file, exact gate inside):');
  console.log(execFileSync(bin, ['bench', '--db', dbPath], { encoding: 'utf8' }));
} else {
  console.log('\nrullite binary not built — cd rulite-backend && cargo build --release');
}
