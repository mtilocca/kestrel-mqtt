#!/usr/bin/env bash
# Kestrel quick start, step 3: a live dashboard in your terminal.
#
# Subscribes to the data that simulate.sh publishes (demo/sensors/# and
# demo/motors/#) and redraws a small screen once a second: the latest
# reading of every device as a number and a bar, whether the device is
# still sending, and a list of recent motor warnings and faults.
#
# Run it in its own terminal while ./simulate.sh is running:   ./dashboard.sh
# Quit with Ctrl-C.   More options:                              ./dashboard.sh --help

usage() {
  cat <<'EOF'
Usage: dashboard.sh [options]

  --once [SECONDS]    collect data for SECONDS (default 4), print one picture
                      and exit (handy for a quick check or for scripts)
  --no-color          plain text, no colours (also: set NO_COLOR=1)

Where the broker is (the defaults suit a broker on this same machine):
  -H, --host HOST     default: localhost
  -p, --port PORT     default: 8883 (1883 with --no-tls)
  -u, --username U    default on this machine: the "admin" user
      --password-file FILE
      --cafile FILE   the CA certificate that signed the broker's certificate
      --no-tls        talk plain text to a broker with a plain listener

  -h, --help          show this help

The client programme is looked up as: $KESTREL, "kestrel" on your PATH,
./kestrel, ./target/release/kestrel.
EOF
}

# ---------------------------------------------------------------- arguments
HOST=localhost
PORT=""
NOTLS=0
ONCE=0
ONCE_SECONDS=4
COLOR=1
CONN=()
HEALTH=()

while [ $# -gt 0 ]; do
  case "$1" in
    --once)
      ONCE=1; shift
      case "${1:-}" in ""|-*) ;; *[!0-9]*) echo "dashboard.sh: --once takes a whole number of seconds" >&2; exit 2 ;; *) ONCE_SECONDS=$1; shift ;; esac ;;
    --no-color|--no-colour) COLOR=0; shift ;;
    -H|--host)     HOST=${2:?"$1 needs a host name"}; shift 2 ;;
    -p|--port)     PORT=${2:?"$1 needs a port number"}; shift 2 ;;
    -u|--username) CONN+=(-u "${2:?"$1 needs a user name"}"); shift 2 ;;
    --password-file) CONN+=(--password-file "${2:?"$1 needs a file"}"); shift 2 ;;
    --cafile)      CONN+=(--cafile "${2:?"$1 needs a file"}"); HEALTH+=(--cafile "$2"); shift 2 ;;
    --no-tls)      NOTLS=1; CONN+=(--no-tls); HEALTH+=(--no-tls); shift ;;
    -h|--help)     usage; exit 0 ;;
    *) echo "dashboard.sh: unknown option '$1' (try --help)" >&2; exit 2 ;;
  esac
done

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
  echo "Install it first (see README.md), or run:  KESTREL=/path/to/kestrel ./dashboard.sh" >&2
  exit 1
fi

if ! "$KESTREL" health -a "$HOST:$PORT" ${HEALTH[@]+"${HEALTH[@]}"} --timeout 3s >/dev/null 2>&1; then
  echo "No broker answers at $HOST:$PORT." >&2
  echo "Open another terminal and start it with:   kestrel broker" >&2
  exit 1
fi

# ------------------------------------------------------- looks: colours, bars
if [ -t 1 ] && [ "$COLOR" = 1 ] && [ -z "${NO_COLOR:-}" ]; then
  RED=$'\033[31m'; GREEN=$'\033[32m'; YELLOW=$'\033[33m'; BLUE=$'\033[34m'
  BOLD=$'\033[1m'; DIM=$'\033[2m'; RESET=$'\033[0m'
else
  RED=; GREEN=; YELLOW=; BLUE=; BOLD=; DIM=; RESET=
fi
case "${LC_ALL:-${LC_CTYPE:-${LANG:-}}}" in
  *UTF-8*|*utf-8*|*UTF8*|*utf8*) FULL="█"; EMPTY="░"; DOT="●"; RING="○"; DEG="°C" ;;
  *) FULL="#"; EMPTY="-"; DOT="*"; RING="o"; DEG="C" ;;
esac
if [ -t 1 ]; then
  HOME_CURSOR=$'\033[H'; CLEAR_EOL=$'\033[K'; CLEAR_REST=$'\033[J'
  HIDE_CURSOR=$'\033[?25l'; SHOW_CURSOR=$'\033[?25h'
else
  HOME_CURSOR=; CLEAR_EOL=; CLEAR_REST=; HIDE_CURSOR=; SHOW_CURSOR=
fi

