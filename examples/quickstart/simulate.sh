#!/usr/bin/env bash
# Kestrel quick start, step 2: fake factory data.
#
# Publishes made-up readings from temperature/humidity sensors and from
# electric motors (pumps, fans), so you have something to look at. Every
# device is one MQTT client that sends one message per second:
#
#   demo/sensors/sensor-1   {"temp":22.4,"humidity":41.2}
#   demo/motors/motor-1     {"rpm":1480,"current":3.2,"vibration":0.8,"temp":54.1,"state":"RUNNING"}
#
# From time to time a motor develops a "fault": its vibration climbs, the
# state goes WARNING and then FAULT, and it recovers after a while.
#
# Start the broker first (`kestrel broker`), then run:   ./simulate.sh
# Stop with Ctrl-C.   More options:                       ./simulate.sh --help

usage() {
  cat <<'EOF'
Usage: simulate.sh [options]

What to simulate:
  -s, --sensors N     number of temperature/humidity sensors (default 3)
  -m, --motors N      number of motors (default 2)
  -i, --interval S    seconds between messages per device (default 1;
                      try 0.2 for more load; decimals are fine)
  -d, --duration S    stop by itself after S seconds (default: run until Ctrl-C)
      --no-faults     motors never fail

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
SENSORS=3
MOTORS=2
INTERVAL=1
DURATION=0
FAULTS=1
HOST=localhost
PORT=""
NOTLS=0
CONN=()        # options for kestrel pub: host, port, user, ca file ...
HEALTH=()      # options for kestrel health

while [ $# -gt 0 ]; do
  case "$1" in
    -s|--sensors)  SENSORS=${2:?"$1 needs a number"}; shift 2 ;;
    -m|--motors)   MOTORS=${2:?"$1 needs a number"}; shift 2 ;;
    -i|--interval) INTERVAL=${2:?"$1 needs a number of seconds"}; shift 2 ;;
    -d|--duration) DURATION=${2:?"$1 needs a number of seconds"}; shift 2 ;;
    --no-faults)   FAULTS=0; shift ;;
    -H|--host)     HOST=${2:?"$1 needs a host name"}; shift 2 ;;
    -p|--port)     PORT=${2:?"$1 needs a port number"}; shift 2 ;;
    -u|--username) CONN+=(-u "${2:?"$1 needs a user name"}"); shift 2 ;;
    --password-file) CONN+=(--password-file "${2:?"$1 needs a file"}"); shift 2 ;;
    --cafile)      CONN+=(--cafile "${2:?"$1 needs a file"}"); HEALTH+=(--cafile "$2"); shift 2 ;;
    --no-tls)      NOTLS=1; CONN+=(--no-tls); HEALTH+=(--no-tls); shift ;;
    -h|--help)     usage; exit 0 ;;
    *) echo "simulate.sh: unknown option '$1' (try --help)" >&2; exit 2 ;;
  esac
done

if [ -z "$PORT" ]; then
  if [ "$NOTLS" = 1 ]; then PORT=1883; else PORT=8883; fi
fi

# Plain whole numbers only, so a typo can't turn into a strange shell error.
case "$SENSORS$MOTORS" in *[!0-9]*|"") echo "simulate.sh: --sensors and --motors must be whole numbers" >&2; exit 2 ;; esac
if [ "$SENSORS" -gt 12 ] || [ "$MOTORS" -gt 12 ]; then
  echo "simulate.sh: at most 12 sensors and 12 motors (the broker accepts 32 connections per address by default)" >&2
  exit 2
fi
case "$INTERVAL" in ""|*[!0-9.]*|*.*.*) echo "simulate.sh: --interval must be a number like 1 or 0.5" >&2; exit 2 ;; esac
case "$DURATION" in ""|*[!0-9]*) echo "simulate.sh: --duration must be a whole number of seconds" >&2; exit 2 ;; esac

# ---------------------------------------------------- find the kestrel tool
find_kestrel() {
  if [ -n "${KESTREL:-}" ] && [ -x "$KESTREL" ]; then return 0; fi
  for candidate in kestrel ./kestrel ./target/release/kestrel; do
    if command -v "$candidate" >/dev/null 2>&1; then KESTREL=$(command -v "$candidate"); return 0; fi
  done
  return 1
}
if ! find_kestrel; then
  echo "I can't find the 'kestrel' programme." >&2
  echo "Install it first (see README.md), or run:  KESTREL=/path/to/kestrel ./simulate.sh" >&2
  exit 1
fi

# --------------------------------------------------------- is the broker up?
if ! "$KESTREL" health -a "$HOST:$PORT" ${HEALTH[@]+"${HEALTH[@]}"} --timeout 3s >/dev/null 2>&1; then
  echo "No broker answers at $HOST:$PORT." >&2
  echo "Open another terminal and start it with:   kestrel broker" >&2
  echo "(If it runs somewhere else, use --host and --port; see --help.)" >&2
  exit 1
