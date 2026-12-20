#!/usr/bin/env bash
# Kestrel quick start, step 4: performance monitor and admin console.
#
# Every couple of seconds it asks the running broker for its statistics
# (the same numbers as `kestrel admin stats`) and shows, in plain words:
#   * is everything healthy?
#   * how many messages and bytes per second go in and out (with a little
#     history graph, the peak and the average since you opened this)
#   * how many clients are connected, how much memory the broker uses
#   * anything that went wrong: dropped messages, refused logins ...
# and it lets you press a key to look at the connected clients, disconnect
# one, see the sessions and users, or reload the broker's files.
#
# It needs Kestrel 0.2.0 or newer, and a login with the "admin" role (on the
# same machine that is the automatic development "admin" user).
#
#   ./monitor.sh              live console, quit with q
#   ./monitor.sh --once       one snapshot, then exit
#   ./monitor.sh --help       all options

usage() {
  cat <<'EOF'
Usage: monitor.sh [options]

  -i, --interval S    seconds between measurements (default 2, whole numbers)
      --once          measure twice, print one snapshot and exit
      --log FILE      also append every measurement to FILE as CSV
                      (open it in a spreadsheet for your own charts)
      --no-color      plain text, no colours (also: set NO_COLOR=1)

Where the broker is (the defaults suit a broker on this same machine):
  -H, --host HOST     default: localhost
  -p, --port PORT     default: 8883 (1883 with --no-tls)
  -u, --username U    default on this machine: the "admin" user
      --password-file FILE
      --cafile FILE   the CA certificate that signed the broker's certificate
      --no-tls        talk plain text to a broker with a plain listener

  -h, --help          show this help

Keys in the live console:
  c  list the connected clients     k  disconnect one client
  s  list the sessions              u  list the users
  r  reload passwords, access rules and certificates    q  quit
The client programme is looked up as: $KESTREL, "kestrel" on your PATH,
./kestrel, ./target/release/kestrel.
EOF
}

# ---------------------------------------------------------------- arguments
HOST=localhost
PORT=""
NOTLS=0
INTERVAL=2
ONCE=0
LOGFILE=""
COLOR=1
CONN=()
HEALTH=()

while [ $# -gt 0 ]; do
  case "$1" in
    -i|--interval) INTERVAL=${2:?"$1 needs a number of seconds"}; shift 2 ;;
    --once)        ONCE=1; shift ;;
    --log)         LOGFILE=${2:?"$1 needs a file name"}; shift 2 ;;
    --no-color|--no-colour) COLOR=0; shift ;;
    -H|--host)     HOST=${2:?"$1 needs a host name"}; shift 2 ;;
    -p|--port)     PORT=${2:?"$1 needs a port number"}; shift 2 ;;
    -u|--username) CONN+=(-u "${2:?"$1 needs a user name"}"); shift 2 ;;
    --password-file) CONN+=(--password-file "${2:?"$1 needs a file"}"); shift 2 ;;
    --cafile)      CONN+=(--cafile "${2:?"$1 needs a file"}"); HEALTH+=(--cafile "$2"); shift 2 ;;
    --no-tls)      NOTLS=1; CONN+=(--no-tls); HEALTH+=(--no-tls); shift ;;
    -h|--help)     usage; exit 0 ;;
    *) echo "monitor.sh: unknown option '$1' (try --help)" >&2; exit 2 ;;
  esac
done

case "$INTERVAL" in ""|*[!0-9]*|0) echo "monitor.sh: --interval must be a whole number of seconds, at least 1" >&2; exit 2 ;; esac
if [ -z "$PORT" ]; then
  if [ "$NOTLS" = 1 ]; then PORT=1883; else PORT=8883; fi
fi

