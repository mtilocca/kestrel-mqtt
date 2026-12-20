#!/usr/bin/env bash
# Runs the Kestrel benchmark matrix, for Kestrel and for Mosquitto, under
# memory caps, and writes results/<date>-<host>/ (see scripts/bench/README.md).
#
#   scripts/bench/run-matrix.sh                  # the full matrix (about 40 minutes)
#   scripts/bench/run-matrix.sh --quick          # a few minutes, to check the setup
#   scripts/bench/run-matrix.sh --only kestrel   # skip Mosquitto
#
# Safe by design: everything it starts lives in a scratch directory under
# $TMPDIR (never ~/.local/state/kestrel), needs no sudo, refuses to run when
# its ports are busy, and stops everything it started when it ends or when
# you press Ctrl-C.
#
# Works with bash 3.2 and newer (macOS and Linux).
set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"

# --- options -----------------------------------------------------------------
KESTREL="${KESTREL:-}"
MOSQUITTO="${MOSQUITTO:-}"
ONLY=""                       # kestrel | mosquitto | "" (both)
CAPS="256M 512M"
DURATION=15
WARMUP=3
CONNECTIONS=1000
QUICK=0
OUT=""
PORT_BASE=41000               # plain = base+883, TLS = base+883+5000: 41883 and 46883
PIN=0
THREADS=0
KESTREL_PERSISTENCE=off
KEEP=0

usage() {
  cat <<'EOF'
usage: run-matrix.sh [options]
  --quick                 3 s runs, 200 connections, one memory cap: a smoke test (a few minutes)
  --only kestrel|mosquitto   measure one broker only
  --kestrel PATH          the kestrel binary (default: target/release/kestrel, then `kestrel` in PATH)
  --mosquitto PATH        the mosquitto binary (default: `mosquitto` in PATH; skipped if absent)
  --caps "256M 512M"      memory caps to test, or "none" for no cap
  --duration SECONDS      measured seconds per run (default 15)
  --warmup SECONDS        warm-up seconds per run (default 3)
  --connections N         connections for the connection test (default 1000)
  --out DIR               results directory (default: results/<date>-<host> under the current directory)
  --pin                   pin the brokers and the load generator to separate CPUs (needs taskset, 4+ CPUs)
  --threads N             worker threads of the load generator (default: one per CPU)
  --port-base N           ports N+883 (plain) and N+5883 (TLS) (default 41000)
  --kestrel-persistence on|off   Kestrel's [persistence] (default off, like Mosquitto's `persistence false`)
  --keep-scratch          don't delete the scratch directory at the end
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --quick) QUICK=1 ;;
    --only) ONLY="${2:-}"; shift ;;
    --kestrel) KESTREL="${2:-}"; shift ;;
    --mosquitto) MOSQUITTO="${2:-}"; shift ;;
    --caps) CAPS="${2:-}"; shift ;;
    --duration) DURATION="${2:-}"; shift ;;
    --warmup) WARMUP="${2:-}"; shift ;;
    --connections) CONNECTIONS="${2:-}"; shift ;;
    --out) OUT="${2:-}"; shift ;;
    --pin) PIN=1 ;;
    --threads) THREADS="${2:-}"; shift ;;
    --port-base) PORT_BASE="${2:-}"; shift ;;
    --kestrel-persistence) KESTREL_PERSISTENCE="${2:-}"; shift ;;
    --keep-scratch) KEEP=1 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
  shift
done

PLAIN_PORT=$((PORT_BASE + 883))
TLS_PORT=$((PORT_BASE + 5883))

# The matrix (docs/benchmarks.md "What the matrix is").
TRANSPORTS="plain tls"
QOSES="0 1"
PAYLOADS="64 1024"
if [ "$QUICK" = 1 ]; then
  DURATION=3; WARMUP=1; CONNECTIONS=200
  CAPS="256M"
  PAYLOADS="64"
fi

