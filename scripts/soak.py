#!/usr/bin/env python3
"""Use a node hard for days, kill it again and again, and check every file.

    python3 scripts/soak.py <lg> <folder> [--hours 168]

The folder is created, and should be on the disk you want to test. Several
clients store, replace, delete and restore files at the same time. Every few
minutes the daemon is killed, sometimes its index is deleted too, and after the
restart every file must be exactly what was last acknowledged.

To test a power cut, pull the plug while this runs. Then start it again with the
same arguments: it checks everything first and goes on. What it knows about the
files is in `expected.log` in the folder, written to the disk before and after
every change.

It stops at the first thing that is wrong, says what, and keeps the folder.
"""

import argparse
import hashlib
import json
import os
import random
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "sdk" / "python"))

from localgarage import LocalGarageClient, LocalGarageError  # noqa: E402

NAMES = 400
CLIENTS = 6
SIZES = [0, 100, 4096, 4097, 50_000, 300_000, 5_000_000, 13_000_000]
WEIGHTS = [1, 8, 4, 4, 8, 6, 3, 1]
# What the node answers when something is wrong with itself.
DAMAGE = {"data_corrupt", "data_missing", "manifest_mismatch", "internal"} | {
    "index_corrupt",
    "journal_damaged",
    "journal_unusable",
}


class Wrong(Exception):
    """The node lost or changed something."""