find_kestrel() {
  if [ -n "${KESTREL:-}" ] && [ -x "$KESTREL" ]; then return 0; fi
  for candidate in kestrel ./kestrel ./target/release/kestrel; do
    if command -v "$candidate" >/dev/null 2>&1; then KESTREL=$(command -v "$candidate"); return 0; fi
  done
  return 1
}
if ! find_kestrel; then
  echo "I can't find the 'kestrel' programme." >&2
  echo "Install it first (see README.md), or run:  KESTREL=/path/to/kestrel ./monitor.sh" >&2
  exit 1
fi

if ! "$KESTREL" health -a "$HOST:$PORT" ${HEALTH[@]+"${HEALTH[@]}"} --timeout 3s >/dev/null 2>&1; then
  echo "No broker answers at $HOST:$PORT." >&2
  echo "Open another terminal and start it with:   kestrel broker" >&2
  exit 1
fi

ADMIN=(admin)       # `kestrel admin <what> ...` plus the connection options
CONNOPTS=(-H "$HOST" -p "$PORT" ${CONN[@]+"${CONN[@]}"})

# ------------------------------------------------------- looks: colours, bars
if [ -t 1 ] && [ "$COLOR" = 1 ] && [ -z "${NO_COLOR:-}" ]; then
  RED=$'\033[31m'; GREEN=$'\033[32m'; YELLOW=$'\033[33m'
  BOLD=$'\033[1m'; DIM=$'\033[2m'; RESET=$'\033[0m'
else
  RED=; GREEN=; YELLOW=; BOLD=; DIM=; RESET=
fi
case "${LC_ALL:-${LC_CTYPE:-${LANG:-}}}" in
  *UTF-8*|*utf-8*|*UTF8*|*utf8*)
    FULL="█"; EMPTY="░"; DOT="●"
    SPARK=(▁ ▂ ▃ ▄ ▅ ▆ ▇ █) ;;
  *)
    FULL="#"; EMPTY="-"; DOT="*"
    SPARK=(_ . - '~' = + '#' '#') ;;
esac
if [ -t 1 ]; then
  HOME_CURSOR=$'\033[H'; CLEAR_EOL=$'\033[K'; CLEAR_REST=$'\033[J'; CLEAR_ALL=$'\033[2J'
  HIDE_CURSOR=$'\033[?25l'; SHOW_CURSOR=$'\033[?25h'
else
  HOME_CURSOR=; CLEAR_EOL=; CLEAR_REST=; CLEAR_ALL=; HIDE_CURSOR=; SHOW_CURSOR=
fi

# ---------------------------------------------------- small formatting tools
# human_bytes N -> "12.3 KiB"
human_bytes() {
  local n=${1:-0}
  if   [ "$n" -ge 1073741824 ]; then HB="$((n / 1073741824)).$(( (n % 1073741824) * 10 / 1073741824 )) GiB"
  elif [ "$n" -ge 1048576 ];    then HB="$((n / 1048576)).$(( (n % 1048576) * 10 / 1048576 )) MiB"
  elif [ "$n" -ge 1024 ];       then HB="$((n / 1024)).$(( (n % 1024) * 10 / 1024 )) KiB"
  else HB="$n B"; fi
}
# human_time SECONDS -> "1d 2h 03m 04s"
human_time() {
  local s=${1:-0}
  if   [ "$s" -ge 86400 ]; then HT="$((s / 86400))d $((s % 86400 / 3600))h $((s % 3600 / 60))m"
  elif [ "$s" -ge 3600 ];  then HT="$((s / 3600))h $((s % 3600 / 60))m $((s % 60))s"
  elif [ "$s" -ge 60 ];    then HT="$((s / 60))m $((s % 60))s"
  else HT="${s}s"; fi
}
# bar VALUE MAX WIDTH -> BAR
bar() {
  local v=${1:-0} max=$2 w=$3 n i
  [ "$max" -le 0 ] && max=1
  n=$(( v * w / max ))
  [ "$n" -gt "$w" ] && n=$w
  BAR=""; i=0
  while [ "$i" -lt "$w" ]; do
    if [ "$i" -lt "$n" ]; then BAR="$BAR$FULL"; else BAR="$BAR$EMPTY"; fi
    i=$((i + 1))
  done
}
# spark ARRAYNAME -> SPARKLINE (one character per value, scaled to the largest)
spark() {
  local name=$1 max=0 v i line="" n
  eval "n=\${#$name[@]}"
  i=0
  while [ "$i" -lt "$n" ]; do eval "v=\${$name[$i]}"; [ "$v" -gt "$max" ] && max=$v; i=$((i + 1)); done
  i=0
  while [ "$i" -lt "$n" ]; do
    eval "v=\${$name[$i]}"
    if [ "$max" -le 0 ]; then line="$line${SPARK[0]}"; else line="$line${SPARK[$(( v * 7 / max ))]}"; fi
    i=$((i + 1))
  done
  SPARKLINE=$line
}
# push ARRAYNAME VALUE : append, keep the last 30
push() {
  eval "$1+=(\"$2\")"
  eval "[ \${#$1[@]} -gt 30 ] && $1=(\"\${$1[@]:1}\")"
  return 0
}