fi

# ------------------------------------------------------------ the devices
# Each generator is a tiny awk programme that prints one JSON line per tick
# and keeps its own state, so values drift smoothly instead of jumping.
gen_sensor() { # seed
  awk -v seed="$1" -v interval="$INTERVAL" '
    BEGIN {
      srand(seed)
      temp = 19 + rand() * 6; hum = 35 + rand() * 20
      while (1) {
        temp += (rand() - 0.5) * 0.5 + (22 - temp) * 0.02
        hum  += (rand() - 0.5) * 1.6 + (45 - hum) * 0.02
        if (hum < 15) hum = 15
        if (hum > 90) hum = 90
        printf "{\"temp\":%.1f,\"humidity\":%.1f}\n", temp, hum
        fflush()
        system("sleep " interval)
      }
    }'
}

gen_motor() { # seed faults
  awk -v seed="$1" -v faults="$2" -v interval="$INTERVAL" '
    BEGIN {
      srand(seed)
      pi = 3.14159265; temp = 40; ep = 0; len = 24
      while (1) {
        vib = 0.6 + rand() * 0.5
        rpm = 1450 + (rand() - 0.5) * 30
        if (ep > 0) {                      # a fault is under way
          vib += 8.5 * sin(pi * (len - ep) / len)
          ep--
        } else if (faults && rand() < 0.02) {
          ep = len
        }
        state = "RUNNING"
        if (vib > 4.5) state = "WARNING"
        if (vib > 7.0) { state = "FAULT"; rpm = rpm * 0.8 }
        cur = rpm / 1450 * 3.2 + (rand() - 0.5) * 0.2
        temp += ((40 + rpm / 1450 * 18 + vib * 1.5) - temp) * 0.05
        printf "{\"rpm\":%d,\"current\":%.1f,\"vibration\":%.1f,\"temp\":%.1f,\"state\":\"%s\"}\n", rpm, cur, vib, temp, state
        fflush()
        system("sleep " interval)
      }
    }'
}

# Stop everything that we started, including the programmes inside pipelines.
children_of() { # PID -> the PIDs of its direct children
  if command -v pgrep >/dev/null 2>&1; then
    pgrep -P "$1" 2>/dev/null
  else                                   # a minimal system without procps: ask /proc
    local stat line rest
    for stat in /proc/[0-9]*/stat; do
      { read -r line <"$stat"; } 2>/dev/null || continue
      rest=${line##*) }
      set -- "$1" $rest
      if [ "${3:-}" = "$1" ]; then stat=${stat#/proc/}; echo "${stat%/stat}"; fi
    done
  fi
}
kill_tree() {
  local child
  for child in $(children_of "$1"); do kill_tree "$child"; done
  kill "$1" 2>/dev/null
}
cleanup() {
  trap '' INT TERM
  local pid
  for pid in $(jobs -p); do kill_tree "$pid"; done
  wait 2>/dev/null
  echo
  echo "Stopped. The simulated devices have disconnected."
  exit 0
}
trap cleanup INT TERM

echo "Kestrel simulator: $SENSORS sensors + $MOTORS motors -> $HOST:$PORT, one message every ${INTERVAL}s per device"
[ "$FAULTS" = 1 ] || echo "(motor faults are off)"
echo "Press Ctrl-C to stop."
echo

n=1
while [ "$n" -le "$SENSORS" ]; do
  name="sensor-$n"
  ( gen_sensor "$((n * 7 + 1))" |
      "$KESTREL" pub -H "$HOST" -p "$PORT" ${CONN[@]+"${CONN[@]}"} -i "sim-$name" -t "demo/sensors/$name" --stdin-line ) &
  echo "  started  $name   -> demo/sensors/$name"
  n=$((n + 1))
done

n=1
while [ "$n" -le "$MOTORS" ]; do
  name="motor-$n"
  ( gen_motor "$((n * 13 + 5))" "$FAULTS" |
      "$KESTREL" pub -H "$HOST" -p "$PORT" ${CONN[@]+"${CONN[@]}"} -i "sim-$name" -t "demo/motors/$name" --stdin-line ) &
  echo "  started  $name    -> demo/motors/$name"
  n=$((n + 1))
done

echo
echo "Now run ./dashboard.sh in another terminal to watch it live."

if [ "$DURATION" -gt 0 ]; then
  sleep "$DURATION" &
  wait $!
  cleanup
else
  # Wait until Ctrl-C. (If every device stops by itself, so do we.)
  wait
  echo "All devices stopped (the broker may have closed the connections)." >&2
  exit 1
fi