# bar VALUE LOW HIGH WIDTH  ->  BAR (a row of WIDTH characters, filled in proportion)
bar() {
  local v=${1%%.*} lo=$2 hi=$3 w=$4 n i
  v=${v:-0}
  n=$(( (v - lo) * w / (hi - lo) ))
  [ "$n" -lt 0 ] && n=0
  [ "$n" -gt "$w" ] && n=$w
  BAR=""; i=0
  while [ "$i" -lt "$w" ]; do
    if [ "$i" -lt "$n" ]; then BAR="$BAR$FULL"; else BAR="$BAR$EMPTY"; fi
    i=$((i + 1))
  done
}

# level VALUE WARN BAD  ->  C (green below WARN, yellow below BAD, red from BAD)
level() {
  local v=${1%%.*}
  v=${v:-0}
  if   [ "$v" -ge "$3" ]; then C=$RED
  elif [ "$v" -ge "$2" ]; then C=$YELLOW
  else C=$GREEN; fi
}

# ------------------------------------------------------------ reading data
SENSOR_LIST=" "
MOTOR_LIST=" "
EVENTS=()
MSGS=0

# jnum NAME / jstr NAME  ->  REPLY, taken from the JSON in $payload
jnum() {
  local re="\"$1\":(-?[0-9]+(\\.[0-9]+)?)"
  if [[ $payload =~ $re ]]; then REPLY=${BASH_REMATCH[1]}; else REPLY=""; fi
}
jstr() {
  local re="\"$1\":\"([^\"]*)\""
  if [[ $payload =~ $re ]]; then REPLY=${BASH_REMATCH[1]}; else REPLY=""; fi
}

# Values live in variables named V_<kind>_<device>_<field>; the second the
# last message arrived is T_<kind>_<device>.
handle() { # "topic payload"
  topic=${1%% *}
  payload=${1#* }
  local kind name id field
  case "$topic" in
    demo/sensors/*) kind=sensor; name=${topic#demo/sensors/} ;;
    demo/motors/*)  kind=motor;  name=${topic#demo/motors/} ;;
    *) return ;;
  esac
  case "$name" in ""|*/*) return ;; esac
  id=${name//[^A-Za-z0-9]/_}
  MSGS=$((MSGS + 1))
  printf -v "T_${kind}_$id" '%s' "$SECONDS"
  if [ "$kind" = sensor ]; then
    case "$SENSOR_LIST" in *" $name "*) ;; *) SENSOR_LIST="$SENSOR_LIST$name " ;; esac
    for field in temp humidity; do jnum "$field"; printf -v "V_${kind}_${id}_$field" '%s' "$REPLY"; done
  else
    case "$MOTOR_LIST" in *" $name "*) ;; *) MOTOR_LIST="$MOTOR_LIST$name " ;; esac
    for field in rpm current vibration temp; do jnum "$field"; printf -v "V_${kind}_${id}_$field" '%s' "$REPLY"; done
    jstr state
    local new=$REPLY old="V_${kind}_${id}_state"
    old=${!old}
    if [ -n "$old" ] && [ "$old" != "$new" ]; then
      jnum vibration
      EVENTS+=("$(date +%H:%M:%S)  $name: $old -> $new (vibration $REPLY mm/s)")
    fi
    printf -v "V_${kind}_${id}_state" '%s' "$new"
  fi
}

# ------------------------------------------------------------- the picture
age_text() { # kind id  ->  AGE_TEXT
  local t="T_$1_$2"
  local age=$((SECONDS - ${!t:-0}))
  if [ "$age" -le 5 ]; then AGE_TEXT="${GREEN}$DOT live${RESET}"
  else AGE_TEXT="${YELLOW}$RING quiet for ${age}s${RESET}"; fi
}

LAST_RENDER_MSGS=0
LAST_RENDER_AT=$SECONDS
RATE=0