# ------------------------------------------------------------ measuring
# Reads `kestrel admin stats --json` into variables S_<name>.
poll() {
  JSON=$("$KESTREL" "${ADMIN[@]}" stats --json "${CONNOPTS[@]}" 2>&1) || return 1
  # Only letters, digits and . _ - are kept, so this eval cannot run anything.
  eval "$(sed -n 's/^ *"\([a-z_]*\)": *"\{0,1\}\([0-9A-Za-z._-]*\).*/S_\1=\2/p' <<<"$JSON")"
  [ -n "${S_uptime_seconds:-}" ]
}

START_AT=$SECONDS
PREV_AT=""
FIRST_IN=""; FIRST_OUT=""; FIRST_BYTES_IN=""; FIRST_BYTES_OUT=""
BASE_DROPPED=""; BASE_DENIED=""; BASE_AUTH=""; BASE_REFUSED=""
RATE_IN=0; RATE_OUT=0; RATE_BIN=0; RATE_BOUT=0
PEAK_IN=0; PEAK_OUT=0; PEAK_BIN=0; PEAK_BOUT=0; PEAK_CLIENTS=0
HIST_IN=(); HIST_OUT=()
SAMPLES=0
ERROR=""

measure() {
  if ! poll; then
    ERROR="The broker did not answer the statistics request. Is it still running? Does this user have the admin role?  ($(printf '%s' "$JSON" | head -1))"
    return 1
  fi
  ERROR=""
  local now=$SECONDS dt
  if [ -z "$FIRST_IN" ]; then
    FIRST_IN=$S_messages_received_total; FIRST_OUT=$S_messages_sent_total
    FIRST_BYTES_IN=$S_bytes_received_total; FIRST_BYTES_OUT=$S_bytes_sent_total
    BASE_DROPPED=$S_messages_dropped_total; BASE_DENIED=$S_messages_denied_total
    BASE_AUTH=$S_auth_failures_total; BASE_REFUSED=$S_clients_refused_total
  else
    dt=$((now - PREV_AT)); [ "$dt" -lt 1 ] && dt=1
    RATE_IN=$(( (S_messages_received_total - PREV_IN) / dt ))
    RATE_OUT=$(( (S_messages_sent_total - PREV_OUT) / dt ))
    RATE_BIN=$(( (S_bytes_received_total - PREV_BIN) / dt ))
    RATE_BOUT=$(( (S_bytes_sent_total - PREV_BOUT) / dt ))
    # A restarted broker starts counting again from 0: ignore that one sample.
    [ "$RATE_IN" -lt 0 ] && RATE_IN=0
    [ "$RATE_OUT" -lt 0 ] && RATE_OUT=0
    [ "$RATE_BIN" -lt 0 ] && RATE_BIN=0
    [ "$RATE_BOUT" -lt 0 ] && RATE_BOUT=0
    [ "$RATE_IN" -gt "$PEAK_IN" ] && PEAK_IN=$RATE_IN
    [ "$RATE_OUT" -gt "$PEAK_OUT" ] && PEAK_OUT=$RATE_OUT
    [ "$RATE_BIN" -gt "$PEAK_BIN" ] && PEAK_BIN=$RATE_BIN
    [ "$RATE_BOUT" -gt "$PEAK_BOUT" ] && PEAK_BOUT=$RATE_BOUT
    push HIST_IN "$RATE_IN"; push HIST_OUT "$RATE_OUT"
    SAMPLES=$((SAMPLES + 1))
  fi
  [ "$S_clients_connected" -gt "$PEAK_CLIENTS" ] && PEAK_CLIENTS=$S_clients_connected
  PREV_AT=$now
  PREV_IN=$S_messages_received_total; PREV_OUT=$S_messages_sent_total
  PREV_BIN=$S_bytes_received_total; PREV_BOUT=$S_bytes_sent_total

  if [ -n "$LOGFILE" ]; then
    printf '%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s\n' "$(date +%Y-%m-%dT%H:%M:%S)" "$S_uptime_seconds" \
      "$S_clients_connected" "$S_sessions_count" "$RATE_IN" "$RATE_OUT" "$RATE_BIN" "$RATE_BOUT" \
      "$S_messages_dropped_total" "$S_messages_denied_total" "$S_auth_failures_total" "$S_memory_rss_bytes" >>"$LOGFILE"
  fi
  return 0
}

