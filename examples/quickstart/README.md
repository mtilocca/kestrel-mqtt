# Kestrel quick start for Linux

From a fresh Linux machine to a running MQTT broker with live (fake) factory
data on your screen, in about ten minutes. No programming needed: you copy
and paste the commands below.

**What you will have at the end**

- a Kestrel broker running on your machine, secure from the first second
  (encrypted connections, login required);
- fake temperature sensors and electric motors sending data to it;
- a live dashboard of that data in your terminal;
- a performance console that shows how busy and how healthy the broker is,
  where you can also look at connected clients and disconnect one.

> **MQTT in one paragraph.** MQTT is the language that small devices (sensors,
> motors, gateways) use to send readings to each other. Devices don't talk
> to each other directly: they talk to a **broker**, the post office in the
> middle. A device **publishes** a message to a **topic** (like
> `demo/sensors/sensor-1`), and every device that has **subscribed** to that
> topic receives it. Kestrel is the broker.

## What you need

- Linux on any computer or board: Ubuntu, Debian, Raspberry Pi OS, Fedora,
  Arch ... (Intel/AMD, or ARM such as a Raspberry Pi).
- A terminal and an internet connection for the download.
- **Four terminal windows** (or tabs): one for the broker and one for each
  script. A terminal multiplexer such as `tmux` also works, but isn't needed.

Everything below runs as your normal user. Only the optional `.deb` install
asks for `sudo`.

## 1. Install Kestrel

First find out what kind of computer you have:

```sh
uname -m
```

| It prints | Your computer | `.deb` name ends with | Tarball name contains |
| --- | --- | --- | --- |
| `x86_64` | normal PC or server (Intel/AMD) | `amd64` | `x86_64-unknown-linux-musl` |
| `aarch64` | Raspberry Pi 4/5 (64-bit), many ARM boards | `arm64` | `aarch64-unknown-linux-musl` |
| `armv7l` | Raspberry Pi with 32-bit system | `armhf` | `armv7-unknown-linux-musleabihf` |

