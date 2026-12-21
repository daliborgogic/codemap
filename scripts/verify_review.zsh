#!/usr/bin/env zsh
set -uo pipefail
zmodload zsh/datetime

ROOT="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
cd "$ROOT"

BIN="$ROOT/target/release/code-map"
DB="$ROOT/.code-map.db"
PASS_COUNT=0
FAIL_COUNT=0

pass() { (( PASS_COUNT++ )); printf "\033[32m[PASS]\033[0m %-34s %s\n" "$1" "${2:-}"; }
fail() { (( FAIL_COUNT++ )); printf "\033[31m[FAIL]\033[0m %-34s %s\n" "$1" "${2:-}"; }

echo "=== code-map brza recenzija ($ROOT) ==="

# 1. Release build
if cargo build --release --quiet && [[ -x "$BIN" ]]; then
  pass "Release build" "$BIN"
else
  fail "Release build" "cargo build --release nije uspeo"
  exit 1
fi

# 2. Idempotentan .git/info/exclude bez diranja .gitignore
gi_before="$(shasum -a 256 .gitignore 2>/dev/null || echo none)"
"$BIN" map --budget 500 >/dev/null 2>&1
"$BIN" map --budget 500 >/dev/null 2>&1
gi_after="$(shasum -a 256 .gitignore 2>/dev/null || echo none)"

if [[ -f .git/info/exclude ]]; then
  excl_count="$(grep -c "code-map.db" .git/info/exclude 2>/dev/null || true)"
  if [[ "$excl_count" -eq 1 && "$gi_before" == "$gi_after" ]]; then
    pass ".git/info/exclude idempotentan" "1 unos, .gitignore netaknut"
  else
    fail ".git/info/exclude idempotentan" "unosa=$excl_count, .gitignore promenjen=$([[ $gi_before != $gi_after ]] && echo da || echo ne)"
  fi
else
  fail ".git/info/exclude idempotentan" "fajl .git/info/exclude ne postoji"
fi

# 3. SQLite WAL + FTS5 paritet
if [[ -f "$DB" ]]; then
  jmode="$(sqlite3 "$DB" "PRAGMA journal_mode;" 2>/dev/null | tr -d '[:space:]' | tr '[:upper:]' '[:lower:]')"
  [[ "$jmode" == "wal" ]] && pass "SQLite WAL režim" "journal_mode=$jmode" || fail "SQLite WAL režim" "journal_mode=$jmode"

  counts="$(sqlite3 "$DB" "SELECT (SELECT COUNT(*) FROM symbols), (SELECT COUNT(*) FROM symbols_fts);" 2>/dev/null || echo "err")"
  sym_n="${counts%%|*}"
  fts_n="${counts##*|}"
  if [[ "$counts" != "err" && "$sym_n" -gt 0 && "$sym_n" -eq "$fts_n" ]]; then
    pass "FTS5 paritet (symbols == fts)" "redova=$sym_n"
  else
    fail "FTS5 paritet (symbols == fts)" "symbols=$sym_n, fts=$fts_n"
  fi
else
  fail "SQLite baza" ".code-map.db nije kreiran"
fi

# 4. FTS5 sanitizacija + razbijanje identifikatora
if "$BIN" map --focus 'src/map-repo.ts foo::bar "quoted" *' --budget 500 >/dev/null 2>&1; then
  pass "FTS5 sanitizacija specijalnih znakova" "bez syntax error-a"
else
  fail "FTS5 sanitizacija specijalnih znakova" "komanda je pala na specijalnim karakterima"
fi

split_out="$("$BIN" map --focus "map repo" --budget 500 2>/dev/null || true)"
if [[ -n "$split_out" && "$split_out" == *map* ]]; then
  pass "FTS5 razbijanje identifikatora" "upit 'map repo' vratio pogotke"
else
  fail "FTS5 razbijanje identifikatora" "upit 'map repo' bez pogodaka"
fi

# 5. Hladni CLI start: map (<50ms), trace (<50ms), sync 5 fajlova (<100ms)
typeset -F t0 ms

