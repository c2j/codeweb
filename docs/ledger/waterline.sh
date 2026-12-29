#!/usr/bin/env bash
# Issue #202 · Tier 5e — waterline acceptance harness (macOS).
# issue #202 · Tier 5e — 水位验收夹具与测量 harness（macOS）。
#
# Caliber (user-locked 2026-12): W := min(2048, floor(phys_mem * 25%)) MB.
# 口径（用户锁定 2026-12）：W := min(2048, 物理内存×25%) MB。
#   clause 2  any-scale init/analyze peak <= W（默认水线即 W：越线 = 优雅终止，EXIT != 0 即失败）
#   clause 3  flatness: x3 corpus delta-peak <= 20% * W. The x3 fixture MUST use
#             renamed per-set directories — same-path copies merge on NodeKey
#             and fabricate a falsely low peak. 条款 3：×3 夹具必须逐套改名目录。
#   clause 4  mcp/serve steady RSS <= W, load side never hydrates the whole
#             store (ServingStore, PR #223). 加载侧不得整库水合。
#   clause 5  wall <= ~3x of the 1x baseline; 1x artifacts disk <= baseline+25%.
#   clause 6  ~80k-file anchor exits 0.  80k 文件锚点 exit 0。
#
# Subcommands 子命令:
#   waterline.sh w                                print W (MB)
#   waterline.sh fixture SRC DST N [dir ...]      APFS-clone N renamed source
#                 sets from SRC into DST (default dirs: SRC's visible top-level
#                 directories); writes no codeweb.toml — init does that.
#   waterline.sh analyze BIN PROJECT [name]       fresh full build timed under
#                 /usr/bin/time -l with the env-unset default waterline. The
#                 timed command is `init --force` itself — cmd_init runs the
#                 full analyze (src/main.rs), so a trailing `analyze` would
#                 only measure the "Up to date" no-op. Existing .codeweb/
#                 codeweb.toml are removed first. Prints peak_mb / wall_s /
#                 EXIT and the shard bills from parse.log.
#   waterline.sh mcp BIN PROJECT [lineage-target] §9.3-style ps sampler:
#                 boot-window peak vs post-query peak (initialize + stats +
#                 lineage + node_detail).
#   waterline.sh disk PROJECT                     artifact byte accounting
#                 (store / records / manifest / cwebshard / store_plus_records
#                 / total; the clause-5 ledger caliber = store_plus_records).
#
# Typical matrix 典型矩阵:  analyze s1 vs s3 vs s6; s6 must exit 0 (>=80k
# files with the 1x flux-gauss corpus at ~14.6k files); mcp on the x3 project
# proves clause 4 at scale. Never point this at a corpus the user marked
# read-only (AbsoluteDONTUpload) — clone first, measure the clone.
set -u

W_MB() {
  local phys w
  phys=$(sysctl -n hw.memsize)
  w=$(( phys / 1048576 / 4 ))          # RSS_LIMIT_PHYSICAL_DIVISOR = 4
  [ "$w" -gt 2048 ] && w=2048          # RSS_LIMIT_CAP_MB
  echo "$w"
}

fixture() {
  local SRC="$1" DST="$2" N="$3"; shift 3
  local dirs=("$@")
  if [ "${#dirs[@]}" -eq 0 ]; then
    while IFS= read -r d; do dirs+=("$(basename "$d")"); done \
      < <(find "$SRC" -mindepth 1 -maxdepth 1 -type d ! -name '.*' | sort)
  fi
  mkdir -p "$DST"
  local k d
  for k in $(seq 1 "$N"); do
    for d in "${dirs[@]}"; do
      [ -e "$SRC/$d" ] || { echo "fixture: missing $SRC/$d" >&2; return 1; }
      cp -c -R "$SRC/$d" "$DST/set${k}-${d}" 2>/dev/null || cp -R "$SRC/$d" "$DST/set${k}-${d}"
    done
  done
  echo "fixture: sets=$N dirs=${#dirs[@]} files=$(find "$DST" -type f | wc -l | tr -d ' ')"
}

