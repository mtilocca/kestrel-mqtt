# Benchmarks

How fast is Kestrel, how much memory does it need, and how does it compare
with Mosquitto on the same machine? This page says **how the numbers are
made**, what they do **not** show, and (once the board has run) the numbers
themselves. Decisions behind it: ADR-090 to ADR-093 in
[00-decisions.md](00-decisions.md).

> **Numbers pending.** The results section below is empty on purpose. The
> numbers come from a run on the test board (see "Hardware" below), not from a
> laptop. Nothing on this page may be quoted as a result until it is filled in.

## What is measured

`kestrel bench` is a load generator built into the `kestrel` binary. It opens
N publishers and M subscribers, sends for a fixed time, and reports:

| Metric | Meaning |
| --- | --- |
| messages/s and bytes/s, sent and received | counted for messages **sent inside the measured window** (after the warm-up) |
| loss | expected deliveries (sent x copies per message) minus received |
| duplicates, out of order | per publisher: the same sequence number twice in a row; a lower number than one already seen |
| latency p50, p90, p99, p99.9, max | receive time minus the send time stamped in the payload (see below) |
| generator CPU | CPU the load generator itself used: tells you when *it* is the limit |
| broker CPU and RSS (peak, average) | sampled once a second from `/proc/<pid>` (`--broker-pid`) |
| broker counters | `kestrel admin stats` before and after, when the credentials work (Kestrel only) |
| connect rate and memory per connection | `--connections-only`: C connections, each CONNECT + one SUBSCRIBE |

The three traffic shapes:

```
fanout   N publishers -> 1 topic -> M subscribers      every message is delivered M times
fanin    N publishers, a topic each -> 1 wildcard subscriber
pair     publisher i -> its own topic -> subscriber i
```

### Latency: how it is taken, and why you can trust it

* Publishers and subscribers are tasks in **one process**, so there is one
  clock. Every payload begins with its send time (nanoseconds on a monotonic
  clock), a publisher number and a sequence number. Latency is the time the
  subscriber received it minus that stamp. There is no clock synchronisation
  to get wrong. Because the clock is not shared across machines, the tool
  **refuses** latency for a broker that is not on this machine (unless
  `--no-latency`).
* With `--rate` (a paced, "open loop" run) the stamp is the time the message was
  **due**, not the time the generator managed to send it. If the broker falls
  behind, the delay shows up as latency instead of the generator quietly
  sending less. This avoids *coordinated omission*. If the generator sends
  less than 95 % of the requested messages the result carries a warning.
* Without `--rate` (a "closed loop" run) the generator sends as fast as the
  broker lets it: 32 messages in flight per publisher, and for QoS 1/2 it also
  pauses while more than 500 messages are undelivered to the slowest
  subscriber (otherwise one fast publisher overruns a slow subscriber's queue
  and Kestrel disconnects it, which is correct behaviour but not a throughput
  measurement). Latency in such a run is **queueing under full load**, roughly
  500 divided by the throughput; it is not the latency a device would see.
  That is why every configuration also has a **paced run** (4 pairs, 500
  messages/s each, QoS 1) that shows latency at a modest, realistic load.
* The histogram has 128 buckets per doubling: every percentile is within
  0.8 % of the exact value; the maximum is exact.

## What the matrix is

`scripts/bench/run-matrix.sh` runs, for **Kestrel** and for **Mosquitto**, for
each **memory cap** (256 MB, 512 MB):

| Dimension | Values |
| --- | --- |
| transport | plain TCP, TLS (ECDSA P-256 certificate, the same pair for both brokers) |
| QoS | 0, 1 |
| payload | 64 B, 1 KiB |
| scenario | fanout 2 publishers to 8 subscribers; fanin 8 publishers to 1 subscriber; pair 4 + 4 |
| extra, per transport | one paced latency run; one connection run of 1000 connections |

That is 112 runs of 18 seconds (15 measured + 3 warm-up), about 40 minutes.
Each run is a fresh `kestrel bench`; the broker stays up between the runs of
one transport and cap, and is restarted for every cap. QoS 2 is not in the
matrix (the same path as QoS 1 with one more round trip); `kestrel bench -q 2`
measures it.

How to run it, and what to send back: [`scripts/bench/README.md`](../scripts/bench/README.md).

## Fairness: Kestrel and Mosquitto on the same footing

`scripts/bench/kestrel-bench.toml` and `scripts/bench/mosquitto-bench.conf`
are the two configurations. What is the same:

* same machine, same memory cap (a cgroup limit, no swap), same ports (on
  `127.0.0.1`), same certificate and key for TLS, same load generator;
