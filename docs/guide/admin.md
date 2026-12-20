# Watching and managing a running broker

Everything here works while the broker runs, over the same TLS listener the
devices use. There is no extra port or web interface: admin commands are
ordinary MQTT messages that only the `admin` role may send (design:
ADR-071, ADR-080).

## Who may do this

- On a development setup, the automatic `admin` user can. The `kestrel`
  commands use it by themselves on the same machine.
- On a real deployment, give a user the built-in `admin` role in the ACL
  ([configuration.md](configuration.md#access-control)). Use a separate
  account for people and tools that only watch: grant it just
  `$SYS/kestrel/#` (read) and `$CONTROL/kestrel/v1/stats`,
  `…/clients/list` and `…/sessions/list` (write). **Never delegate
  `acl/set` or `users/set-password`**: whoever can call them can take over
  the broker.

## Looking: statistics

```sh
kestrel admin stats            # numbers now
kestrel admin stats --json
kestrel sub -t '$SYS/kestrel/#' -v    # the same, refreshed every 10 s
```

The numbers: uptime, clients connected and refused, failed logins, sessions,
messages and bytes in and out, dropped and refused-for-permission messages,
retained messages, memory use, and the state of persistence. With
`[metrics] bind = "127.0.0.1:9883"` the same values are served to Prometheus
at `/metrics` (no login: keep it on loopback or firewall it).
[examples/quickstart](../../examples/quickstart/README.md) has `monitor.sh`,
a live console on top of this.

## Managing

```sh
kestrel admin clients list
kestrel admin clients kick sim-motor-1
kestrel admin sessions list
kestrel admin sessions delete sim-motor-1
kestrel admin users list
kestrel admin users add sensor-9          # asks for the password
kestrel admin users passwd sensor-9
kestrel admin users delete sensor-9
kestrel admin acl get > acl.json
kestrel admin acl set acl.json
kestrel admin reload                      # like SIGHUP
```

Add `--json` to any list for scripts. Against another machine give the
usual options: `-H gateway.local --cafile ca.pem -u ops -P …`
(or `--password-file`).

What happens, exactly:

- **Deleting a user or changing their password disconnects them** at once
  (DISCONNECT `0x98`); deleting also removes their stored sessions.
- **Changing your own password** disconnects you after the reply.
- You can't delete the user you are logged in as, or save an ACL that removes
  your own admin rights.
- Every change is written to the broker's log (who, what, result; never a
  password).

## Where the files must live

`users …` change the **password file** and `acl set` changes the **ACL
file**. The broker rewrites them, so it must be able to write the file and
its folder. Under the systemd unit and in the `.deb`, `/etc/kestrel` is
read-only for the service: keep these two in `/var/lib/kestrel`
(`auth.password_file = "/var/lib/kestrel/passwd"`,
`acl.file = "/var/lib/kestrel/acl.toml"`). The main `kestrel.toml` is never
rewritten, and an ACL written inline in it can be read but not changed
remotely. Details and the exact commands: [security.md](security.md#2-users-and-passwords).

While the broker runs, change users with `kestrel admin users …`, not with
the offline `kestrel admin passwd`: the two don't lock each other.

## Looking at the refusals

A refused admin command shows up as `0x87 Not authorized` (no admin
rights), `0x83` (the reply topic isn't yours) or `0x90` (a `$CONTROL` topic
that doesn't exist). The broker logs the user and the topic, never the
payload.
