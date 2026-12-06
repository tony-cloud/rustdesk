#!/usr/bin/env python3
"""Add fixture observations in a disposable copy of the app source."""

import argparse
import hashlib
import os
from pathlib import Path
import tempfile

SOURCE = Path(__file__).resolve().parents[2]
PROBE = "crate::transport_v1::integration_tests::host_observation"
MACOS_TEST = '#[cfg(all(test, target_os = "macos"))]'
BOUNDED = 'std::env::var_os("NATIVE_V1_BOUNDED_FILES").is_some()'
RECOVERY = 'std::env::var("NATIVE_V1_RECOVERY").ok().as_deref()'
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
BOUNDED_PATCHES = {
    "src/server/connection/file_v1.rs": [
        ("                    Ok(CmStartup::Ready(cm)) => {",
         f'                        {MACOS_TEST}\n'
         f'                        {PROBE}("file_cm_ready", self.inner.id(), self.stream.local_addr());', True),
        ('        log::info!("#{} QUIC file session closed: {}", self.inner.id(), reason);',
         f'        {MACOS_TEST}\n'
         f'        {PROBE}("file_connection_closed", self.inner.id(), self.stream.local_addr());', False),
    ],
    "src/transport_v1/viewer_file_loop.rs": [
        ("        self.file_io = Some(files);",
         f'        {MACOS_TEST}\n'
         '        crate::transport_v1::integration_tests::bounded_viewer_observation(round);', True),
    ],
    "src/transport_v1/file_ingress.rs": [],
    "src/ui_session_interface.rs": [],
}
RECOVERY_FILES_PATCHES = {
    "src/transport_v1/policy.rs": [],
    "src/transport_v1/host.rs": [],
    "src/platform/transport_v1/macos_sources/mod.rs": [],
    "src/managed_policy/desktop_source.rs": [],
    "src/transport_v1/recovery.rs": [
        ("        self.deadline = Some(",
         f'        {MACOS_TEST}\n'
         '        if self.deadline.is_none() {\n'
         '            crate::transport_v1::integration_tests::recovery_observation(\n'
         '                "recovery_disrupted",\n'
         '                false,\n'
         '                self.probe.map_or(0, |probe| probe.time),\n'
         '            );\n'
         '        }', False),
        ("        if self.probe.is_some_and(|probe| probe.phase == Phase::Proven) {",
         f'            {MACOS_TEST}\n'
         '            crate::transport_v1::integration_tests::recovery_observation(\n'
         '                "recovery_proven",\n'
         '                self.deadline.is_some(),\n'
         '                self.probe.map_or(0, |probe| probe.time),\n'
         '            );', True),
    ],
}
IPC_PATH = ('fn ipc_parent_dir_for_uid(uid: u32, postfix: &str) -> String {\n'
            '    let app_name = APP_NAME.read().unwrap().clone();')