# ------------------------------------------------------------- the picture
render() {
  local out="" nl=$'\n' c issues=() human_in human_out

  human_time "$S_uptime_seconds"
  out="$out${BOLD}Kestrel performance console${RESET}   broker $HOST:$PORT   version $S_version   up $HT   $(date +%H:%M:%S)${CLEAR_EOL}$nl${CLEAR_EOL}$nl"

  # --- health, in plain words
  [ "$S_messages_dropped_total" -gt "$BASE_DROPPED" ] && issues+=("${RED}$((S_messages_dropped_total - BASE_DROPPED)) messages were dropped since you opened this (a client too slow, or a queue full)${RESET}")
  [ "$S_messages_denied_total" -gt "$BASE_DENIED" ] && issues+=("${YELLOW}$((S_messages_denied_total - BASE_DENIED)) actions were refused for lack of permission${RESET}")
  [ "$S_auth_failures_total" -gt "$BASE_AUTH" ] && issues+=("${YELLOW}$((S_auth_failures_total - BASE_AUTH)) failed logins (wrong password or user?)${RESET}")
  [ "$S_clients_refused_total" -gt "$BASE_REFUSED" ] && issues+=("${YELLOW}$((S_clients_refused_total - BASE_REFUSED)) connections were refused${RESET}")
  if [ "$S_clients_maximum" -gt 0 ] && [ $((S_clients_connected * 100 / S_clients_maximum)) -ge 80 ]; then
    issues+=("${YELLOW}connection limit almost reached ($S_clients_connected of $S_clients_maximum)${RESET}")
  fi
  out="$out${BOLD}HEALTH${RESET}${CLEAR_EOL}$nl"
  if [ "${#issues[@]}" -eq 0 ]; then
    out="$out  ${GREEN}$DOT all good${RESET}${DIM}  (nothing dropped, refused or failed since you opened this)${RESET}${CLEAR_EOL}$nl"
  else
    local i
    for i in "${issues[@]}"; do out="$out  $DOT $i${CLEAR_EOL}$nl"; done
  fi
  out="$out${CLEAR_EOL}$nl"

  # --- traffic
  out="$out${BOLD}TRAFFIC${RESET}   per second, now / peak / average since you opened this${CLEAR_EOL}$nl"
  local elapsed=$((SECONDS - START_AT)); [ "$elapsed" -lt 1 ] && elapsed=1
  local avg_in=$(( (S_messages_received_total - FIRST_IN) / elapsed ))
  local avg_out=$(( (S_messages_sent_total - FIRST_OUT) / elapsed ))
  local avg_bin=$(( (S_bytes_received_total - FIRST_BYTES_IN) / elapsed ))
  local avg_bout=$(( (S_bytes_sent_total - FIRST_BYTES_OUT) / elapsed ))
  spark HIST_IN; local sp_in=$SPARKLINE
  spark HIST_OUT; local sp_out=$SPARKLINE
  local line
  printf -v line '  messages in   %6s /s   peak %6s   avg %6s   %s' "$RATE_IN" "$PEAK_IN" "$avg_in" "$sp_in"
  out="$out$line${CLEAR_EOL}$nl"
  printf -v line '  messages out  %6s /s   peak %6s   avg %6s   %s' "$RATE_OUT" "$PEAK_OUT" "$avg_out" "$sp_out"
  out="$out$line${CLEAR_EOL}$nl"
  human_bytes "$RATE_BIN"; local a=$HB; human_bytes "$PEAK_BIN"; local b=$HB; human_bytes "$avg_bin"; local d=$HB
  printf -v line '  data in       %10s/s   peak %10s   avg %10s' "$a" "$b" "$d"
  out="$out$line${CLEAR_EOL}$nl"
  human_bytes "$RATE_BOUT"; a=$HB; human_bytes "$PEAK_BOUT"; b=$HB; human_bytes "$avg_bout"; d=$HB
  printf -v line '  data out      %10s/s   peak %10s   avg %10s' "$a" "$b" "$d"
  out="$out$line${CLEAR_EOL}$nl${CLEAR_EOL}$nl"

  # --- who is connected
  bar "$S_clients_connected" "$S_clients_maximum" 20
  out="$out${BOLD}CONNECTIONS${RESET}${CLEAR_EOL}$nl"
  printf -v line '  clients connected   %5s of %-5s %s   (peak %s)' "$S_clients_connected" "$S_clients_maximum" "$BAR" "$PEAK_CLIENTS"
  out="$out$line${CLEAR_EOL}$nl"
  human_bytes "$S_retained_bytes"
  printf -v line '  sessions kept       %5s       retained messages %s (%s)' "$S_sessions_count" "$S_retained_count" "$HB"
  out="$out$line${CLEAR_EOL}$nl${CLEAR_EOL}$nl"

  # --- memory
  out="$out${BOLD}MEMORY${RESET}${CLEAR_EOL}$nl"
  if [ "$S_memory_rss_bytes" -gt 0 ]; then
    human_bytes "$S_memory_rss_bytes"; out="$out  broker process     $HB${CLEAR_EOL}$nl"
  else
    out="$out  broker process     ${DIM}not reported on this system (Linux only)${RESET}${CLEAR_EOL}$nl"
  fi
  human_bytes "$S_memory_budget_used_bytes"
  out="$out  message budget     $HB in use${CLEAR_EOL}$nl${CLEAR_EOL}$nl"

  # --- totals
  out="$out${BOLD}SINCE THE BROKER STARTED${RESET}${CLEAR_EOL}$nl"
  out="$out  messages received $S_messages_received_total, sent $S_messages_sent_total; dropped $S_messages_dropped_total; refused for permission $S_messages_denied_total; failed logins $S_auth_failures_total; refused connections $S_clients_refused_total${CLEAR_EOL}$nl${CLEAR_EOL}$nl"

  if [ "$ONCE" = 0 ]; then
    out="$out${DIM}[c] clients  [k] disconnect one  [s] sessions  [u] users  [r] reload files  [q] quit      refreshes every ${INTERVAL}s${RESET}${CLEAR_EOL}$nl"
  fi
  printf '%s%s%s' "$HOME_CURSOR" "$out" "$CLEAR_REST"
}

