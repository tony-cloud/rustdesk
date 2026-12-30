#!/usr/bin/env python3
"""Bridge a local Mac probe to a trusted, authenticated guest --import command.

Run as the desktop user with --synthetic or --export, then -- and the complete
guest command (no shell). Use a binary-clean transport without a terminal.
Pass the socket path printed on stdout to the matching Mac probe within 120 s.
"""

import ctypes
import os
import re
import select
import signal
import socket
import subprocess
import sys
import tempfile
import time


def check_peer(peer, expected):
    getpeereid = ctypes.CDLL(None, use_errno=True).getpeereid
    identity = ctypes.POINTER(ctypes.c_uint)
    getpeereid.argtypes = (ctypes.c_int, identity, identity)
    uid, gid = ctypes.c_uint(), ctypes.c_uint()
    if getpeereid(peer.fileno(), ctypes.byref(uid), ctypes.byref(gid)) or uid.value != expected:
        raise PermissionError()


def await_guest(guest):
    marker = b"VHCI-READY\n"
    deadline = time.monotonic() + 15
    while marker:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not select.select([guest.stdout], [], [], remaining)[0]:
            raise TimeoutError()
        chunk = guest.stdout.read(len(marker))
        if not chunk or not marker.startswith(chunk):
            raise ConnectionError()
        marker = marker[len(chunk):]


class Direction:
    """Hold at most one 64 KiB chunk while delaying or waiting for a write."""

    def __init__(self, source, destination):
        self.source = source
        self.destination = destination
        self.total = 0
        self.pending = b""
        self.ready = 0

    def receive(self):
        chunk = os.read(self.source.fileno(), 65536)
        if not chunk:
            if isinstance(self.destination, socket.socket):
                self.destination.shutdown(socket.SHUT_WR)
            else:
                self.destination.close()
            self.source = None
            return
        self.total += len(chunk)
        if self.total > 16 * 1024 * 1024:
            raise OverflowError()
        self.pending = chunk
        self.ready = time.monotonic() + 0.080

    def send(self):
        count = os.write(self.destination.fileno(), self.pending)
        if count == 0:
            raise ConnectionError()
        self.pending = self.pending[count:]


def relay(peer, guest):
    for endpoint in (peer, guest.stdin, guest.stdout):
        os.set_blocking(endpoint.fileno(), False)
    directions = (Direction(peer, guest.stdin), Direction(guest.stdout, peer))
    deadline = time.monotonic() + 45
    while any(d.source for d in directions):
        now = time.monotonic()
        if now >= deadline:
            raise TimeoutError()
        wake = min([deadline] + [d.ready for d in directions if d.pending and d.ready > now])
        readers = [d.source for d in directions if d.source and not d.pending]
        writers = [d.destination for d in directions if d.pending and d.ready <= now]
        readable, writable, _ = select.select(readers, writers, [], wake - now)
        for direction in directions:
            try:
                if direction.source in readable:
                    direction.receive()
                elif direction.destination in writable:
                    direction.send()
            except BlockingIOError:
                continue
    return tuple(d.total for d in directions)


def run(expected, command):
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="vhci-") as directory, \
            socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener, \
            subprocess.Popen(command, bufsize=0, start_new_session=True, stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE) as guest:
        try:
            await_guest(guest)
            path = os.path.join(directory, "probe.sock")
            listener.bind(path)
            listener.setblocking(False)
            listener.listen(1)
            print(path, flush=True)
            ready = select.select([listener, guest.stdout], [], [], 120)[0]
            if guest.stdout in ready or guest.poll() is not None:
                raise ConnectionError()
            if listener not in ready:
                raise TimeoutError()
            with listener.accept()[0] as peer:
                listener.close()
                check_peer(peer, expected)
                sent, received = relay(peer, guest)
            if guest.wait(timeout=5) or not sent or not received:
                raise ConnectionError()
            print(f"Relayed {sent} bytes to guest and {received} bytes to Mac", file=sys.stderr)
        finally:
            guest.stdin.close()
            if guest.poll() is None:
                try:
                    guest.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    os.killpg(guest.pid, signal.SIGKILL)
                    guest.wait(timeout=2)
            # Never forward raw diagnostics, which can contain IDs or transport details.
            os.set_blocking(guest.stderr.fileno(), False)
            for line in (guest.stderr.read(4096) or b"").splitlines():
                if re.fullmatch(rb"VHCI (GET_CONFIGURATION [12]|released) [0-9]{1,6} ms", line):
                    print(line.decode("ascii"), file=sys.stderr)


def interrupt(signum, frame):
    raise KeyboardInterrupt()


if __name__ == "__main__":
    if (sys.platform != "darwin" or os.getuid() == 0 or os.geteuid() != os.getuid()
            or os.stat("/dev/console").st_uid != os.getuid()):
        sys.exit("Run the relay as the macOS desktop user.")
    if len(sys.argv) < 4 or sys.argv[1] not in ("--synthetic", "--export") or sys.argv[2] != "--":
        sys.exit("Usage: relay.py (--synthetic|--export) -- GUEST_COMMAND [ARG ...]")
    signal.signal(signal.SIGTERM, interrupt)
    signal.signal(signal.SIGHUP, interrupt)
    try:
        run(0 if sys.argv[1] == "--export" else os.getuid(), sys.argv[3:])
    except (KeyboardInterrupt, OSError, OverflowError, subprocess.SubprocessError) as error:
        sys.exit(f"VHCI relay stopped ({type(error).__name__}).")
