#!/usr/bin/env python3
"""Drive one native macOS viewer round through the strict loopback HBBS and HBBr."""

import argparse
import base64
import errno
import hashlib
import json
import os
from pathlib import Path
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlparse


TEST = "transport_v1::integration_tests::subprocess"
CONTROL_DOWNTIME = 2


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


class Run:
    def __init__(self, root, args):
        self.root = root
        self.args = args
        self.jobs = {}
        self.ipc = {}
        self.owned_dirs = []
        self.ports = []

    def reserve_port(self):
        # Keep classic/API traffic inside this run, even if another local service is running.
        sock = socket.socket()
        sock.bind(("127.0.0.1", 0))
        self.ports.append(sock)
        return f"127.0.0.1:{sock.getsockname()[1]}"

    def initialize(self):
        suffix = secrets.token_hex(8)
        for side in ("host", "viewer"):
            name = "V1Fixture" + side + suffix
            ipc = Path(f"/tmp/{name}-{os.geteuid()}")
            ipc.mkdir(mode=0o700)
            self.owned_dirs.append(ipc)
            self.ipc[side] = (name, ipc)
        for subdir in ("host", "viewer", "settings", "cm", "source", "receiver", "server"):
            (self.root / subdir).mkdir(mode=0o700)
        (self.root / "ports.json").write_text(json.dumps({
            "classic": self.reserve_port(),
            "api": "http://" + self.reserve_port(),
        }))
        (self.root / "password").write_text(secrets.token_urlsafe(32))
        (self.root / "source/payload.bin").write_bytes(secrets.token_bytes(512 * 1024 + 19))

    def spawn(self, role):
        env = dict(os.environ)
        for var in list(env):
            if "proxy" in var.lower() or var.startswith(("RUSTDESK_", "HBBS_", "HBBR_")):
                del env[var]
        home = self.root / role
        env.update(HOME=str(home), TMPDIR=str(home), XDG_CONFIG_HOME=str(home / ".config"),
                   NATIVE_V1_FIXTURE_ROOT=str(self.root), NATIVE_V1_ROLE=role,
                   NATIVE_V1_PURPOSE=self.args.purpose, RUST_LOG="info")
        if role == "server":
            cmd = self.args.server
        else:
            side = "host" if role in ("host", "cm") else "viewer"
            env["NATIVE_V1_APP"] = self.ipc[side][0]
            cmd = [self.args.client, "--ignored", "--exact", TEST, "--nocapture", "--test-threads=1"]
        with (self.root / f"{role}.log").open("wb") as log:
            self.jobs[role] = subprocess.Popen(cmd, cwd=self.root, env=env, stdout=log,
                                               stderr=subprocess.STDOUT, start_new_session=True)

    def events(self, role, name=None):
        path = self.root / f"{role}-events.jsonl"
        if not path.exists():
            return []
        lines = path.read_bytes().split(b"\n")[:-1]
        rows = [json.loads(line) for line in lines]
        return [row for row in rows if not name or row["event"] == name]

    def check_errors(self):
        errors = self.events("viewer", "error") + [
            row for row in self.events("viewer", "message")
            if row["kind"] in ("error", "custom-error", "re-input-password", "input-password",
                               "transport-v1-terminal-error")
        ]
        require(not errors, f"viewer reported {errors}")

    def wait(self, what, predicate, timeout=40):
        until = time.monotonic() + timeout
        while not predicate():
            for role, job in self.jobs.items():
                require(job.poll() is None, f"{role} exited ({job.returncode}) while waiting for {what}")
            self.check_errors()
            require(time.monotonic() < until, f"timed out waiting for {what}")
            time.sleep(0.05)

    def one(self, role, event):
        rows = self.events(role, event)
        require(len(rows) == 1, f"expected one {role} {event}, got {rows}")
        return rows[0]

    def cycle_control(self):
        profile = json.loads((self.root / "profile.json").read_text())
        url = urlparse(profile["control_url"])
        require(url.scheme == "wss" and url.hostname == "localhost" and url.port,
                "unexpected fixture control URL")
        address = ("127.0.0.1", url.port)
        (self.root / "stop-control").touch()
        self.wait("strict WSS listener to stop", lambda: self.events("server", "control_stopped"))
        self.require_control_offline(address)
        first_refusal = time.monotonic()
        self.wait("WSS downtime", lambda: time.monotonic() - first_refusal >= CONTROL_DOWNTIME)
        self.require_control_offline(address)
        downtime = time.monotonic() - first_refusal
        (self.root / "restart-control").touch()
        self.wait("strict WSS listener to restart", lambda: self.events("server", "control_restarted"))
        self.wait("fresh host registration", lambda: len(self.events("server", "registered")) >= 2)
        return {"address": f"{address[0]}:{address[1]}", "refusal_interval_seconds": downtime}

    def require_control_offline(self, address):
        with socket.socket() as probe:
            probe.settimeout(1)
            error = probe.connect_ex(address)
        require(error == errno.ECONNREFUSED,
                f"expected WSS TCP connection refusal at {address}, got {error}")

    def verify_control_cycle(self, address, registered):
        kinds = ("registered", "control_stopped", "control_restarted")
        rows = [row for row in self.events("server") if row["event"] in kinds]
        require(rows == [registered, {"event": "control_stopped", "address": address},
                         {"event": "control_restarted", "address": address}, registered],
                f"unexpected control listener and registration events {rows}")
        require(not self.events("viewer", "message"), "viewer displayed a message during the run")

    def wait_for_authorization(self):
        self.wait("CM authorization", lambda: any(
            row["authorized"] for row in self.events("cm", "cm_login")))

    def execute(self):
        self.initialize()
        files = self.args.purpose == "files"
        self.spawn("cm")
        self.wait("host CM socket", (self.ipc["host"][1] / "ipc_cm").is_socket)
        self.spawn("host")
        self.wait("fresh host key", (self.root / "enrollment.json").is_file)
        self.spawn("server")
        self.wait("strict listeners", (self.root / "profile.json").is_file, 60)
        self.spawn("settings")
        self.wait("viewer settings IPC", (self.ipc["viewer"][1] / "ipc").is_socket)
        self.wait("proven host", lambda: self.events("server", "registered"))
        self.spawn("viewer")
        self.wait("peer login", lambda: self.events("viewer", "connected"))
        if self.args.control_loss:
            self.wait_for_authorization()
            established = self.verify_session(files)
            registered = self.one("server", "registered")
            enrollment = json.loads((self.root / "enrollment.json").read_text())
            require(registered["id"] == enrollment["id"], "wrong host registration")
            control = self.cycle_control()
            self.verify_control_cycle(control["address"], registered)
        (self.root / "continue-session").touch()
        if files:
            self.wait("download completion", lambda: self.events("viewer", "job_done"))
        elif self.args.require_frame:
            self.wait("decoded desktop frame", lambda: self.events("viewer", "frame"))
        self.wait_for_authorization()
        (self.root / "close-session").touch()
        require(self.jobs["viewer"].wait(timeout=15) == 0, "viewer failed to close")
        self.check_errors()
        result = self.verify_session(files)
        if self.args.control_loss:
            require(result == established, "session changed across WSS loss")
            self.verify_control_cycle(control["address"], registered)
            result["control_loss"] = control
        result.update(purpose=self.args.purpose, round=self.one("viewer", "closed")["round"],
                      decoded_frame=bool(self.events("viewer", "frame")))
        require(result["round"] == 1, "unexpected viewer round")
        if files:
            request = self.one("viewer", "file_request")
            require(request == {"event": "file_request", "id": 37, "round": result["round"]},
                    f"unexpected file request {request}")
            require(self.one("viewer", "job_done")["id"] == request["id"], "wrong completed job")
            source = (self.root / "source/payload.bin").read_bytes()
            received = (self.root / "receiver/payload.bin").read_bytes()
            require(source == received, "receiver content differs from source")
            result.update(bytes=len(received), sha256=hashlib.sha256(received).hexdigest())
        else:
            enrollment = json.loads((self.root / "enrollment.json").read_text())
            pk = base64.b64decode(enrollment["public_key"], validate=True).hex()
            fingerprint = " ".join(pk[i:i + 4] for i in range(0, len(pk), 4))
            require(self.one("viewer", "fingerprint")["value"] == fingerprint,
                    "viewer did not report the enrolled device fingerprint")
            result.update(fingerprint=fingerprint)
        return result

    def verify_session(self, files):
        route = self.one("viewer", "route")
        require(route == {"event": "route", "secure": True, "direct": False, "transport": "QUIC"},
                f"unexpected route {route}")
        require(self.one("viewer", "connected")["files"] == files, "wrong viewer purpose")
        self.one("viewer", "peer_info")
        commit = self.one("server", "commit")
        for role, event in (("server", "invitation"), ("server", "accepted"), ("server", "relay_pair"),
                            ("viewer", "ready"), ("host", "ready")):
            other = self.one(role, event)
            require(all(commit[key] == other[key] for key in ("attempt_id", "pairing_id")),
                    f"{event} refers to a different attempt")
        host = self.one("host", "connection")
        connection = host["connection"]
        require(host["local"] == self.one("host", "ready")["local"], "host accepted a different leg")
        for event in ("login", "authorized"):
            row = self.one("host", event)
            require(row["connection"] == connection and row["local"] == host["local"],
                    f"{event} refers to a different host connection")
        cm = [row for row in self.events("cm", "cm_login") if row["authorized"]]
        require(len(cm) == 1 and cm[0]["connection"] == connection and cm[0]["files"] == files
                and cm[0]["peer_id"] == "815005678", f"incorrect CM authorization {cm}")
        return {"route": route, "commit": commit, "host_connection": connection}

    def stop(self):
        # Children such as the host's short-lived caffeinate inherit our private process groups.
        for job in reversed(self.jobs.values()):
            try:
                os.killpg(job.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        for job in reversed(self.jobs.values()):
            try:
                job.wait(timeout=2)
            except subprocess.TimeoutExpired:
                os.killpg(job.pid, signal.SIGKILL)
                job.wait()
        for sock in self.ports:
            sock.close()
        for ipc in self.owned_dirs:
            shutil.rmtree(ipc)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client", required=True, type=lambda p: Path(p).resolve(strict=True))
    parser.add_argument("--purpose", required=True, choices=("files", "desktop"))
    parser.add_argument("--control-loss", action="store_true",
                        help="stop and restart strict WSS after login, then download in the same session")
    parser.add_argument("--require-frame", action="store_true")
    parser.add_argument("--evidence", type=Path, help="new directory for public event transcripts")
    parser.add_argument("server", nargs=argparse.REMAINDER, help="-- followed by strict server launcher")
    args = parser.parse_args()
    if args.server[:1] == ["--"]:
        args.server.pop(0)
    if sys.platform != "darwin" or os.geteuid() == 0:
        parser.error("run the macOS fixture as an ordinary console user")
    if args.require_frame and args.purpose != "desktop":
        parser.error("--require-frame requires --purpose desktop")
    if args.control_loss and args.purpose != "files":
        parser.error("--control-loss requires --purpose files")
    if not args.server or "/Applications/" in str(args.client):
        parser.error("supply the fixture test executable and strict-only server launcher")
    if args.evidence:
        args.evidence.mkdir(mode=0o700)
    with tempfile.TemporaryDirectory(prefix="native-v1-", dir="/private/tmp") as tmp:
        root = Path(tmp)
        run = Run(root, args)
        try:
            result = run.execute()
            print(json.dumps(result, indent=2))
            if args.evidence:
                (args.evidence / "result.json").write_text(json.dumps(result, indent=2))
        except Exception:
            for path in sorted(root.glob("*.log")):
                last = path.read_text(errors="replace").splitlines()[-10:]
                print(f"{path.name}: " + "\n".join(last), file=sys.stderr)
            raise
        finally:
            run.stop()
            if args.evidence:
                for path in root.glob("*-events.jsonl"):
                    shutil.copyfile(path, args.evidence / path.name)


if __name__ == "__main__":
    main()