t0=$EPOCHREALTIME
"$BIN" map --budget 1500 >/dev/null 2>&1
(( ms = (EPOCHREALTIME - t0) * 1000.0 ))
(( ms < 50.0 )) && pass "Hladni start: map" "$(printf '%.1f ms (<50 ms)' $ms)" || fail "Hladni start: map" "$(printf '%.1f ms (>=50 ms)' $ms)"

sample_sym="$(sqlite3 "$DB" "SELECT name FROM symbols WHERE kind = 'function' LIMIT 1;" 2>/dev/null || echo "main")"
[[ -z "$sample_sym" ]] && sample_sym="main"
t0=$EPOCHREALTIME
"$BIN" trace --name "$sample_sym" --depth 1 >/dev/null 2>&1
(( ms = (EPOCHREALTIME - t0) * 1000.0 ))
(( ms < 50.0 )) && pass "Hladni start: trace ($sample_sym)" "$(printf '%.1f ms (<50 ms)' $ms)" || fail "Hladni start: trace ($sample_sym)" "$(printf '%.1f ms (>=50 ms)' $ms)"

touch_files=(src/**/*.rs(N[1,5]))
if (( ${#touch_files[@]} > 0 )); then
  touch "${touch_files[@]}"
  t0=$EPOCHREALTIME
  "$BIN" map --budget 500 >/dev/null 2>&1
  (( ms = (EPOCHREALTIME - t0) * 1000.0 ))
  (( ms < 100.0 )) && pass "Inkrementalni sync (${#touch_files[@]} fajla)" "$(printf '%.1f ms (<100 ms)' $ms)" || fail "Inkrementalni sync (${#touch_files[@]} fajla)" "$(printf '%.1f ms (>=100 ms)' $ms)"
else
  fail "Inkrementalni sync" "nisu pronađeni .rs fajlovi u src/"
fi

# 6. MCP stdio (čist JSON-RPC 2.0 na stdout, bez zastoja)
mcp_msg="$(python3 - "$BIN" <<'PY'
import json, subprocess, sys
req = json.dumps({
    "jsonrpc": "2.0", "id": 1, "method": "initialize",
    "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "verify", "version": "1.0"}}
}) + "\n"
try:
    p = subprocess.run([sys.argv[1], "mcp"], input=req, text=True, capture_output=True, timeout=5)
    lines = [l for l in p.stdout.splitlines() if l.strip()]
    if not lines:
        print("FAIL:prazan stdout")
        sys.exit(1)
    obj = json.loads(lines[0])
    if obj.get("jsonrpc") == "2.0" and obj.get("id") == 1 and "result" in obj:
        print("OK:validan JSON-RPC 2.0 odgovor")
        sys.exit(0)
    print(f"FAIL:neočekivan odgovor: {lines[0][:80]}")
    sys.exit(1)
except subprocess.TimeoutExpired:
    print("FAIL:timeout (>5s, ne izlazi na EOF)")
    sys.exit(1)
except Exception as e:
    print(f"FAIL:{e}")
    sys.exit(1)
PY
)"
if [[ "$mcp_msg" == OK:* ]]; then
  pass "MCP stdio protokol" "${mcp_msg#OK:}"
else
  fail "MCP stdio protokol" "${mcp_msg#FAIL:}"
fi

# 7. Testovi (realna baza bez open_in_memory + cargo test)
if [[ -d tests ]] && git grep -q "open_in_memory" tests/ 2>/dev/null; then
  fail "Realna SQLite baza u testovima" "pronađen open_in_memory u tests/"
else
  pass "Realna SQLite baza u testovima" "nema open_in_memory prečica"
fi

if cargo test --quiet >/dev/null 2>&1; then
  pass "cargo test" "svi testovi prošli"
else
  fail "cargo test" "pokreni 'cargo test' za detalje"
fi

echo "----------------------------------------"
printf "Rezultat: %d PASS / %d FAIL\n" "$PASS_COUNT" "$FAIL_COUNT"
(( FAIL_COUNT == 0 ))