say() { printf '%s\n' "$*"; }
warn() { printf 'WARNING: %s\n' "$*" >&2; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

# --- find the programs ---------------------------------------------------------
if [ -z "$KESTREL" ]; then
  if [ -x "$ROOT/target/release/kestrel" ]; then KESTREL="$ROOT/target/release/kestrel"
  elif command -v kestrel >/dev/null 2>&1; then KESTREL="$(command -v kestrel)"
  else die "no kestrel binary: build one (cargo build --release -p kestrel-mqtt) or pass --kestrel PATH"; fi
fi
[ -x "$KESTREL" ] || die "$KESTREL is not executable"
"$KESTREL" bench --help >/dev/null 2>&1 || die "$KESTREL has no \`bench\` command (built without the bench feature?)"
if [ -z "$MOSQUITTO" ]; then MOSQUITTO="$(command -v mosquitto 2>/dev/null || true)"; fi

RUN_KESTREL=1; RUN_MOSQUITTO=1
[ "$ONLY" = "kestrel" ] && RUN_MOSQUITTO=0
[ "$ONLY" = "mosquitto" ] && RUN_KESTREL=0
if [ "$RUN_MOSQUITTO" = 1 ] && [ -z "$MOSQUITTO" ]; then
  warn "mosquitto not found: measuring Kestrel only (install it, or pass --mosquitto PATH, to compare)"
  RUN_MOSQUITTO=0
fi
[ "$RUN_KESTREL" = 1 ] || [ "$RUN_MOSQUITTO" = 1 ] || die "nothing to measure"

# --- scratch space, cleanup ------------------------------------------------------
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/kestrel-bench.XXXXXX")" || die "cannot create a scratch directory"
chmod 700 "$SCRATCH"
mkdir -p "$SCRATCH/state" "$SCRATCH/client-state"
chmod 700 "$SCRATCH/state" "$SCRATCH/client-state"
BROKER_PID=""
CONTAINER=""

stop_broker() {
  if [ -n "$CONTAINER" ]; then
    docker rm -f "$CONTAINER" >/dev/null 2>&1
    CONTAINER=""
  fi
  if [ -n "$BROKER_PID" ]; then
    kill "$BROKER_PID" 2>/dev/null
    # Give it a moment to stop gracefully, then insist.
    n=0
    while kill -0 "$BROKER_PID" 2>/dev/null && [ $n -lt 50 ]; do sleep 0.1; n=$((n + 1)); done
    kill -9 "$BROKER_PID" 2>/dev/null
    wait "$BROKER_PID" 2>/dev/null
    BROKER_PID=""
  fi
  if [ -n "${LAUNCH_PID:-}" ]; then
    kill "$LAUNCH_PID" 2>/dev/null
    wait "$LAUNCH_PID" 2>/dev/null
    LAUNCH_PID=""
  fi
}
cleanup() {
  stop_broker
  if [ "$KEEP" = 1 ]; then say "scratch directory kept: $SCRATCH"; else rm -rf "$SCRATCH"; fi
}
trap cleanup EXIT
trap 'echo; echo "interrupted"; exit 130' INT TERM

# --- ports must be free -------------------------------------------------------------
port_busy() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }
for p in "$PLAIN_PORT" "$TLS_PORT"; do
  if port_busy "$p"; then die "port $p is already in use: stop what uses it or pass --port-base"; fi
done

# --- file descriptors ------------------------------------------------------------------
hard="$(ulimit -Hn 2>/dev/null || echo 1024)"
if [ "$hard" = "unlimited" ] || [ "$hard" -ge 8192 ] 2>/dev/null; then ulimit -n 8192 2>/dev/null; else ulimit -n "$hard" 2>/dev/null; fi
if [ "$(ulimit -n)" -lt $((CONNECTIONS + 200)) ] 2>/dev/null; then
  warn "only $(ulimit -n) file descriptors: the $CONNECTIONS-connection test may fail on this machine (ulimit -n)"
fi

# --- results directory --------------------------------------------------------------------
[ -n "$OUT" ] || OUT="results/$(date +%Y-%m-%d)-$(hostname -s 2>/dev/null || hostname)"
mkdir -p "$OUT/runs" || die "cannot create $OUT"
OUT="$(cd "$OUT" && pwd)"
CSV="$OUT/results.csv"
: > "$CSV"
FAILS="$OUT/failed-runs.txt"
: > "$FAILS"

# --- memory cap method ----------------------------------------------------------------------
CAP_METHOD=none
if command -v systemd-run >/dev/null 2>&1 && systemd-run --user --scope --quiet -p MemoryMax=64M true >/dev/null 2>&1; then
  CAP_METHOD=systemd
elif [ "$(uname -s)" = Linux ] && command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
  # (Linux only: the host binary runs in the container, on the host network.)
  CAP_METHOD=docker