render() {
  local out="" nl=$'\n' name id v c line elapsed
  elapsed=$((SECONDS - LAST_RENDER_AT))
  if [ "$elapsed" -ge 1 ]; then
    RATE=$(( (MSGS - LAST_RENDER_MSGS) / elapsed ))
    LAST_RENDER_MSGS=$MSGS; LAST_RENDER_AT=$SECONDS
  fi

  out="$out${BOLD}Kestrel live dashboard${RESET}   broker $HOST:$PORT   $(date +%H:%M:%S)   ${RATE} msg/s   ${MSGS} received${CLEAR_EOL}$nl"
  out="$out${DIM}Ctrl-C to quit${RESET}${CLEAR_EOL}$nl${CLEAR_EOL}$nl"

  out="$out${BOLD}SENSORS${RESET}${CLEAR_EOL}$nl"
  if [ "$SENSOR_LIST" = " " ]; then
    out="$out  waiting for data... start ./simulate.sh in another terminal${CLEAR_EOL}$nl"
  fi
  for name in $SENSOR_LIST; do
    id=${name//[^A-Za-z0-9]/_}
    v="V_sensor_${id}_temp"; local temp=${!v}
    v="V_sensor_${id}_humidity"; local hum=${!v}
    age_text sensor "$id"
    level "${temp:-0}" 27 31; c=$C
    local tbar hbar hc
    bar "${temp:-0}" 10 40 10; tbar=$BAR
    bar "${hum:-0}" 0 100 10; hbar=$BAR
    hc=$GREEN
    if [ "${hum%%.*}" -lt 30 ] 2>/dev/null || [ "${hum%%.*}" -gt 65 ] 2>/dev/null; then hc=$YELLOW; fi
    printf -v line '  %-10s %s%5s %s%s %s   %s%3s %%%s %s   %s' "$name" "$c" "${temp:--}" "$DEG" "$RESET" "$tbar" "$hc" "${hum%%.*}" "$RESET" "$hbar" "$AGE_TEXT"
    out="$out$line${CLEAR_EOL}$nl"
  done
  out="$out${CLEAR_EOL}$nl"

  out="$out${BOLD}MOTORS${RESET}${CLEAR_EOL}$nl"
  if [ "$MOTOR_LIST" = " " ]; then
    out="$out  waiting for data...${CLEAR_EOL}$nl"
  fi
  for name in $MOTOR_LIST; do
    id=${name//[^A-Za-z0-9]/_}
    v="V_motor_${id}_rpm"; local rpm=${!v}
    v="V_motor_${id}_current"; local amps=${!v}
    v="V_motor_${id}_vibration"; local vib=${!v}
    v="V_motor_${id}_temp"; local mtemp=${!v}
    v="V_motor_${id}_state"; local state=${!v}
    age_text motor "$id"
    case "$state" in
      RUNNING) c=$GREEN ;;
      WARNING) c="$YELLOW$BOLD" ;;
      FAULT)   c="$RED$BOLD" ;;
      *)       c=$DIM ;;
    esac
    local rbar abar vbar tbar2 mc
    bar "${rpm:-0}" 0 1800 8; rbar=$BAR
    bar "${amps:-0}" 0 6 8; abar=$BAR
    printf -v line '  %-10s %s%-8s%s %5s rpm %s   %4s A %s   %s' "$name" "$c" "${state:--}" "$RESET" "${rpm:--}" "$rbar" "${amps:--}" "$abar" "$AGE_TEXT"
    out="$out$line${CLEAR_EOL}$nl"
    level "${vib:-0}" 5 7; c=$C
    bar "${vib:-0}" 0 10 8; vbar=$BAR
    level "${mtemp:-0}" 60 75; mc=$C
    bar "${mtemp:-0}" 20 100 8; tbar2=$BAR
    printf -v line '  %-10s vibration %s%4s mm/s%s %s   temp %s%5s %s%s %s' "" "$c" "${vib:--}" "$RESET" "$vbar" "$mc" "${mtemp:--}" "$DEG" "$RESET" "$tbar2"
    out="$out$line${CLEAR_EOL}$nl"
  done
  out="$out${CLEAR_EOL}$nl"

  out="$out${BOLD}RECENT MOTOR EVENTS${RESET}${CLEAR_EOL}$nl"
  if [ "${#EVENTS[@]}" -eq 0 ]; then
    out="$out  none yet (faults appear every minute or so)${CLEAR_EOL}$nl"
  else
    local first=$(( ${#EVENTS[@]} > 6 ? ${#EVENTS[@]} - 6 : 0 )) i
    for ((i = ${#EVENTS[@]} - 1; i >= first; i--)); do
      out="$out  ${EVENTS[$i]}${CLEAR_EOL}$nl"
    done
  fi
  printf '%s%s%s' "$HOME_CURSOR" "$out" "$CLEAR_REST"
}

# -------------------------------------------------------------------- main
cleanup() { printf '%s' "$SHOW_CURSOR"; }
trap cleanup EXIT
trap 'exit 0' INT TERM

SUB=(sub -H "$HOST" -p "$PORT" ${CONN[@]+"${CONN[@]}"} -t 'demo/sensors/#' -t 'demo/motors/#' -v)
if [ "$ONCE" = 1 ]; then SUB+=(-W "$ONCE_SECONDS"); fi
exec 3< <("$KESTREL" "${SUB[@]}" 2>&1)

printf '%s%s' "$HIDE_CURSOR" "$([ -t 1 ] && printf '\033[2J')"
last_drawn=-1
pending=""
while true; do
  line=""
  read -r -t 1 -u 3 line
  rc=$?
  if [ "$rc" -eq 0 ]; then
    line="$pending$line"; pending=""
    case "$line" in
      demo/*) handle "$line" ;;
      "") ;;
      *) printf '%s\n' "$line" >&2 ;;   # an error message from the subscriber
    esac
  elif [ "$rc" -le 128 ]; then
    break                                # the subscriber ended
  else
    pending="$pending$line"              # timed out in the middle of a line: keep the start
  fi
  if [ "$ONCE" = 0 ] && [ "$SECONDS" -ne "$last_drawn" ]; then
    last_drawn=$SECONDS
    render
  fi
done

render
if [ "$ONCE" = 0 ]; then
  echo
  echo "The connection to the broker was closed."
fi