IPC_PATCHES = {
    "libs/hbb_common/src/config.rs": [
        (IPC_PATH, '    if cfg!(target_os = "macos") && app_name.starts_with("V1Fixture")\n'
         '        && uid == unsafe { libc::geteuid() as u32 } && !is_service_ipc_postfix(postfix)\n'
         '    {\n'
         '        if let Ok(path) = std::env::var("NATIVE_V1_IPC_DIR") {\n'
         '            return path;\n'
         '        }\n'
         '    }', True),
    ],
}
REPLACEMENTS = {
    "src/transport_v1/integration_tests.rs": [("const FIXTURE_INSTRUMENTED: bool = false;",
                                                "const FIXTURE_INSTRUMENTED: bool = true;")],
    "src/server/connection/file_v1.rs": [
        ("const HOST_FILE_IO_ENABLED: bool = false;", "const HOST_FILE_IO_ENABLED: bool = true;"),
        ("        if !HOST_FILE_IO_ENABLED {",
         f'        if !HOST_FILE_IO_ENABLED || !cfg!(all(test, target_os = "macos")) || !{BOUNDED} {{'),
    ],
    "src/transport_v1/file_ingress.rs": [
        ('        false && cfg!(any(windows, target_os = "macos", target_os = "linux"));',
         '        true && cfg!(any(windows, target_os = "macos", target_os = "linux"));'),
    ],
    "src/ui_session_interface.rs": [
        ('    let ui_sender = if SessionDataSender::FILE_WRITER_ENABLED && handler.is_file_transfer() {',
         '    let ui_sender = if SessionDataSender::FILE_WRITER_ENABLED && handler.is_file_transfer()\n'
         f'        && cfg!(all(test, target_os = "macos")) && {BOUNDED}\n'
         '    {'),
    ],
    "src/transport_v1/policy.rs": [
        ('        if self.enabled\n'
         '            && service_support\n'
         '            && !purposes.is_empty()\n'
         '            && purposes.iter().all(|p| self.qualified_purposes.contains(p))\n'
         '        {',
         '        let fixture_recovery = cfg!(all(test, target_os = "macos"))\n'
         '            && match std::env::var("NATIVE_V1_RECOVERY").ok().as_deref() {\n'
         '                Some("files") => purposes == [Purpose::Files],\n'
         '                Some("desktop") => purposes == [Purpose::Desktop],\n'
         '                _ => false,\n'
         '            };\n'
         '        if (self.enabled\n'
         '            && !purposes.is_empty()\n'
         '            && purposes.iter().all(|p| self.qualified_purposes.contains(p))\n'
         '            || fixture_recovery)\n'
         '            && service_support\n'
         '        {'),
    ],
    "src/transport_v1/host.rs": [
        ('        let purposes = if settings.allow_files {\n'
         '            &[Purpose::Desktop, Purpose::Files][..]\n'
         '        } else {\n'
         '            &[Purpose::Desktop][..]\n'
         '        };',
         '        let purposes = if cfg!(all(test, target_os = "macos"))\n'
         '            && std::env::var("NATIVE_V1_RECOVERY").ok().as_deref() == Some("files")\n'
         '            && settings.allow_files\n'
         '        {\n'
         '            &[Purpose::Files][..]\n'
         '        } else if settings.allow_files {\n'
         '            &[Purpose::Desktop, Purpose::Files][..]\n'
         '        } else {\n'
         '            &[Purpose::Desktop][..]\n'
         '        };'),
    ],
    "src/platform/transport_v1/macos_sources/mod.rs": [
        ('    ensure!(installed(), "Desktop authority requires an installed app");\n'
         '    let executable = std::env::current_exe()?;\n'
         '    ensure!(\n'
         '        executable == Path::new("/Applications/TcDesk.app/Contents/MacOS/TcDesk"),\n'
         '        "Unexpected installed Desktop executable"\n'
         '    );',
         '    let fixture_recovery = cfg!(all(test, target_os = "macos"))\n'
         '        && std::env::var_os("NATIVE_V1_RECOVERY").is_some();\n'
         '    ensure!(fixture_recovery || installed(), "Desktop authority requires an installed app");\n'
         '    let executable = std::env::current_exe()?;\n'
         '    ensure!(\n'
         '        fixture_recovery\n'
         '            || executable == Path::new("/Applications/TcDesk.app/Contents/MacOS/TcDesk"),\n'
         '        "Unexpected installed Desktop executable"\n'
         '    );'),
        ('        if part != "Applications" {',
         '        if part != "Applications" && !(fixture_recovery && part == "tmp") {'),
    ],
    "src/managed_policy/desktop_source.rs": [
        ('    ensure!(\n'
         '        installed(),\n'
         '        "Managed Desktop policy requires an installed app"\n'
         '    );',
         '    let fixture_recovery = cfg!(all(test, target_os = "macos"))\n'
         '        && std::env::var_os("NATIVE_V1_RECOVERY").is_some();\n'
         '    ensure!(\n'
         '        fixture_recovery || installed(),\n'
         '        "Managed Desktop policy requires an installed app"\n'
         '    );'),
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
    parser.add_argument("--bounded-files", action="store_true",
                        help="enable bounded file I/O for opt-in macOS fixture sessions")
    parser.add_argument("--recovery-files", action="store_true",
                        help="enable opt-in macOS Files recovery fixture eligibility and probes")
    args = parser.parse_args()
    overlay = args.overlay.resolve(strict=True)
    if overlay == SOURCE or overlay.is_relative_to(SOURCE):
        parser.error("supply a disposable overlay outside the source checkout")
    updates = []
    patches_by_file = PATCHES | IPC_PATCHES
    if args.bounded_files or args.recovery_files:
        patches_by_file |= BOUNDED_PATCHES
    if args.recovery_files:
        patches_by_file |= RECOVERY_FILES_PATCHES
    for rel, patches in patches_by_file.items():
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
        for needle, replacement in REPLACEMENTS.get(rel, ()):
            if altered.count(needle) != 1:
                raise ValueError(f"expected exactly one fixture guard for {rel}: {needle}")
            altered = altered.replace(needle, replacement)
        updates.append((path, altered.encode(), rel, original))
    for path, data, rel, original in updates:
        replace_file(path, data)
        print(f"{rel} {hashlib.sha256(original).hexdigest()} -> {hashlib.sha256(data).hexdigest()}")


if __name__ == "__main__":
    main()