fi
case "$CAPS" in
  none) CAP_METHOD=none; CAPS="none" ;;
esac
if [ "$CAP_METHOD" = none ] && [ "$CAPS" != "none" ]; then
  warn "no way to cap memory here (no \`systemd-run --user\` scope, no docker): brokers run WITHOUT a limit,"
  warn "so the 256M / 512M labels only name the runs, they do not limit anything. (On Linux with systemd this works without root.)"
  CAPS="uncapped"
fi

# --- pinning ----------------------------------------------------------------------------------
BROKER_PIN=""; GEN_PIN=""
if [ "$PIN" = 1 ]; then
  ncpu="$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)"
  if command -v taskset >/dev/null 2>&1 && [ "$ncpu" -ge 4 ]; then
    half=$((ncpu / 2))
    GEN_PIN="taskset -c 0-$((half - 1))"
    BROKER_PIN="taskset -c ${half}-$((ncpu - 1))"
  else
    warn "--pin needs taskset and 4 or more CPUs: not pinning"
  fi
fi

# --- environment record ---------------------------------------------------------------------------
record_env() {
  {
    echo "date:          $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "host:          $(hostname)"
    echo "uname -a:      $(uname -a)"
    echo "kernel:        $(uname -r)"
    echo "run options:   duration=${DURATION}s warmup=${WARMUP}s connections=$CONNECTIONS caps='$CAPS' quick=$QUICK pin=$PIN threads=$THREADS"
    echo "ports:         plain $PLAIN_PORT, TLS $TLS_PORT (127.0.0.1)"
    echo "memory cap:    method=$CAP_METHOD"
    echo "ulimit -n:     $(ulimit -n)"
    echo "kestrel:       $("$KESTREL" --version 2>&1)  ($KESTREL)"
    if git -C "$ROOT" rev-parse --short HEAD >/dev/null 2>&1; then
      echo "git commit:    $(git -C "$ROOT" rev-parse --short HEAD)$(git -C "$ROOT" diff --quiet 2>/dev/null || echo ' (+uncommitted changes)')"
    fi
    echo "kestrel persistence: $KESTREL_PERSISTENCE"
    if [ -n "$MOSQUITTO" ]; then echo "mosquitto:     $("$MOSQUITTO" -h 2>&1 | head -1)  ($MOSQUITTO)"; fi
    echo "openssl:       $(openssl version 2>&1)"
    echo "systemd-run:   $(systemd-run --version 2>&1 | head -1)"
    echo "docker:        $(docker --version 2>&1)"
    echo "governor:      $(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo unknown)"
    echo "load average:  $(uptime)"
    echo
    echo "--- lscpu"; lscpu 2>&1 || sysctl -n machdep.cpu.brand_string hw.ncpu hw.memsize 2>&1
    echo
    echo "--- free -h"; free -h 2>&1 || vm_stat 2>&1 | head -5
    echo
    echo "--- /proc/cpuinfo (model)"; grep -m4 -E 'model name|Hardware|Model|Features' /proc/cpuinfo 2>&1
    echo
    echo "--- cgroup"; cat /proc/self/cgroup 2>&1; stat -fc %T /sys/fs/cgroup 2>&1
  } > "$OUT/env.txt" 2>&1
}

# --- certificates (the same pair for both brokers) ----------------------------------------------------
HAVE_TLS=0
make_certs() {
  command -v openssl >/dev/null 2>&1 || { warn "no openssl: skipping the TLS runs"; return; }
  (
    cd "$SCRATCH" || exit 1
    openssl ecparam -name prime256v1 -genkey -noout -out ca.key &&
    openssl req -x509 -new -key ca.key -sha256 -days 3 -subj "/CN=kestrel-bench-ca" -out ca.pem &&
    openssl ecparam -name prime256v1 -genkey -noout -out server.key &&
    openssl req -new -key server.key -subj "/CN=localhost" -out server.csr &&
    printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=serverAuth\n' > ext.cnf &&
    openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 3 -sha256 -extfile ext.cnf -out server.pem &&
    chmod 600 server.key ca.key
  ) >/dev/null 2>&1 && HAVE_TLS=1
  [ "$HAVE_TLS" = 1 ] || warn "could not create the test certificates: skipping the TLS runs"
}

