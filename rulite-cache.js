// rulite-cache.js — OPTIONAL rullite backend adapter (experimental).
//
// SQLite via better-sqlite3 (cache.js) remains the default and the
// source of truth. When AGENTLYTICS_RULLITE=1 and the rullite
// backend binary has been built (see rulite-backend/), the
// *unfiltered* overview aggregates can be served from a rullite
// columnar snapshot instead of SQL GROUP BY queries.
//
// Build the binary first:
//   cd rulite-backend && cargo build --release
// The adapter looks for it at rulite-backend/target/release/
// agentlytics-rulite-backend (override with AGENTLYTICS_RULLITE_BIN).
//
// Scope: only the aggregates the snapshot supports (totals, by
// source, by mode, by month, top folders, token totals). Filtered
// queries (folder/editor/date-range, LIKE filters) keep using
// SQLite — several of those semantics are outside rullite's SQL
// subset and are not approximated.

const { execFileSync } = require('child_process');
const fs = require('fs');
const path = require('path');

function ruliteBin() {
  if (process.env.AGENTLYTICS_RULLITE_BIN) return process.env.AGENTLYTICS_RULLITE_BIN;
  const p = path.join(__dirname, 'rulite-backend', 'target', 'release', 'agentlytics-rulite-backend');
  return fs.existsSync(p) ? p : null;
}

function ruliteAvailable() {
  return process.env.AGENTLYTICS_RULLITE === '1' && ruliteBin() !== null;
}

// Returns the overview aggregates for the given cache DB file, or
// null when the rullite backend is unavailable (caller falls back
// to the SQLite path in cache.js).
function getOverviewViaRullite(dbPath) {
  const bin = ruliteBin();
  if (!bin) return null;
  const out = execFileSync(bin, ['overview', dbPath], { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 });
  return JSON.parse(out);
}

module.exports = { ruliteAvailable, getOverviewViaRullite };
