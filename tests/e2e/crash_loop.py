"""Crash loop: `kill -9` the broker again and again, and check that nothing
older than one flush interval is ever lost (ADR-084, acceptance of M6).

Every round:

  1. start the broker on the same state directory (after round 0: it was
     killed, so the file needs redb's crash recovery);
  2. the persistent client "sleeper" reconnects (Clean Start 0): its session
     must be there, and it must receive exactly the QoS 1 messages published
     for it in the previous round, in order, once;
  3. every retained message of the previous rounds must be there;
  4. the sleeper goes offline; a publisher retains `ret/<round>` and sends
     three QoS 1 messages to the sleeper;
  5. wait more than one flush interval (1 s by default), then `kill -9`.

At the end a graceful restart must keep everything too, and the log must
never mention a moved-aside (corrupt) file.

usage: tests/e2e/.venv/bin/python tests/e2e/crash_loop.py [--rounds N]
       (default N = $CRASH_ROUNDS, else 20; use 100 for a release check)
"""

from __future__ import annotations

import argparse
import os
import signal
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from harness import Broker, Client  # noqa: E402

MESSAGES_PER_ROUND = 3
# Default flush interval is 1 s: kill after more than that.
FLUSH_WAIT = 1.5


def fail(round_no: int, broker: Broker, what: str) -> int:
    print(f"\nFAIL in round {round_no}: {what}")
    print(f"broker log kept in {broker.dir}")
    print(broker.log()[-3000:])
    return 1


def drain(client: Client, expected: int, quiet: float = 0.4) -> list:
    """Messages received so far, waiting for `expected` and then a quiet moment
    (to catch duplicates or extras)."""
    try:
        client.wait_messages(expected, timeout=5)
    except TimeoutError:
        pass
    time.sleep(quiet)
    return list(client.messages)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rounds", type=int, default=int(os.environ.get("CRASH_ROUNDS", "20")))
    args = ap.parse_args()
    rounds = args.rounds

    broker = Broker()
    started = time.monotonic()
    try:
        for r in range(rounds):
            broker.start()
            if "moved aside" in broker.log() or "persistence: cannot" in broker.log():
                return fail(r, broker, "the persistence file was not accepted")

            sleeper = Client(broker.port, "sleeper", clean_start=False, session_expiry=3600)
            present, rc = sleeper.connect()
            if rc != 0 or present != (r > 0):
                return fail(r, broker, f"session_present={present} rc={rc} (expected {r > 0})")
            if r == 0:
                sleeper.subscribe("q/#", 1)
            got = [m.payload.decode() for m in drain(sleeper, MESSAGES_PER_ROUND if r else 0)]
            want = [f"q/{r - 1}/{i}" for i in range(MESSAGES_PER_ROUND)] if r else []
            if got != want:
                return fail(r, broker, f"queued QoS 1 messages: got {got}, want {want}")
            sleeper.disconnect()

            reader = Client(broker.port, f"reader-{r}")
            reader.connect()
            reader.subscribe("ret/#", 1)
            retained = {m.topic: m.payload.decode() for m in drain(reader, r)}
            expected = {f"ret/{k}": f"value-{k}" for k in range(r)}
            if retained != expected:
                missing = sorted(set(expected) - set(retained))
                return fail(r, broker, f"retained messages: {len(retained)}/{r}, missing {missing[:5]}")
            reader.disconnect()

            # The sleeper is offline now: publish for it.
            pub = Client(broker.port, f"pub-{r}")
            pub.connect()
            pub.publish(f"ret/{r}", f"value-{r}", qos=1, retain=True)
            for i in range(MESSAGES_PER_ROUND):
                pub.publish(f"q/{r}/{i}", f"q/{r}/{i}", qos=1)
            pub.disconnect()

            time.sleep(FLUSH_WAIT)
            broker.stop(signal.SIGKILL)
            if (r + 1) % 10 == 0 or r + 1 == rounds:
                print(f"  {r + 1}/{rounds} kill -9 rounds ok "
                      f"({time.monotonic() - started:.0f} s)", flush=True)

        # A graceful restart keeps everything too.
        broker.start()
        sleeper = Client(broker.port, "sleeper", clean_start=False, session_expiry=3600)
        present, _ = sleeper.connect()
        got = [m.payload.decode() for m in drain(sleeper, MESSAGES_PER_ROUND)]
        want = [f"q/{rounds - 1}/{i}" for i in range(MESSAGES_PER_ROUND)]
        if not present or got != want:
            return fail(rounds, broker, f"final: present={present}, got {got}")
        sleeper.disconnect()
        code = broker.stop()
        if code != 0:
            return fail(rounds, broker, f"graceful stop exited {code}")
        aside = list((broker.dir / "state").glob("kestrel.redb.corrupt-*"))
        if aside:
            return fail(rounds, broker, f"corrupt files were moved aside: {aside}")
        size = (broker.dir / "state" / "kestrel.redb").stat().st_size
        print(f"crash loop: {rounds} rounds of kill -9, nothing lost, file {size // 1024} KiB")
        broker.cleanup()
        return 0
    finally:
        broker.stop()


if __name__ == "__main__":
    sys.exit(main())