analyze() {
  local BIN="$1" PROJECT="$2" NAME="${3:-wl}"
  rm -rf "$PROJECT/.codeweb" "$PROJECT/codeweb.toml"
  local T="/tmp/waterline-analyze.$$.txt"
  ( cd "$PROJECT" && /usr/bin/time -l env -u CODEWEB_RSS_LIMIT_MB -u CODEWEB_RSS_WARN_MB \
      "$BIN" init "$NAME" --root . --dir . --force ) >"$T" 2>&1
  local code=$?
  local peak wall
  peak=$(awk '/maximum resident/{print $1; exit}' "$T")
  wall=$(awk '$2=="real"{print $1; exit}' "$T")
  if [ -z "$peak" ] || [ -z "$wall" ]; then
    echo "analyze: PARSE_FAIL peak='$peak' wall='$wall' — time block missing:" >&2
    tail -5 "$T" >&2; rm -f "$T"; return 3
  fi
  grep -q "full build" "$T" || echo "analyze: WARN no 'full build' line — measured a non-building run?" >&2
  local log="$PROJECT/.codeweb/parse.log"
  echo "analyze: EXIT=$code peak_mb=$(( peak / 1048576 )) wall_s=$wall W=$(W_MB)"
  [ -f "$log" ] && {
    grep -E 'stage=(shard_flush|shard_resolve)' "$log" | tail -2
    echo "analyze: warns=$(grep -c WARN "$log" || true)"
  }
  rm -f "$T"
}

mcp() {
  local BIN="$1" PROJECT="$2" TARGET="${3:-}"
  local IN="/tmp/waterline-mcp.$$.fifo" OUT="/tmp/waterline-mcp.$$.out" ERR="/tmp/waterline-mcp.$$.err"
  rm -f "$IN"; mkfifo "$IN"
  env -u CODEWEB_RSS_LIMIT_MB -u CODEWEB_RSS_WARN_MB "$BIN" mcp -p "$PROJECT" \
    < "$IN" >"$OUT" 2>"$ERR" &
  local pid=$!
  exec 4>"$IN"           # hold the write side open so the server never sees EOF
  local peak=0 r i
  for i in $(seq 1 100); do            # ~5 s boot window, 50 ms samples
    r=$(ps -o rss= -p "$pid" 2>/dev/null | tr -d ' ')
    [ -n "$r" ] && [ "$r" -gt "$peak" ] && peak=$r
    sleep 0.05
  done
  local boot_peak=$peak
  [ -z "$TARGET" ] && TARGET="codeweb"   # any name: a miss still exercises decode+answer
  {
    printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"probe","version":"1"}}}'
    printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"codeweb_stats","arguments":{}}}'
    printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"codeweb_lineage\",\"arguments\":{\"target\":\"$TARGET\",\"direction\":\"both\",\"depth\":2}}}"
    printf '%s\n' '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"codeweb_node_detail","arguments":{"ids":[0,1,2,3,4]}}}'
  } >&4
  for i in $(seq 1 200); do            # ~10 s query window
    r=$(ps -o rss= -p "$pid" 2>/dev/null | tr -d ' ')
    [ -n "$r" ] && [ "$r" -gt "$peak" ] && peak=$r
    sleep 0.05
  done
  kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
  exec 4>&-
  echo "mcp: boot_peak_mb=$(( boot_peak / 1024 )) post_peak_mb=$(( peak / 1024 )) W=$(W_MB)"
  echo "mcp: ids_answered=$(grep -o '"id":[234]' "$OUT" | sort -u | tr -d '\n')"
  echo "mcp: rebuild_markers=$(grep -c 'Rebuilding indexes\|stale indexes' "$ERR" || true)"
  rm -f "$IN" "$OUT" "$ERR"
}

disk() {
  local PROJECT="$1"
  local D="$PROJECT/.codeweb"
  local store rec man shard total
  store=$( [ -f "$D/store.bincode" ] && stat -f %z "$D/store.bincode" || echo 0 )
  rec=$( [ -f "$D/store.bincode.records" ] && stat -f %z "$D/store.bincode.records" || echo 0 )
  man=$( [ -f "$D/store.bincode.manifest" ] && stat -f %z "$D/store.bincode.manifest" || echo 0 )
  shard=$( [ -f "$D/store.cwebshard" ] && stat -f %z "$D/store.cwebshard" || echo 0 )
  # BSD find with "-exec … {} +" can hand "%z" to stat as a file name (the
  # review sandbox got total=0); -print0|xargs -0 is portable across both.
  total=$(find "$D" -type f -print0 2>/dev/null | xargs -0 stat -f %z 2>/dev/null | awk '{s+=$1} END{print s+0}')
  # Ledger caliber for clause 5 = store + records (matches the 1x baseline bills).
  echo "disk: store=$store records=$rec manifest=$man cwebshard=$shard store_plus_records=$(( store + rec )) total=$total"
}

CMD="${1:-}"; shift || true
case "$CMD" in
  w) W_MB ;;
  fixture) fixture "$@" ;;
  analyze) analyze "$@" ;;
  mcp) mcp "$@" ;;
  disk) disk "$@" ;;
  *) sed -n '2,30p' "$0"; exit 2 ;;
esac