# A short summary printed when you leave (and by --once).
summary() {
  [ -n "$FIRST_IN" ] || return 0
  local elapsed=$((SECONDS - START_AT)); [ "$elapsed" -lt 1 ] && elapsed=1
  human_time "$elapsed"
  echo "Summary of this measurement ($HT, $SAMPLES samples):"
  echo "  messages in:  $((S_messages_received_total - FIRST_IN)) in total, average $(( (S_messages_received_total - FIRST_IN) / elapsed ))/s, peak ${PEAK_IN}/s"
  echo "  messages out: $((S_messages_sent_total - FIRST_OUT)) in total, average $(( (S_messages_sent_total - FIRST_OUT) / elapsed ))/s, peak ${PEAK_OUT}/s"
  echo "  most clients connected at once: $PEAK_CLIENTS"
  [ -n "$LOGFILE" ] && echo "  every measurement was also written to $LOGFILE"
}

# ------------------------------------------------------- admin key actions
pause_key() { printf '\n%s' "${DIM}Press any key to go back...${RESET}"; read -rsn1 _; }
run_admin() { "$KESTREL" "${ADMIN[@]}" "$@" "${CONNOPTS[@]}"; }

action() { # key
  printf '%s%s' "$CLEAR_ALL" "$HOME_CURSOR$SHOW_CURSOR"
  case "$1" in
    c) echo "${BOLD}Connected clients${RESET}"; echo; run_admin clients list; pause_key ;;
    s) echo "${BOLD}Sessions (online and kept for offline clients)${RESET}"; echo; run_admin sessions list; pause_key ;;
    u) echo "${BOLD}Users${RESET}"; echo; run_admin users list; pause_key ;;
    r) echo "Reloading passwords, access rules and certificates..."; run_admin reload && echo "Done."; pause_key ;;
    k)
      echo "${BOLD}Disconnect a client${RESET}"; echo
      run_admin clients list
      echo
      local id answer
      read -r -p "Client id to disconnect (Enter to cancel): " id
      if [ -n "$id" ]; then
        read -r -p "Really disconnect '$id'? It may reconnect by itself. [y/N] " answer
        case "$answer" in y|Y|yes) run_admin clients kick "$id" ;; *) echo "Cancelled." ;; esac
      fi
      pause_key ;;
  esac
  printf '%s%s' "$HIDE_CURSOR" "$CLEAR_ALL"
}

