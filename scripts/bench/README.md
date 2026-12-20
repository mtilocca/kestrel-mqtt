# Benchmark scripts

Measure Kestrel (and, if it is installed, Mosquitto) on your own machine, and
get one folder of results you can read, share, or send back. You do **not** need
to know MQTT. The method and its limits: [docs/benchmarks.md](../../docs/benchmarks.md).

## What you need

* A Linux machine (a board, a mini PC, a VM). macOS also works for a trial run,
  but memory caps need Linux.
* The `kestrel` program. Either build it (`cargo build --release -p kestrel-mqtt`,
  the script finds `target/release/kestrel`) or install the release download
  and pass `--kestrel /path/to/kestrel`.
* `openssl` (for the TLS runs) and `bash`. Nothing needs `sudo`.
* **Optional:** `mosquitto` (`sudo apt install mosquitto` once; the script
  starts its own copy on other ports, it does not touch the system service).
  Without it only Kestrel is measured.
* **Memory caps** (256 MB and 512 MB): the script uses `systemd-run --user`
  when your system has it (most Linux desktops and servers do), otherwise
  `docker`. With neither, it says so, runs without a cap, and labels the runs
  "uncapped". Check `caps.txt` in the results: it lists the limit that was
  really applied to each broker.

## Run it

```sh
scripts/bench/run-matrix.sh --quick     # 4 minutes: does everything work here?
scripts/bench/run-matrix.sh             # the real thing: about 40 minutes
```

Leave the machine alone while it runs (no other heavy programs; on a laptop,
plug it in). You can press Ctrl-C at any time: everything it started is stopped.

It uses only a temporary folder, the ports **41883** and **46883** on
`127.0.0.1`, and a results folder. It never touches `~/.local/state/kestrel`
or your own broker. If a port is busy it refuses to start: pass
`--port-base 42000` for others.

Useful options (`run-matrix.sh --help` has them all):

| Option | Use |
| --- | --- |
| `--only kestrel` | skip Mosquitto |
| `--kestrel PATH` | use this `kestrel` binary |
| `--pin` | keep the load generator and the broker on different CPU cores (needs `taskset` and 4+ cores): fairer on a small board |
| `--caps "256M"` | only one memory cap |
| `--duration 30` | longer runs |
| `--kestrel-persistence on` | measure Kestrel with persistence on |
| `--out DIR` | where to write the results |

## Read the result

Everything is in `results/<date>-<host>/` (or the `--out` folder):

| File | What it is |
| --- | --- |
| `summary.md` | **start here**: one table per memory cap, a connection table, a list of failed runs |
| `env.txt` | the machine: `uname`, `lscpu`, `free`, versions of Kestrel and Mosquitto |
| `caps.txt` | the memory limit really applied to each broker |
| `results.csv` | every run, one line each (open it in a spreadsheet) |
| `runs/*.json` | the full report of each run (including warnings) |
| `failed-runs.txt` | runs that failed, or where a broker died (for example, out of memory under the cap) |

How to read `summary.md`:

* **sent / received msg/s**: how many messages the clients put in and got out
  per second. In `fanout` every message is delivered to 8 subscribers, so
  *received* is about 8x *sent*.
* **loss %**: messages that never arrived. QoS 1 should be 0.
* **p50 / p99 / p99.9 ms**: the delay between sending and receiving; half the
  messages are faster than p50, 99 % faster than p99. Rows with rate `max` are
  "as fast as possible" runs: their delay is mostly waiting in queues. The
  `500/s` rows are the realistic ones.
* **generator CPU %**: how hard the load tool itself worked (100 % = one core).
  If this is bigger than the broker's CPU, the tool, not the broker, was the
  limit for that row. Warnings are listed at the end of `summary.md`.
* **broker RSS peak MiB**: the broker's memory use, to compare with the cap.

## If something goes wrong

* **"the broker refused or dropped N connections"**: the broker's safety limits
  stopped the load tool. For Kestrel, `scripts/bench/kestrel-bench.toml`
  already raises `max_connections_per_ip` and `max_connection_rate_per_ip`;
  if you benchmark your own configuration, raise those (and `max_connections`)
  there. A "Too many open files" hint means: `ulimit -n 65536` first.
* **"BROKER DIED"** in `failed-runs.txt`: the broker was killed under the memory
  cap. That is a result (it needs more than the cap); the script restarts it and
  carries on.
* **"no way to cap memory here"**: no `systemd-run --user` and no `docker`.
  The numbers are still valid for "no cap", but not for 256 MB.
* **`systemd-run` works but `caps.txt` says `max`**: your user session does not
  control memory. Try `sudo systemctl edit user@.service` and add
  `[Service]` `Delegate=memory pids`, log in again (this one needs an
  administrator, once), or use docker.
* **Mosquitto "not found"**: install it, or ignore: Kestrel alone is measured.

## What to send back

The whole results folder (zip it: `zip -r bench-results.zip results/`), or at
least `summary.md` and `env.txt`. Tell us anything unusual: other programs
running, a fan that sounded like a jet engine, a board that got hot.

## The files in this folder

| File | |
| --- | --- |
| `run-matrix.sh` | the runner |
| `kestrel-bench.toml` | the Kestrel configuration under test (also usable by hand) |
| `mosquitto-bench.conf` | the equivalent Mosquitto configuration (placeholders filled in by the runner) |

## One run by hand

```sh
KESTREL_STATE_DIR=$(mktemp -d) kestrel broker -c scripts/bench/kestrel-bench.toml &
kestrel bench --no-tls -H 127.0.0.1 -p 11883 --scenario pair --publishers 4 --subscribers 4 \
              --qos 1 --payload 64 --rate 500 --duration 10 --broker-pid $!
kill %1
```
