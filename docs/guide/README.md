# Kestrel user guide

| Guide | For |
| --- | --- |
| [Getting started](getting-started.md) | install, run, publish and subscribe in five minutes |
| [Configuration](configuration.md) | the config file, environment variables, access control, reloading, memory |
| [Security](security.md) | your own certificates, users, ACLs, client certificates, verifying downloads |
| [Admin and monitoring](admin.md) | `$SYS`, Prometheus, `kestrel admin`: watch and manage a running broker |
| [Deployment](deployment.md) | `.deb` and systemd, static binary, Docker, sizing, upgrades |
| [Benchmarking](benchmarking.md) | `kestrel bench`: measure throughput, latency and memory, compare with Mosquitto |

Reference: every setting is documented in
[`dist/kestrel.toml`](../../dist/kestrel.toml); every command has `--help`
(`kestrel broker --help`, `kestrel pub --help`…). How Kestrel works inside:
[docs/README.md](../README.md).