# -------------------------------------------------------------------- main
if [ -n "$LOGFILE" ] && [ ! -s "$LOGFILE" ]; then
  echo "time,uptime_s,clients,sessions,msg_in_per_s,msg_out_per_s,bytes_in_per_s,bytes_out_per_s,dropped_total,denied_total,auth_failures_total,rss_bytes" >"$LOGFILE" || {
    echo "monitor.sh: cannot write to $LOGFILE" >&2; exit 1; }
fi

if [ "$ONCE" = 1 ]; then
  if ! measure; then echo "$ERROR" >&2; exit 1; fi
  sleep "$INTERVAL"
  if ! measure; then echo "$ERROR" >&2; exit 1; fi
  render
  echo
  summary
  exit 0
fi

if [ ! -t 0 ] || [ ! -t 1 ]; then
  echo "monitor.sh: the live console needs a terminal. Use --once for a single snapshot." >&2
  exit 1
fi

finish() { printf '%s' "$SHOW_CURSOR"; echo; summary; exit 0; }
trap finish INT TERM
printf '%s%s' "$HIDE_CURSOR" "$CLEAR_ALL"

while true; do
  if measure; then
    render
  else
    printf '%s%s%s%s\n' "$HOME_CURSOR" "${RED}$ERROR${RESET}" "$CLEAR_EOL" "$CLEAR_REST"
  fi
  key=""
  read -rsn1 -t "$INTERVAL" key
  case "$key" in
    q|Q) finish ;;
    c|s|u|r|k) action "$key" ;;
  esac
done