# --- starting brokers -------------------------------------------------------------------------------------
LAUNCH_PID=""
# launch NAME CAP COMMAND... : starts the broker under the memory cap; sets BROKER_PID.
launch() {
  name="$1"; cap="$2"; shift 2
  logfile="$SCRATCH/$name.log"
  if [ "$CAP_METHOD" = systemd ] && [ "$cap" != none ] && [ "$cap" != uncapped ]; then
    # --scope runs the command inside a new cgroup scope (the command replaces
    # systemd-run, so $! is the broker's own pid). MemorySwapMax=0: no swap,
    # like a gateway; the memory limit is hard.
    # shellcheck disable=SC2086  # BROKER_PIN is a word list ("taskset -c 2-3") or empty
    systemd-run --user --scope --quiet -p "MemoryMax=$cap" -p MemorySwapMax=0 -- $BROKER_PIN "$@" >"$logfile" 2>&1 &
    BROKER_PID=$!
  elif [ "$CAP_METHOD" = docker ] && [ "$cap" != none ] && [ "$cap" != uncapped ]; then
    CONTAINER="kestrel-bench-$name-$$"
    case "$name" in
      kestrel) image="debian:stable-slim" ;;
      *) image="eclipse-mosquitto:2" ;;
    esac
    # Same paths inside the container, host network (loopback ports as on the host).
    # shellcheck disable=SC2086  # DOCKER_ENV is a word list
    docker run -d --rm --name "$CONTAINER" --memory "$cap" --memory-swap "$cap" --network host \
      -v "$SCRATCH:$SCRATCH" -v "$KESTREL:$KESTREL:ro" $DOCKER_ENV "$image" "$@" >"$logfile" 2>&1 || true
    BROKER_PID="$(docker inspect -f '{{.State.Pid}}' "$CONTAINER" 2>/dev/null || true)"
    [ "$BROKER_PID" = 0 ] && BROKER_PID=""
    [ -n "$BROKER_PID" ] || { stop_broker; return 1; }
  else
    $BROKER_PIN "$@" >"$logfile" 2>&1 &
    BROKER_PID=$!
  fi
  # Wait until it listens (or died).
  n=0
  while [ $n -lt 300 ]; do
    if port_busy "$PLAIN_PORT"; then break; fi
    if [ -n "$BROKER_PID" ] && ! kill -0 "$BROKER_PID" 2>/dev/null && [ -z "$CONTAINER" ]; then
      warn "$name stopped at start-up; its output:"; sed 's/^/    /' "$logfile" >&2
      BROKER_PID=""; return 1
    fi
    sleep 0.1; n=$((n + 1))
  done
  port_busy "$PLAIN_PORT" || { warn "$name did not start listening on $PLAIN_PORT"; stop_broker; return 1; }
  return 0
}

# What limit really applies to the broker process (cgroup v2 memory.max, or docker's).
applied_cap() {
  if [ -n "$CONTAINER" ]; then
    docker inspect -f '{{.HostConfig.Memory}}' "$CONTAINER" 2>/dev/null; return
  fi
  cg="$(sed -n 's/^0:://p' "/proc/$BROKER_PID/cgroup" 2>/dev/null | head -1)"
  if [ -n "$cg" ] && [ -r "/sys/fs/cgroup$cg/memory.max" ]; then cat "/sys/fs/cgroup$cg/memory.max"; else echo "unknown"; fi
}

start_kestrel() { # cap
  conf="$SCRATCH/kestrel.toml"
  sed -e "s#127.0.0.1:18883#127.0.0.1:$TLS_PORT#" -e "s#127.0.0.1:11883#127.0.0.1:$PLAIN_PORT#" "$HERE/kestrel-bench.toml" > "$conf"
  if [ "$HAVE_TLS" = 1 ]; then
    printf '\n[tls]\ncert_file = "%s"\nkey_file = "%s"\n' "$SCRATCH/server.pem" "$SCRATCH/server.key" >> "$conf"
  fi
  # Persistence exists from 0.2.0: switch it off (or on) if this binary knows the section.
  cp "$conf" "$conf.try"
  printf '\n[persistence]\nenabled = %s\n' "$([ "$KESTREL_PERSISTENCE" = on ] && echo true || echo false)" >> "$conf.try"
  if KESTREL_STATE_DIR="$SCRATCH/state" "$KESTREL" broker check-config -c "$conf.try" >/dev/null 2>&1; then
    mv "$conf.try" "$conf"
  else
    rm -f "$conf.try"
    KESTREL_PERSISTENCE="n/a (this binary has no [persistence])"
  fi
  rm -rf "$SCRATCH/state"; mkdir -m 700 "$SCRATCH/state"
  DOCKER_ENV="-e KESTREL_STATE_DIR=$SCRATCH/state -e KESTREL_CONFIG=$conf"
  launch kestrel "$1" env KESTREL_STATE_DIR="$SCRATCH/state" KESTREL_CONFIG="$conf" "$KESTREL" broker -c "$conf"
}

