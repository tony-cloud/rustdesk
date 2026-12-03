#!/usr/bin/env python3
"""Add fixture observations in a disposable copy of the app source."""

import argparse
import hashlib
import os
from pathlib import Path
import tempfile

SOURCE = Path(__file__).resolve().parents[2]
PROBE = "crate::transport_v1::integration_tests::host_observation"
PATCHES = {
    "src/transport_v1/integration_tests.rs": [],
    "src/transport_v1/admission.rs": [
        ("        check_ready(&bytes, attempt, &claims.pairing_id)?;",
         '        #[cfg(all(test, target_os = "macos"))]\n'
         '        crate::transport_v1::integration_tests::ready_observation('
         'attempt, &claims.pairing_id, stream.local_addr());', True),
    ],
    "src/server.rs": [
        ("    let id = server.write().unwrap().get_new_id();",
         f'    #[cfg(all(test, target_os = "macos", feature = "transport-v1"))]\n'
         f'    if meta.transport_v1.is_some() {{ {PROBE}("connection", id, stream.local_addr()); }}', True),
    ],
    "src/server/connection.rs": [
        ("    async fn on_message(&mut self, msg: Message) -> bool {",
         f'            #[cfg(all(test, target_os = "macos", feature = "transport-v1"))]\n'
         f'            if self.transport_v1.is_some() && matches!(msg.union.as_ref(), Some(message::Union::LoginRequest(_))) {{ {PROBE}("login", self.inner.id(), self.stream.local_addr()); }}', True),
        ("        self.authorized = true;",
         f'        #[cfg(all(test, target_os = "macos", feature = "transport-v1"))]\n'
         f'        if self.transport_v1.is_some() {{ {PROBE}("authorized", self.inner.id(), self.stream.local_addr()); }}', True),
    ],
    "src/rendezvous_mediator.rs": [
        # This unrelated service startup probe contacts hardcoded public STUN servers.
        ("        crate::test_nat_type();", "        #[cfg(not(test))]", False),
    ],
}


def replace_file(path, data):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as out:
        out.write(data)
        out_name = out.name
    os.chmod(out_name, path.stat().st_mode & 0o777)
    os.replace(out_name, path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("overlay", type=Path)
    args = parser.parse_args()
    overlay = args.overlay.resolve(strict=True)
    if overlay == SOURCE or overlay.is_relative_to(SOURCE):
        parser.error("supply a disposable overlay outside the source checkout")
    updates = []
    for rel, patches in PATCHES.items():
        path = overlay / rel
        if path.resolve(strict=True) != path:
            raise ValueError(f"expected an independent overlay path for {rel}")
        original = (SOURCE / rel).read_bytes()
        if original != path.read_bytes():
            raise ValueError(f"overlay and source differ for {rel}")
        altered = original.decode()
        for needle, extra, after in patches:
            if altered.count(needle) != 1:
                raise ValueError(f"expected exactly one probe location for {rel}: {needle}")
            altered = altered.replace(needle, f"{needle}\n{extra}" if after else f"{extra}\n{needle}")
        if rel == "src/transport_v1/integration_tests.rs":
            needle = "const FIXTURE_INSTRUMENTED: bool = false;"
            if altered.count(needle) != 1:
                raise ValueError("fixture marker changed")
            altered = altered.replace(needle, "const FIXTURE_INSTRUMENTED: bool = true;")
        updates.append((path, altered.encode(), rel, original))
    for path, data, rel, original in updates:
        replace_file(path, data)
        print(f"{rel} {hashlib.sha256(original).hexdigest()} -> {hashlib.sha256(data).hexdigest()}")


if __name__ == "__main__":
    main()