def contents(key):
    """The bytes of a key `<seed>-<size>`. Few seeds, so that the disk does not
    fill up: the same contents are stored once."""
    seed, size = map(int, key.split("-"))
    block = hashlib.shake_256(str(seed).encode()).digest(1 << 16)
    # Every 64 KiB is different, so that no two chunks are the same.
    parts = (i.to_bytes(8, "big") + block[8:] for i in range(size // len(block) + 1))
    return b"".join(parts)[:size]


class Expected:
    """What each name may contain: a set of keys, where None is "no file".

    One key if the last change was answered. Otherwise the one before, or any
    that was tried since."""

    def __init__(self, path):
        self.names = {}
        self.lock = threading.Lock()
        if path.exists():
            with path.open(errors="replace") as lines:
                for line in lines:
                    try:
                        name, key, answered = json.loads(line)
                    except ValueError:
                        # Empty, or cut off before its change was even tried.
                        continue
                    self.apply(name, key, answered)
        self.log = path.open("a")
        self.log.write("\n")

    def apply(self, name, key, answered):
        before = self.names.get(name, {None})
        self.names[name] = {key} if answered else before | {key}

    def note(self, name, key, answered):
        with self.lock:
            self.apply(name, key, answered)
            self.log.write(json.dumps([name, key, answered]) + "\n")
            self.log.flush()
            os.fsync(self.log.fileno())


class Soak:
    def __init__(self, options):
        self.lg = str(Path(options.lg).resolve())
        self.folder = Path(options.folder)
        self.vault = self.folder / "vault"
        self.url = f"http://127.0.0.1:{options.port}"
        self.port = options.port
        self.folder.mkdir(parents=True, exist_ok=True)
        if not (self.vault / "node_id").exists():
            shutil.rmtree(self.vault, ignore_errors=True)
            account = ["--admin-username", "soak", "--admin-password-stdin"]
            password = os.urandom(16).hex().encode()
            subprocess.run(
                [self.lg, "init", str(self.vault), *account], input=password, check=True
            )
        self.expected = Expected(self.folder / "expected.log")
        self.daemon = None
        self.stop = threading.Event()
        self.wrong = []
        self.changes = 0

    def start(self):
        log = (self.folder / "daemon.log").open("a")
        self.daemon = subprocess.Popen(
            [self.lg, "serve", str(self.vault), "--bind", f"127.0.0.1:{self.port}"]
            + ["--allow-anonymous", "--scrub-interval-hours", "1", "--scrub-rate", "50"],
            stdout=log,
            stderr=log,
        )
        client = LocalGarageClient(self.url, timeout=10)
        give_up = time.time() + 600
        while True:
            if self.daemon.poll() is not None:
                raise Wrong("the daemon does not start; see daemon.log")
            try:
                client.health()
                return
            except LocalGarageError:
                if time.time() > give_up:
                    raise Wrong("the daemon does not answer after 10 minutes")
                time.sleep(0.2)

    def client(self, number):
        """Change files that are this client's alone until told to stop."""
        chance = random.Random()
        client = LocalGarageClient(self.url, timeout=120)
        names = range(number, NAMES, CLIENTS)
        while not self.stop.is_set():
            name = f"client{number}/file{chance.choice(names)}"
            current = self.expected.names.get(name, {None})
            try:
                if len(current) > 1:
                    # Something went wrong here before. See what it is now.
                    self.check(client, name)
                elif current != {None} and chance.random() < 0.4:
                    self.check(client, name)
                elif current != {None} and chance.random() < 0.2:
                    self.delete_and_maybe_restore(client, chance, name, *current)
                else:
                    self.store(client, chance, name)
            except Wrong as wrong:
                self.wrong.append(str(wrong))
                self.stop.set()
            except (LocalGarageError, OSError) as error:
                kind = getattr(error, "kind", "")
                if kind in DAMAGE or kind == "not_found":
                    self.wrong.append(f"{name}: {error}")
                    self.stop.set()
                time.sleep(0.5)

    def store(self, client, chance, name):
        size = chance.choices(SIZES, WEIGHTS)[0]
        # Few large ones, so that it all fits on a small disk.
        key = f"{chance.randrange(300 if size < 1_000_000 else 20)}-{size}"
        data = contents(key)
        self.expected.note(name, key, False)
        if len(data) > 1_000_000 and chance.random() < 0.5:
            client.upload_resumable(name, data, chunk_size=1 << 20)
        else:
            client.put(name, data)
        self.expected.note(name, key, True)
        self.changes += 1

    def delete_and_maybe_restore(self, client, chance, name, key):
        self.expected.note(name, None, False)
        client.delete(name)
        self.expected.note(name, None, True)
        if chance.random() < 0.5:
            self.expected.note(name, key, False)
            client._json("POST", "/v1/trash/restore", {"name": name}, mutating=True)
            self.expected.note(name, key, True)
        self.changes += 1

    def check(self, client, name):
        allowed = self.expected.names.get(name, {None})
        try:
            data = client.get(name)
        except LocalGarageError as error:
            if error.kind in DAMAGE:
                raise Wrong(f"{name}: {error}") from error
            if error.kind != "not_found":
                raise
            data = None
        for key in allowed:
            if data == (None if key is None else contents(key)):
                self.expected.note(name, key, True)
                return
        found = "nothing" if data is None else f"{len(data)} other bytes"
        raise Wrong(f"{name} should be {' or '.join(map(str, allowed))}, but there is {found}")

    def check_all(self):
        client = LocalGarageClient(self.url, timeout=120)
        for name in sorted(self.expected.names):
            self.check(client, name)
        listed = {item.name for item in client.list_objects(limit=10_000).objects}
        known = {name for name, keys in self.expected.names.items() if keys != {None}}
        if listed != known:
            odd = sorted(listed ^ known)
            raise Wrong(
                f"{len(odd)} files are listed but should not be, or the other way round: "
                + ", ".join(odd[:10])
            )
        return len(listed)

    def maintain(self, client, chance):
        """What an administrator might do meanwhile."""
        try:
            chance.choice([client.pack, client.compact, client.scrub, lambda: client.gc(apply=True)])()
        except (LocalGarageError, OSError):
            pass  # it may be busy, or just have been killed

    def round(self, chance, seconds):
        self.stop.clear()
        clients = [
            threading.Thread(target=self.client, args=[number]) for number in range(CLIENTS)
        ]
        for client in clients:
            client.start()
        end = time.time() + seconds
        admin = LocalGarageClient(self.url, timeout=120)
        while time.time() < end and not self.stop.is_set():
            time.sleep(min(5, max(0.1, end - time.time())))
            if chance.random() < 0.2:
                self.maintain(admin, chance)
        gently = chance.random() < 0.2
        if gently:
            self.daemon.terminate()
        else:
            self.daemon.kill()
        try:
            self.daemon.wait(90)
        except subprocess.TimeoutExpired:
            self.wrong.append("the daemon did not stop within 90 seconds")
            self.daemon.kill()
        self.stop.set()
        for client in clients:
            client.join()
        if self.wrong:
            raise Wrong("; ".join(self.wrong))
        return "stopped" if gently else "killed"

    def run(self, hours, longest):
        chance = random.Random()
        started = time.time()
        number = 0
        self.start()
        print(f"{self.check_all()} files are right at the start", flush=True)
        while time.time() < started + hours * 3600:
            number += 1
            how = self.round(chance, chance.uniform(longest / 20, longest))
            if chance.random() < 0.1:
                for name in ("index.db", "index.db-wal", "index.db-shm"):
                    (self.vault / name).unlink(missing_ok=True)
                shutil.rmtree(self.vault / "staging", ignore_errors=True)
                how += ", and its index deleted"
            self.start()
            files = self.check_all()
            hour = (time.time() - started) / 3600
            print(
                f"{hour:7.2f} h  round {number}: {how}; "
                f"{files} files right after {self.changes} changes",
                flush=True,
            )
        self.daemon.terminate()
        self.daemon.wait(90)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("lg", help="the program to test")
    parser.add_argument("folder", help="a new folder, or one from before to go on with")
    parser.add_argument("--hours", type=float, default=168, help="default: a week")
    parser.add_argument("--longest-round", type=float, default=600, help="seconds (600)")
    parser.add_argument("--port", type=int, default=7794)
    options = parser.parse_args()
    soak = Soak(options)
    try:
        soak.run(options.hours, options.longest_round)
    except (Wrong, LocalGarageError) as wrong:
        print(f"\nWRONG: {wrong}\nEverything is still in {soak.folder}", file=sys.stderr)
        return 1
    finally:
        if soak.daemon and soak.daemon.poll() is None:
            soak.daemon.kill()
    print("nothing was lost")
    return 0


if __name__ == "__main__":
    sys.exit(main())