start_mosquitto() { # cap
  conf="$SCRATCH/mosquitto.conf"
  sed -e "s#@PLAIN_PORT@#$PLAIN_PORT#" -e "s#@TLS_PORT@#$TLS_PORT#" \
      -e "s#@CA@#$SCRATCH/ca.pem#" -e "s#@CERT@#$SCRATCH/server.pem#" -e "s#@KEY@#$SCRATCH/server.key#" \
      "$HERE/mosquitto-bench.conf" > "$conf"
  if [ "$HAVE_TLS" = 0 ]; then
    # No certificates: drop the TLS listener block.
    awk '/BEGIN-TLS/ {skip=1} !skip {print} /END-TLS/ {skip=0}' "$HERE/mosquitto-bench.conf" |
      sed -e "s#@PLAIN_PORT@#$PLAIN_PORT#" > "$conf"
  fi
  DOCKER_ENV=""
  launch mosquitto "$1" "$MOSQUITTO" -c "$conf"
}

# --- one benchmark run --------------------------------------------------------------------------------------
TOTAL_RUNS=0
RUN_NO=0
# bench_run BROKER CAP TRANSPORT TAG args... : one `kestrel bench`; results into runs/ and results.csv.
bench_run() {
  broker="$1"; cap="$2"; transport="$3"; tag="$4"; shift 4
  RUN_NO=$((RUN_NO + 1))
  name="$broker-$cap-$transport-$tag"
  if [ "$transport" = tls ]; then
    conn="--cafile $SCRATCH/ca.pem -H 127.0.0.1 -p $TLS_PORT"
  else
    conn="--no-tls -H 127.0.0.1 -p $PLAIN_PORT"
  fi
  printf '[%d/%d] %s ... ' "$RUN_NO" "$TOTAL_RUNS" "$name"
  start_t=$(date +%s)
  # The broker must be alive: a memory-capped broker that was killed is a result too.
  if ! kill -0 "$BROKER_PID" 2>/dev/null && [ -z "$CONTAINER" ]; then
    say "SKIPPED (the broker is not running: killed by the memory cap?)"
    echo "$name: broker not running before the run (killed by the memory cap?)" >> "$FAILS"
    return
  fi
  if [ "$broker" = kestrel ]; then kestrel_stats "$OUT/runs/$name.kestrel-stats-before.json"; fi
  # shellcheck disable=SC2086  # $conn and $GEN_PIN are word lists on purpose
  KESTREL_STATE_DIR="$SCRATCH/client-state" $GEN_PIN "$KESTREL" bench $conn \
    --broker-pid "$BROKER_PID" --threads "$THREADS" --no-admin-stats \
    --label "$broker:$cap:$transport:$tag" --json --csv-out "$CSV" "$@" \
    > "$OUT/runs/$name.json" 2> "$OUT/runs/$name.err"
  code=$?
  if [ "$broker" = kestrel ]; then kestrel_stats "$OUT/runs/$name.kestrel-stats-after.json"; fi
  alive=yes
  if ! kill -0 "$BROKER_PID" 2>/dev/null && [ -z "$CONTAINER" ]; then alive=NO; fi
  if [ "$code" != 0 ]; then
    say "FAILED (exit $code): $(head -c 300 "$OUT/runs/$name.err" | tr '\n' ' ')"
    echo "$name: exit $code: $(head -c 400 "$OUT/runs/$name.err" | tr '\n' ' ')" >> "$FAILS"
  else
    say "ok ($(( $(date +%s) - start_t )) s)"
  fi
  if [ "$alive" = NO ]; then
    warn "the broker died during $name (out of memory under the cap?): restarting it"
    echo "$name: BROKER DIED during this run" >> "$FAILS"
    restart_broker
  fi
}

