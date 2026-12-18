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
DOWNLOAD_BYTES = 512 * 1024 + 19
UPLOAD_BYTES = 384 * 1024 + 31
REVOKED = {"event": "message", "kind": "transport-v1-terminal-error", "title": "Error",
           "text": "File transfer permission was revoked", "retry": False}
REVOKED_RECOVERY = (
    {"event": "message", "kind": "transport-v1-terminal-error", "title": "Error",
     "text": "QUIC stream closed", "retry": False},
    {"event": "message", "kind": "transport-v1-terminal-error", "title": "Error",
     "text": "connection lost", "retry": False},
)


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


class Run:
    def __init__(self, root, args, bounded_end):
        self.root = root
        self.args = args
        self.bounded_end = bounded_end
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
            if self.args.runtime_parent:
                ipc = self.root / f"ipc-{side}"
                require(len(os.fsencode(ipc / "ipc_cm")) < 104, "fixture IPC path is too long")
            else:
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
        (self.root / "source/payload.bin").write_bytes(secrets.token_bytes(DOWNLOAD_BYTES))
        if self.bounded_end:
            for subdir in ("upload", "uploaded"):
                (self.root / subdir).mkdir(mode=0o700)
            (self.root / "upload/upload.bin").write_bytes(secrets.token_bytes(UPLOAD_BYTES))

    def spawn(self, role):
        env = dict(os.environ)
        for var in list(env):
            if "proxy" in var.lower() or var.startswith(("RUSTDESK_", "TCDESK_", "HBBS_", "HBBR_", "NATIVE_V1_")):
                del env[var]
        home = self.root / role
        env.update(HOME=str(home), TMPDIR=str(home), XDG_CONFIG_HOME=str(home / ".config"),
                   NATIVE_V1_FIXTURE_ROOT=str(self.root), NATIVE_V1_ROLE=role,
                   NATIVE_V1_PURPOSE=self.args.purpose, RUST_LOG="info")
        if role == "server":
            if self.args.recovery_udp_loss:
                env["NATIVE_V1_UDP_PROXY"] = "1"
            cmd = self.args.server
        else:
            side = "host" if role in ("host", "cm") else "viewer"
            env["NATIVE_V1_APP"] = self.ipc[side][0]
            if self.args.runtime_parent:
                env["NATIVE_V1_IPC_DIR"] = str(self.ipc[side][1])
            if self.bounded_end:
                env["NATIVE_V1_BOUNDED_FILES"] = self.bounded_end
            if self.args.recovery_udp_loss and role in ("host", "viewer", "settings"):
                env["NATIVE_V1_RECOVERY"] = "files"
                if role in ("host", "viewer"):
                    env["TCDESK_QUIC_RECOVERY"] = "files"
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

    def check_errors(self, expect_revocation=False):
        errors = self.events("viewer", "error") + [
            row for row in self.events("viewer", "message")
            if row["kind"] in ("error", "custom-error", "re-input-password", "input-password",
                               "transport-v1-terminal-error")
        ]
        if self.args.recovery_udp_loss:
            ok_revoke = expect_revocation and len(errors) == 1 and errors[0] in REVOKED_RECOVERY
        else:
            ok_revoke = expect_revocation and errors == [REVOKED]
        require(not errors or ok_revoke, f"viewer reported {errors}")
        require(not any(row["error"] or row["cancelled"] for row in self.events("cm", "cm_upload")),
                "CM reported an upload error or cancellation")

    def wait(self, what, predicate, timeout=40, *, viewer_may_exit=False, expect_revocation=False):
        until = time.monotonic() + timeout
        while True:
            for role, job in self.jobs.items():
                status = job.poll()
                require(status is None or (role == "viewer" and viewer_may_exit and status == 0),
                        f"{role} exited ({status}) while waiting for {what}")
            self.check_errors(expect_revocation)
            if predicate():
                return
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

    def verify_payload(self, source_path, received_path, expected_size):
        source = (self.root / source_path).read_bytes()
        received = (self.root / received_path).read_bytes()
        source_sha256 = hashlib.sha256(source).hexdigest()
        received_sha256 = hashlib.sha256(received).hexdigest()
        require(len(source) == expected_size and source == received and source_sha256 == received_sha256,
                f"received file differs from {source_path}")
        return {"bytes": len(received), "source_sha256": source_sha256,
                "received_sha256": received_sha256}

    def exercise_bounded_files(self):
        self.wait_for_authorization()
        self.wait("initial remote listing", lambda: self.events("viewer", "initial_listing"))
        session = self.verify_session(files=True)
        conn = session["host_connection"]
        ready = self.one("host", "file_cm_ready")
        require(ready["connection"] == conn and ready["local"] == self.one("host", "connection")["local"],
                "bounded CM Ready belongs to a different host connection")
        require(self.one("viewer", "bounded_file_loop")["round"] == 1,
                "bounded viewer loop did not enter round 1")
        listing = self.one("viewer", "initial_listing")
        require(listing == {"event": "initial_listing", "id": 0, "source_dir": True, "entries": 1,
                            "name": "payload.bin", "size": DOWNLOAD_BYTES},
                f"unexpected initial remote listing {listing}")
        require(not self.events("viewer", "file_request") and not self.events("viewer", "upload_request"),
                "an explicit file request preceded the initial listing")

        recovery_summary = None
        if self.args.recovery_udp_loss:
            self.wait("healthy host and viewer recovery proofs", lambda: (
                any(not row["recovered"] for row in self.events("host", "recovery_proven"))
                and any(not row["recovered"] for row in self.events("viewer", "recovery_proven"))
            ), timeout=20)
            host_local = self.one("host", "ready")["local"]
            host_peer = f"127.0.0.1:{host_local.rsplit(':', 1)[1]}" if host_local.startswith("0.0.0.0:") else host_local
            blackhole = self.root / "udp-blackhole"
            tmp_blackhole = self.root / "udp-blackhole.tmp"
            tmp_blackhole.write_text(json.dumps({"drop_addr": host_peer}))
            tmp_blackhole.replace(blackhole)
            self.wait("UDP blackhole start", lambda: self.events("server", "udp_blackhole_started"), timeout=10)
            outage_started = time.monotonic()
            (self.root / "continue-session").touch()
            self.wait("missed recovery proof window during active download", lambda: (
                bool(self.events("viewer", "recovery_disrupted"))
                or bool(self.events("host", "recovery_disrupted"))
            ), timeout=20)
            time.sleep(1.0)
            blackhole.unlink()
            self.wait("UDP blackhole restore", lambda: self.events("server", "udp_blackhole_restored"), timeout=10)
            outage_seconds = time.monotonic() - outage_started
            restored = self.one("server", "udp_blackhole_restored")
            require(restored["addr"] == host_peer
                    and restored["host_to_relay_dropped"] > 0
                    and restored["relay_to_host_dropped"] > 0,
                    f"expected bidirectional UDP drops on {host_peer}, got {restored}")
            self.wait("post-outage recovery proofs from host and viewer", lambda: (
                any(row["recovered"] for row in self.events("viewer", "recovery_proven"))
                and any(row["recovered"] for row in self.events("host", "recovery_proven"))
            ), timeout=25)
            recovery_summary = {
                "negotiated_peer_features": session["negotiated"]["peer_features"],
                "host_local": host_local,
                "outage_seconds": round(outage_seconds, 3),
                "host_to_relay_dropped": restored["host_to_relay_dropped"],
                "relay_to_host_dropped": restored["relay_to_host_dropped"],
                "host_disrupted": len(self.events("host", "recovery_disrupted")),
                "viewer_disrupted": len(self.events("viewer", "recovery_disrupted")),
                "host_recovered": sum(1 for r in self.events("host", "recovery_proven") if r["recovered"]),
                "viewer_recovered": sum(1 for r in self.events("viewer", "recovery_proven") if r["recovered"]),
            }
        else:
            (self.root / "continue-session").touch()
        self.wait("download job 37", lambda: any(
            row["id"] == 37 for row in self.events("viewer", "job_done")))
        download = self.verify_payload("source/payload.bin", "receiver/payload.bin", DOWNLOAD_BYTES)
        (self.root / "upload-file").touch()
        self.wait("settled upload job 38", lambda: any(
            row["id"] == 38 and row["done"] for row in self.events("cm", "cm_upload")) and any(
            row["id"] == 38 for row in self.events("viewer", "job_done")))
        upload = self.verify_payload("upload/upload.bin", "uploaded/upload.bin", UPLOAD_BYTES)
        require(download["source_sha256"] != upload["source_sha256"], "payloads were not distinct")

        revoke = self.bounded_end == "revoke"
        require(not self.events("cm", "cm_removed") and not any(
            not row["enabled"] for row in self.events("viewer", "file_permission")),
            "file permission or CM connection ended before teardown was requested")
        before_teardown = time.monotonic()
        (self.root / ("revoke-file-permission" if revoke else "close-session")).touch()
        self.wait("viewer to exit", lambda: self.jobs["viewer"].returncode == 0, timeout=15,
                  viewer_may_exit=True, expect_revocation=revoke)
        viewer_exit = time.monotonic() - before_teardown
        self.wait("matching CM row to close or disconnect", lambda: self.events("cm", "cm_removed"),
                  timeout=15, viewer_may_exit=True, expect_revocation=revoke)
        cm_removed = time.monotonic() - before_teardown

        require(self.verify_session(files=True) == session, "session changed during file transfers")
        for event, job in (("file_request", 37), ("upload_request", 38)):
            require(self.one("viewer", event) == {"event": event, "id": job, "round": 1},
                    f"wrong session or job for {event}")
        require([row["id"] for row in self.events("viewer", "job_done")] == [37, 38],
                "expected one completion each for download 37 and upload 38")
        cm_upload = self.events("cm", "cm_upload")
        require(all(row["connection"] == conn and row["id"] == 38 for row in cm_upload) and
                [row["done"] for row in cm_upload].count(True) == 1 and cm_upload[-1]["done"],
                "expected one settled CM upload on the authorized connection")
        removed = self.one("cm", "cm_removed")
        require(removed["connection"] == conn and type(removed["close"]) is bool,
                f"unexpected CM row teardown {removed}")
        require(self.verify_payload("source/payload.bin", "receiver/payload.bin", DOWNLOAD_BYTES) == download,
                "download changed during teardown")
        require(self.verify_payload("upload/upload.bin", "uploaded/upload.bin", UPLOAD_BYTES) == upload,
                "upload changed during teardown")
        loop_exit = self.one("viewer", "file_loop_exit")
        require(loop_exit == {"event": "file_loop_exit", "round": 1, "reconnects": 0,
                              "local_close": not revoke} and self.one("viewer", "closed")["round"] == 1,
                f"unexpected viewer exit {loop_exit}")
        viewer_events = self.events("viewer")
        require(viewer_events.index(listing) < viewer_events.index(self.one("viewer", "file_request")),
                "viewer did not observe the initial listing before requesting files")
        denied = [row for row in self.events("viewer", "file_permission") if not row["enabled"]]
        if revoke:
            require(self.one("cm", "cm_revoke")["connection"] == conn, "wrong CM connection revoked")
            if self.args.recovery_udp_loss:
                msg = self.one("viewer", "message")
                require(msg in REVOKED_RECOVERY,
                        f"viewer did not report a single non-retryable Probe v2 revocation close: {msg}")
                require(viewer_events.index(msg) < viewer_events.index(loop_exit),
                        "viewer exited out of order after Probe v2 revocation")
            else:
                require(self.one("viewer", "message") == REVOKED and len(denied) == 1,
                        "viewer did not report a single non-retryable permission revocation")
                require(viewer_events.index(denied[0]) < viewer_events.index(REVOKED) < viewer_events.index(loop_exit),
                        "viewer exited out of order after permission revocation")
            require(not self.events("viewer", "close_requested"), "viewer requested a local close")
        else:
            require(self.one("viewer", "close_requested")["round"] == 1 and not denied and
                    not self.events("cm", "cm_revoke"), "unexpected permission change during normal close")
            require(not self.events("viewer", "message"), "viewer displayed a message during normal close")
        self.check_errors(expect_revocation=revoke)
        session.update(purpose="files", round=1, reconnects=0, bounded_files=True,
                       initial_listing=listing, download=download, upload=upload, teardown=self.bounded_end,
                       cm_row_closed=removed["close"], viewer_exit_observed_seconds=viewer_exit,
                       cm_teardown_observed_seconds=cm_removed)
        if recovery_summary is not None:
            session["recovery_udp_loss"] = recovery_summary
        return session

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
        if self.bounded_end:
            return self.exercise_bounded_files()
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
        registered = self.events("server", "registered")
        enrollment = json.loads((self.root / "enrollment.json").read_text())
        host_features = 0x21 if self.args.recovery_udp_loss else 0x01
        require(registered and all(
            row["id"] == enrollment["id"] and row["service_features"] == 0x0f
            and row["peer_features"] == host_features and sorted(row["purposes"]) == [0, 1]
            for row in registered), f"unexpected host registration {registered}")
        negotiated = self.one("server", "negotiated")
        selected = 0x11 if self.args.recovery_udp_loss else 0x01
        require(negotiated["purpose"] == (1 if files else 0)
                and negotiated["viewer_features"] == selected and negotiated["peer_features"] == selected,
                f"unexpected viewer offer or selected profile {negotiated}")
        commit = self.one("server", "commit")
        for role, event in (("server", "negotiated"), ("server", "invitation"), ("server", "accepted"), ("server", "relay_pair"),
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
        return {"route": route, "registration": registered[0], "negotiated": negotiated,
                "commit": commit, "host_connection": connection}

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


def run_case(args, bounded_end, evidence):
    if evidence:
        evidence.mkdir(mode=0o700)
    with tempfile.TemporaryDirectory(prefix="native-v1-", dir=args.runtime_parent or "/private/tmp") as tmp:
        root = Path(tmp)
        run = Run(root, args, bounded_end)
        try:
            result = run.execute()
            if evidence:
                (evidence / "result.json").write_text(json.dumps(result, indent=2))
            return result
        except Exception:
            for path in sorted(root.glob("*.log")):
                last = path.read_text(errors="replace").splitlines()[-10:]
                print(f"{path.name}: " + "\n".join(last), file=sys.stderr)
            raise
        finally:
            run.stop()
            if evidence:
                for path in root.glob("*-events.jsonl"):
                    shutil.copyfile(path, evidence / path.name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client", required=True, type=lambda p: Path(p).resolve(strict=True))
    parser.add_argument("--purpose", required=True, choices=("files", "desktop"))
    parser.add_argument("--control-loss", action="store_true",
                        help="stop and restart strict WSS after login, then download in the same session")
    parser.add_argument("--bounded-files", action="store_true",
                        help="run separate bounded Files sessions for normal close and CM permission revocation")
    parser.add_argument("--recovery-udp-loss", action="store_true",
                        help="negotiate Recovery (0x11) and blackhole host UDP mid-session before restoring")
    parser.add_argument("--runtime-parent", type=lambda p: Path(p).resolve(strict=True),
                        help="place temporary run files and IPC sockets under this directory")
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
    if args.bounded_files and (args.purpose != "files" or args.control_loss):
        parser.error("--bounded-files requires --purpose files and a stable control listener")
    if args.recovery_udp_loss and (args.purpose != "files" or not args.bounded_files):
        parser.error("--recovery-udp-loss currently requires --purpose files --bounded-files")
    if not args.server or "/Applications/" in str(args.client):
        parser.error("supply the fixture test executable and strict-only server launcher")
    if args.bounded_files:
        if args.evidence:
            args.evidence.mkdir(mode=0o700)
        result = {}
        failures = {}
        for mode in ("close", "revoke"):
            try:
                result[mode] = run_case(args, mode, args.evidence / mode if args.evidence else None)
            except Exception as error:
                failures[mode] = error
        if failures:
            details = ", ".join(f"{mode} ({error})" for mode, error in failures.items())
            raise RuntimeError(f"bounded Files cases failed: {details}") from next(iter(failures.values()))
        if args.evidence:
            (args.evidence / "result.json").write_text(json.dumps(result, indent=2))
    else:
        result = run_case(args, None, args.evidence)
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