* no persistence on either side;
* anonymous clients on both (a password check measures Argon2 against
  Mosquitto's hash at connect time: another question, not part of this matrix);
* equal per-client limits where Mosquitto has them: 32 messages in flight,
  1000 queued messages / 1 MiB, packets up to 256 KiB, up to 2000 connections;
* logging at warnings only.

What is **different**, and not hidden:

| Difference | Effect |
| --- | --- |
| Kestrel checks the ACL on every publish, subscribe and delivery (anonymous clients get a role for `bench/#`); Mosquitto has no ACL here | Kestrel does more work per message: it is the price of "secure by default" |
| Kestrel has per-IP connection limits and a rate limit; the benchmark config raises them; Mosquitto has none | none once raised |
| Kestrel enforces byte budgets for in-flight data and queues; Mosquitto counts messages and bytes per client only | Kestrel can refuse or drop where Mosquitto grows |
| QoS 0 under overload: Kestrel drops what a slow subscriber cannot take; Mosquitto buffers | Mosquitto shows no loss but seconds of latency; Kestrel shows loss and short latency. Compare them with that in mind |
| Kestrel publishes `$SYS` every 10 s and keeps counters for `kestrel admin stats`; Mosquitto's `sys_interval` is also 10 s | small |
| TLS: both use their default 1.2/1.3 suites (rustls with `ring`, OpenSSL) | handshake and bulk cost differ by library, as they would in real use |

## Known limits: read before quoting

1. **One machine, loopback.** No network latency, no packet loss, no NIC.
   Numbers are about the broker's CPU and memory behaviour, not a deployment.
2. **The generator and the broker share the CPUs.** On a board with few cores
   the generator can use as much CPU as the broker. Every result states the
   generator's CPU and warns when it looks like the limit; `run-matrix.sh
   --pin` puts the two on separate cores (`taskset`).
3. **The generator is not free.** It makes one allocation and one copy per
   message for the payload and clones the topic; it is a Rust client library
   written for clarity, not a C load tool. A faster generator would push both
   brokers higher.
4. **TLS cost** is the library's: handshakes dominate the connection test,
   record encryption dominates large payloads.
5. **Closed-loop latency is queueing**, see above. Use the paced runs for
   latency.
6. **Short runs** (15 s) show a steady state, not the long-term behaviour
   (memory growth over hours, SD-card wear, thermal throttling). The runner
   records the CPU governor; a board that throttles gives different numbers
   at minute 40 than at minute 1.
7. **Memory limits** are cgroup limits on the broker only; the generator is
   not capped. Whether the limit was really applied is recorded in `caps.txt`.
8. **Kestrel's persistence is off** in the matrix (Mosquitto's is off too). The
   cost of persistence is a separate run (`--kestrel-persistence on`).

## Hardware

> Placeholder: filled in with the board run.

| | |
| --- | --- |
| Board / SoC | _to fill in_ |
| CPU, cores, frequency governor | _to fill in_ (`lscpu`, in `env.txt`) |
| RAM | 16 GB (Kestrel is capped at 256 MB and 512 MB with cgroups) |
| Storage | _to fill in_ (not used: persistence off) |
| OS, kernel | _to fill in_ |
| Kestrel version and commit | _to fill in_ |
| Mosquitto version | _to fill in_ |

## How to reproduce

```sh
cargo build --release -p kestrel-mqtt            # or install the release binary
scripts/bench/run-matrix.sh                      # the full matrix, about 40 minutes
scripts/bench/run-matrix.sh --quick              # 4 minutes, to check your setup
```

Or one measurement by hand, against any broker:

```sh
kestrel bench --no-tls -H 127.0.0.1 -p 1883 --scenario fanout \
  --publishers 2 --subscribers 8 --qos 1 --payload 64 \
  --duration 15 --warmup 3 --broker-pid "$(pidof mosquitto)" --json
```

## Results

**Numbers pending.** To be filled in from `results/<date>-<host>/summary.md`
of the board run: the tables per memory cap (throughput, loss, latency
percentiles, generator CPU, broker CPU and RSS), the connection table, and
one paragraph on what the generator-CPU column says about the limits of each
number.

### Sanity run (this is not a benchmark result)

The tool was exercised on a developer laptop (macOS, 8 cores, no memory cap,
debug-free release build, a Homebrew Mosquitto 2.1.4) only to prove that the
scenarios, the runner and the summary work. Those numbers are not
reproducible claims about Kestrel or Mosquitto and are not published here.
