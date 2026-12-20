# Benchmarking your broker

`kestrel bench` is a load generator built into the `kestrel` binary. It
measures any MQTT 5 broker (Kestrel, Mosquitto, ...) the same way, so you can
see what your gateway can take and what it costs in CPU and memory.

```sh
# a broker with the benchmark settings (higher per-IP limits, a plain listener)
KESTREL_STATE_DIR=$(mktemp -d) kestrel broker -c scripts/bench/kestrel-bench.toml &

# 4 publishers send to 4 subscribers (one topic each) at QoS 1 for 10 seconds
kestrel bench --no-tls -H 127.0.0.1 -p 11883 \
  --scenario pair --publishers 4 --subscribers 4 --qos 1 --payload 64 \
  --duration 10 --warmup 2 --broker-pid $!
```

The default broker settings **will** stop a load generator: 32 connections and
50 new connections per 10 s per address. `kestrel bench` notices ("the broker
refused or dropped N connections") and tells you which limits to raise; it never
reports numbers for fewer clients than you asked for.

## The options you will use

| Option | Meaning |
| --- | --- |
| `--scenario fanout\|fanin\|pair` | every subscriber gets every message / a topic per publisher and one wildcard subscriber / publisher i to subscriber i |
| `--publishers N`, `--subscribers M` | how many clients |
| `--qos 0\|1\|2`, `--payload BYTES` (at least 16) | the message |
| `--rate N` | messages per second **per publisher**; 0 = as fast as the broker allows |
| `--duration S`, `--warmup S` | measured seconds, and seconds before measuring |
| `--connections-only --connections C` | connection rate and memory per connection |
| `--broker-pid PID` | sample the broker's CPU and RSS (same machine) |
| `--json`, `--csv`, `--csv-out FILE` | machine-readable output |
| connection flags | `-H`, `-p`, `--no-tls`, `--cafile`, `-u`, `-P` as for `kestrel pub` |

Every result includes how much CPU the load generator itself used. If that is
higher than the broker's, the tool was the limit: give it more cores
(`--threads`) or run it on another machine (then use `--no-latency`).

How the numbers are taken and what they do not show: [docs/benchmarks.md](../benchmarks.md).
The full comparison matrix with Mosquitto: [scripts/bench/README.md](../../scripts/bench/README.md).