These instructions need **Kestrel 0.2.0 or newer** (the performance console
uses a command that older versions don't have). Pick **one** of the three ways
to install it.

### A. Debian, Ubuntu, Raspberry Pi OS: the `.deb` package

Replace `arm64` with your type from the table above:

```sh
VERSION=0.2.0
curl -LO https://github.com/mtilocca/kestrel-mqtt/releases/download/v$VERSION/kestrel_$VERSION-1_arm64.deb
sudo apt install ./kestrel_$VERSION-1_arm64.deb
```

This also installs a background service. You don't need it for this guide:
we start the broker by hand, so you can see what it says. (If you later use
the service, see "If the broker runs as a service" below.)

### B. Any Linux: the single-file download

Replace `x86_64-unknown-linux-musl` with your type from the table:

```sh
VERSION=0.2.0
TARGET=x86_64-unknown-linux-musl
curl -LO https://github.com/mtilocca/kestrel-mqtt/releases/download/v$VERSION/kestrel-$VERSION-$TARGET.tar.gz
tar xzf kestrel-$VERSION-$TARGET.tar.gz
mkdir -p ~/.local/bin
cp kestrel-$VERSION-$TARGET/kestrel ~/.local/bin/
```

If the next check says `command not found`, run
`export PATH="$HOME/.local/bin:$PATH"` and try again (add the line to
`~/.bashrc` to keep it).

### C. You already have a Rust toolchain

```sh
cargo install kestrel-mqtt
```

(The programme is called `kestrel`; `kestrel-mqtt` is only the package name.)

### Check that it works

```sh
kestrel --version
```

It should print `kestrel 0.2.0` (or newer).

## 2. Get the three demo scripts

```sh
mkdir -p ~/kestrel-demo && cd ~/kestrel-demo
for f in simulate dashboard monitor; do
  curl -fsSLO https://raw.githubusercontent.com/mtilocca/kestrel-mqtt/main/examples/quickstart/$f.sh
done
chmod +x simulate.sh dashboard.sh monitor.sh
```

(If you cloned the repository, they are in `examples/quickstart/`.)

| Script | What it does |
| --- | --- |
| `simulate.sh` | pretends to be 3 temperature/humidity sensors and 2 motors, sending a reading every second |
| `dashboard.sh` | shows the latest readings live, as numbers and bars |
| `monitor.sh` | performance console and admin tool: traffic, clients, memory, problems |

Each one has `--help` that lists its options.

## 3. Start the broker (terminal 1)

```sh
kestrel broker
```

Leave this window open. The broker prints a few lines and then waits. On the
very first start it also creates what it needs to be secure, and tells you:

```
WARN using DEVELOPMENT credentials ... a local CA, a localhost certificate and user `admin`
INFO Kestrel broker listening address=127.0.0.1:8883 tls=true ...
```

What that means in plain words:

- **`127.0.0.1:8883`**: the broker only answers to programmes on *this*
  machine. Nobody else on your network can reach it yet.
- **`tls=true`**: connections are encrypted.
- **development credentials**: Kestrel made itself a small certificate
  authority, a certificate for `localhost` and a user called `admin` with a
  random password. They live in `~/.local/state/kestrel`. The `kestrel`
  commands and the demo scripts find them by themselves. They are only good
  for trying things out on your own machine.

To stop the broker later, press **Ctrl-C** in this window.

## 4. Send the fake data (terminal 2)

Open a second terminal and go to the folder with the scripts:

```sh
cd ~/kestrel-demo
./simulate.sh
```

You will see the five devices start. Leave it running. From time to time one
of the motors develops a fault on purpose (its vibration climbs); that is
what the dashboard will show.

## 5. Watch it live (terminal 3)

```sh
cd ~/kestrel-demo
./dashboard.sh
```

You should see something like this, updating every second:

```
Kestrel live dashboard   broker localhost:8883   15:09:13   9 msg/s   39 received

SENSORS
  sensor-2    21.3 °C ███░░░░░░░    49 % ████░░░░░░   ● live
  sensor-1    20.9 °C ███░░░░░░░    47 % ████░░░░░░   ● live

MOTORS
  motor-2    FAULT     1158 rpm █████░░░    2.5 A ██░░░░░░   ● live
             vibration  8.9 mm/s ██████░░   temp  62.3 °C ████░░░░
  motor-1    RUNNING   1456 rpm ██████░░    3.3 A ████░░░░   ● live
             vibration  0.8 mm/s ░░░░░░░░   temp  59.9 °C ███░░░░░

RECENT MOTOR EVENTS
  15:09:11  motor-2: WARNING -> FAULT (vibration 7.5 mm/s)
```

Colours help: green is fine, yellow is a warning, red is a problem. A device
that stops sending turns into "quiet for Ns". Quit with **Ctrl-C**.

## 6. See how the broker is doing (terminal 4)

```sh
cd ~/kestrel-demo
./monitor.sh
```

This is the performance console. It refreshes every 2 seconds:

- **HEALTH**: "all good", or a plain-words list of what is wrong (dropped
  messages, refused logins, almost out of connections).
- **TRAFFIC**: messages and data per second going in and out, with the
  highest value seen (peak), the average, and a small history graph.
- **CONNECTIONS**: how many devices are connected and how many sessions the
  broker keeps for them.
- **MEMORY**: how much memory the broker uses.

And it is also an **admin console**. Press a key:

| Key | What happens |
| --- | --- |
| `c` | list the connected clients (the sensors and motors, plus this console) |
| `k` | disconnect one client: type its id, for example `sim-motor-1`, and confirm. The simulator's device reconnects only if you restart it |
| `s` | list the sessions the broker holds |
| `u` | list the users |
| `r` | reload passwords, access rules and certificates, without restarting |
| `q` | quit and show a summary: totals, averages, peaks |

Want the numbers in a spreadsheet? Add `--log numbers.csv`. For one quick
snapshot instead of the live screen: `./monitor.sh --once`.

## 7. Things to try

- **Make it busier.** Stop the simulator (Ctrl-C in terminal 2) and start it
  with ten sensors, ten motors and ten times the speed:
  `./simulate.sh --sensors 10 --motors 10 --interval 0.1`. Watch the
  messages-per-second grow in the console. (More than about 30 devices from
  one machine runs into a safety limit of the broker on purpose.)
- **Quiet it down.** `./simulate.sh --no-faults` never breaks a motor.
- **Pull the plug.** Stop `simulate.sh` and watch the dashboard turn to
  "quiet for 12s"; the console's traffic falls to zero.
- **Be a device yourself.** In a free terminal:

  ```sh
  kestrel sub -t 'demo/#' -v
  ```

  and in another:

  ```sh
  kestrel pub -t demo/hello -m 'Hello from me'
  ```

  The subscriber prints the new message together with the live data.
- **Use the admin commands directly.** `kestrel admin stats`,
  `kestrel admin clients list`, `kestrel admin users list`, and
  `kestrel admin --help` for the rest.

## 8. Next steps

This guide runs everything on one machine with the automatic development
login, which is perfect for learning. Before devices on other machines use the
broker, give it real certificates and one user per device. That takes a few
more steps and is explained in:

- [docs/guide/getting-started.md](../../docs/guide/getting-started.md): the
  same first steps in more detail;
- [docs/guide/security.md](../../docs/guide/security.md): your own
  certificates, users and who may publish or read what;
- [docs/guide/deployment.md](../../docs/guide/deployment.md): running it as a
  service that starts at boot, or in Docker;
- [docs/guide/configuration.md](../../docs/guide/configuration.md): every
  setting.

## If the broker runs as a service

If you installed the `.deb` and started it with `sudo systemctl start kestrel`,
the broker keeps its development credentials in `/var/lib/kestrel`, which only
the service user may read. Make your own copies for the demo scripts:

```sh
sudo install -o "$USER" -m 0600 /var/lib/kestrel/dev-ca.pem ~/kestrel-ca.pem
sudo install -o "$USER" -m 0600 /var/lib/kestrel/admin-password ~/kestrel-admin-password
```

and give every script these options:

```sh
./simulate.sh --cafile ~/kestrel-ca.pem -u admin --password-file ~/kestrel-admin-password
./dashboard.sh --cafile ~/kestrel-ca.pem -u admin --password-file ~/kestrel-admin-password
./monitor.sh --cafile ~/kestrel-ca.pem -u admin --password-file ~/kestrel-admin-password
```

Only one broker can use port 8883: stop the one you started by hand (Ctrl-C)
before starting the service, and the other way round.

## When something goes wrong

| What you see | What it means and what to do |
| --- | --- |
| `kestrel: command not found` | The programme isn't on your PATH. For install way B run `export PATH="$HOME/.local/bin:$PATH"`. Or tell a script where it is: `KESTREL=/path/to/kestrel ./simulate.sh` |
| `No broker answers at localhost:8883` | The broker isn't running (start it in terminal 1: `kestrel broker`), or it uses another address: pass `--host` and `--port` |
| `kestrel broker` says the address is already in use | Another broker (often Mosquitto) or another Kestrel already uses port 8883. Stop it (`sudo systemctl stop mosquitto`, `sudo systemctl stop kestrel`), or start Kestrel on another port: `kestrel broker --bind 127.0.0.1:18883` and give the scripts `--port 18883` |
| A TLS or certificate error, or "another server may be listening on this port" | The scripts reached a different broker than your own Kestrel. Check with `ss -ltnp \| grep 8883`, stop the other one, or use `--host 127.0.0.1` |
| `no development credentials found ... start kestrel broker first` | Start the broker first: it creates the credentials on its first start. If it runs as a service, see the section above |
| `permission denied` when running a script | `chmod +x simulate.sh dashboard.sh monitor.sh` |
| The dashboard says "waiting for data" | Nothing is publishing yet: start `./simulate.sh` in another terminal |
| The monitor says the broker didn't answer the statistics request | Your Kestrel is older than 0.2.0 (`kestrel --version`), or the login you use isn't an admin |
| Strange boxes instead of bars | Your terminal isn't set to UTF-8: `export LANG=C.UTF-8`, or run with `--no-color` for plain text |
| "broker process: not reported" in the monitor | Normal on macOS; on Linux it shows the memory in use |

## Cleaning up

Stop everything with Ctrl-C. To remove the demo completely:

```sh
rm -rf ~/kestrel-demo ~/.local/state/kestrel     # the scripts and the development credentials
sudo apt remove kestrel                          # only if you installed the .deb
rm -f ~/.local/bin/kestrel                       # only if you used install way B
```

Questions or problems: <https://github.com/mtilocca/kestrel-mqtt/issues>