# `kestrel admin stats` on Kestrel (development admin user from the state directory,
# the benchmark CA). Silent when it doesn't work.
kestrel_stats() { # file
  [ "$HAVE_TLS" = 1 ] || return 0
  [ -r "$SCRATCH/state/admin-password" ] || return 0
  KESTREL_STATE_DIR="$SCRATCH/client-state" "$KESTREL" admin stats --json -H 127.0.0.1 -p "$TLS_PORT" \
    --cafile "$SCRATCH/ca.pem" -u admin --password-file "$SCRATCH/state/admin-password" > "$1" 2>/dev/null || rm -f "$1"
}

CURRENT_BROKER=""; CURRENT_CAP=""
restart_broker() {
  stop_broker
  if [ "$CURRENT_BROKER" = kestrel ]; then start_kestrel "$CURRENT_CAP"; else start_mosquitto "$CURRENT_CAP"; fi
}

# The whole matrix for one broker under one cap.
run_broker_cap() { # broker cap
  CURRENT_BROKER="$1"; CURRENT_CAP="$2"
  say
  say "=== $1 under memory cap $2"
  if [ "$1" = kestrel ]; then start_kestrel "$2" || { echo "$1-$2: did not start" >> "$FAILS"; return; }
  else start_mosquitto "$2" || { echo "$1-$2: did not start" >> "$FAILS"; return; }; fi
  say "    broker pid $BROKER_PID, memory limit actually applied: $(applied_cap)"
  printf '%s %s memory limit applied: %s\n' "$1" "$2" "$(applied_cap)" >> "$OUT/caps.txt"
  for transport in $TRANSPORTS; do
    [ "$transport" = tls ] && [ "$HAVE_TLS" = 0 ] && continue
    for qos in $QOSES; do
      for payload in $PAYLOADS; do
        bench_run "$1" "$2" "$transport" "fanout-q$qos-$payload" --qos "$qos" --payload "$payload" --duration "$DURATION" --warmup "$WARMUP" --scenario fanout --publishers 2 --subscribers 8
        bench_run "$1" "$2" "$transport" "fanin-q$qos-$payload" --qos "$qos" --payload "$payload" --duration "$DURATION" --warmup "$WARMUP" --scenario fanin --publishers 8 --subscribers 1
        bench_run "$1" "$2" "$transport" "pair-q$qos-$payload" --qos "$qos" --payload "$payload" --duration "$DURATION" --warmup "$WARMUP" --scenario pair --publishers 4 --subscribers 4
      done
    done
    # Latency at a fixed, modest load: 4 pairs x 500 msg/s, QoS 1, 64 B.
    bench_run "$1" "$2" "$transport" "load-pair-q1-64" --qos 1 --payload 64 --duration "$DURATION" --warmup "$WARMUP" \
      --scenario pair --publishers 4 --subscribers 4 --rate 500
    bench_run "$1" "$2" "$transport" "connections" --connections-only --connections "$CONNECTIONS"
  done
  stop_broker
}

# shellcheck disable=SC2086  # the lists are space-separated words on purpose
count_runs() {
  perbroker=0
  for t in $TRANSPORTS; do
    [ "$t" = tls ] && [ "$HAVE_TLS" = 0 ] && continue
    set -- $QOSES; nq=$#
    set -- $PAYLOADS; np=$#
    perbroker=$((perbroker + nq * np * 3 + 2))
  done
  set -- $CAPS; ncap=$#
  nbro=$((RUN_KESTREL + RUN_MOSQUITTO))
  TOTAL_RUNS=$((perbroker * ncap * nbro))
}

# --- summary.md -------------------------------------------------------------------------------------------------
summarise() {
  awk -F, '
    NR == 1 { for (i = 1; i <= NF; i++) col[$i] = i; next }
    function f(name) { return $(col[name]) }
    function ms(ns) { return (ns == "" ? "-" : sprintf("%.2f", ns / 1e6)) }
    function num(v, fmt) { return (v == "" ? "-" : sprintf(fmt, v)) }
    {
      split(f("label"), L, ":")          # broker:cap:transport:tag
      broker = L[1]; cap = L[2]; transport = L[3]; tag = L[4]
      if (f("scenario") == "connections") {
        conn[++nc] = sprintf("| %s | %s | %s | %s | %s | %s |", broker, cap, transport,
          num(f("connects_per_sec"), "%.0f"),
          (f("rss_per_connection_bytes") == "" ? "-" : sprintf("%.1f", f("rss_per_connection_bytes") / 1024)),
          num(f("generator_cpu_percent"), "%.0f"))
      } else {
        key = cap
        if (!(key in seen)) { seen[key] = 1; order[++no] = key }
        rate = (f("rate_per_publisher") == "0" ? "max" : f("rate_per_publisher") "/s")
        row[key] = row[key] sprintf("| %s | %s | %s | q%s | %s B | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |\n",
          broker, transport, f("scenario"), f("qos"), f("payload_bytes"), rate,
          num(f("sent_per_sec"), "%.0f"), num(f("received_per_sec"), "%.0f"),
          num(f("loss_percent"), "%.2f"), ms(f("latency_p50_ns")), ms(f("latency_p99_ns")), ms(f("latency_p999_ns")),
          num(f("generator_cpu_percent"), "%.0f"), num(f("broker_cpu_percent"), "%.0f"),
          (f("broker_rss_peak_bytes") == "" ? "-" : sprintf("%.1f", f("broker_rss_peak_bytes") / 1048576)))
      }
    }
    END {
      for (i = 1; i <= no; i++) {
        k = order[i]
        print "### Memory cap " k "\n"
        print "| broker | transport | scenario | QoS | payload | rate per publisher | sent msg/s | received msg/s | loss % | p50 ms | p99 ms | p99.9 ms | generator CPU % | broker CPU % | broker RSS peak MiB |"
        print "| --- | --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        printf "%s\n", row[k]
      }
      print "### Connections (CONNECT + SUBSCRIBE each, idle afterwards)\n"
      print "| broker | memory cap | transport | connections/s | KiB per connection | generator CPU % |"
      print "| --- | --- | --- | ---: | ---: | ---: |"
      for (i = 1; i <= nc; i++) print conn[i]
    }
  ' "$CSV"
}

write_summary() {
  {
    echo "# Benchmark summary"
    echo
    echo "Raw environment: \`env.txt\`. One JSON file per run in \`runs/\`, all runs in \`results.csv\`."
    echo "Read docs/benchmarks.md (methodology and limits) before quoting any number."
    echo
    echo "- Measured per run: ${DURATION} s after ${WARMUP} s warm-up. Loopback, one machine: the load generator and the broker share this machine's CPUs."
    echo "- Latency: send time to receive time, same process, same clock. Runs with rate \`max\` send as fast as the broker lets them (closed loop): their latency is queueing under full load. The runs with a rate (\`load-pair\`) are paced at a fixed, modest load and show latency at a realistic load."
    echo "- Memory cap method: \`$CAP_METHOD\` (\`caps.txt\` has the limit that was really applied to each broker)."
    echo "- Kestrel persistence: $KESTREL_PERSISTENCE."
    echo
    if [ -s "$CSV" ]; then summarise; else echo "_No results: every run failed. See failed-runs.txt._"; fi
    echo
    if [ -s "$FAILS" ]; then
      echo "### Runs that failed or lost the broker"
      echo
      sed 's/^/- /' "$FAILS"
    else
      echo "_Every run completed._"
    fi
    echo
    echo "### Runs with warnings"
    echo
    echo "Open the matching \`runs/*.json\` and read \`warnings\` (for example: the load generator was the bottleneck)."
    awk -F, 'NR == 1 { for (i = 1; i <= NF; i++) col[$i] = i; next } $(col["warnings"]) + 0 > 0 { print "- " $(col["label"]) " (" $(col["warnings"]) ")" }' "$CSV"
  } > "$OUT/summary.md"
}

# --- go ----------------------------------------------------------------------------------------------------------------
make_certs
count_runs
record_env
est=$((TOTAL_RUNS * (DURATION + WARMUP + 4) / 60))
say "Kestrel benchmark: $TOTAL_RUNS runs, roughly $est minutes. Results: $OUT"
say "Memory cap method: $CAP_METHOD   (caps: $CAPS)"

for cap in $CAPS; do
  [ "$RUN_KESTREL" = 1 ] && run_broker_cap kestrel "$cap"
  [ "$RUN_MOSQUITTO" = 1 ] && run_broker_cap mosquitto "$cap"
done

record_env   # again: load average and Kestrel's persistence note at the end
write_summary
say
say "Done. Look at:  $OUT/summary.md"
say "Send back:      $OUT/summary.md and $OUT/env.txt  (and the whole $OUT folder if you can)"
