import plistlib
import platform
import shutil
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
MACOS_SOURCE = (REPOSITORY_ROOT / "src/platform/macos.rs").read_text(
    encoding="utf-8"
)
DAEMON_SCRIPT = (
    REPOSITORY_ROOT / "src/platform/privileges_scripts/update.scpt"
).read_text(encoding="utf-8")
MANUAL_SCRIPT = MACOS_SOURCE.split(
    'const PRIVILEGED_UPDATE_BODY: &str = r#"', 1
)[1].split('"#;', 1)[0]
MANAGED_UNINSTALL_SCRIPT = (
    REPOSITORY_ROOT / "src/platform/privileges_scripts/uninstall_managed.scpt"
).read_text(encoding="utf-8")


def write_bundle_id(app, bundle_id):
    if bundle_id is None:
        return
    info = app / "Contents/Info.plist"
    info.parent.mkdir(parents=True)
    info.write_bytes(plistlib.dumps({"CFBundleIdentifier": bundle_id}))


class MacosUpdateScriptTests(unittest.TestCase):
    @unittest.skipUnless(sys.platform == "darwin", "requires macOS AppleScript")
    def test_clicked_update_requires_the_offered_bundle_and_architecture(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            installed = root / "installed.app"
            candidate = root / "candidate.app"
            for app, version in ((installed, "1.5.12"), (candidate, "1.5.13")):
                (app / "Contents/MacOS").mkdir(parents=True)
                (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
                    "CFBundleIdentifier": "org.tonycloud.tcdesk",
                    "CFBundleExecutable": "TcDesk",
                    "CFBundleShortVersionString": version,
                }))
            for binary in ("TcDesk", "service"):
                shutil.copy("/usr/bin/true", candidate / "Contents/MacOS" / binary)
            script = DAEMON_SCRIPT.split("  set sh to", 1)[0]
            script = script.replace("/Applications/TcDesk.app", str(installed))
            script += "  return verify_version & verify_binaries\nend run\n"
            for version, arch, accepted in (
                ("1.5.13", platform.machine(), True),
                ("1.5.14", platform.machine(), False),
                ("1.5.13", "ppc", False),
            ):
                with self.subTest(version=version, arch=arch):
                    checks = subprocess.check_output([
                        "osascript", "-e", script, "test", "0", "", "0" * 64,
                        "1.5.12", version, arch, "501",
                    ], text=True, timeout=10)
                    result = subprocess.run([
                        "/bin/sh", "-c", 'set -e; verified_app="$1"; '
                        'candidate_bundle_id=org.tonycloud.tcdesk; ' + checks,
                        "update-test", str(candidate),
                    ], text=True, capture_output=True, timeout=10)
                    self.assertEqual(result.returncode == 0, accepted, result.stderr)

    @unittest.skipUnless(sys.platform == "darwin", "requires macOS AppleScript")
    def test_managed_uninstall_targets_tcdesk_jobs_in_each_login_domain(self):
        script = MANAGED_UNINSTALL_SCRIPT.replace(
            'do shell script sh with prompt "Remove the TcDesk service" with administrator privileges',
            "return sh",
        )
        command = subprocess.check_output(
            ["osascript", "-e", script, "501", "502"], text=True, timeout=10
        )
        command = command.replace("/bin/launchctl", "fake_launchctl").replace(
            "/bin/rm", "fake_rm"
        )
        mocks = """
fake_launchctl() {
    if [ "$1 $2" = "print user/0" ]; then
        echo '  asid = 123'
    elif [ "$1" = bootout ]; then
        printf '%s\n' "$2"
    fi
}
fake_rm() { printf '%s\n' "$@"; }
"""
        jobs = subprocess.check_output(
            ["/bin/sh", "-c", mocks + command], text=True, timeout=10
        ).splitlines()
        self.assertEqual(jobs, [
            "system/org.tonycloud.TcDesk_service",
            "gui/501/org.tonycloud.TcDesk_server",
            "user/501/org.tonycloud.TcDesk_server",
            "gui/502/org.tonycloud.TcDesk_server",
            "user/502/org.tonycloud.TcDesk_server",
            "system/org.tonycloud.TcDesk_server",
            "user/0/org.tonycloud.TcDesk_server",
            "login/123/org.tonycloud.TcDesk_server",
            "-f",
            "/Library/LaunchDaemons/org.tonycloud.TcDesk_service.plist",
            "/Library/LaunchAgents/org.tonycloud.TcDesk_server.plist",
        ])

    @unittest.skipUnless(sys.platform == "darwin", "requires macOS AppleScript")
    def test_daemon_update_rejects_stale_ipc_sockets(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as directory:
            for check in ("check_service", "check_agent"):
                with self.subTest(check=check), socket.socket(
                    socket.AF_UNIX, socket.SOCK_STREAM
                ) as listener:
                    path = str(Path(directory) / check)
                    listener.bind(path)
                    listener.listen(1)
                    script = DAEMON_SCRIPT.split("  set sh to", 1)[0]
                    script += f"  return {check}\nend run\n"
                    script = script.replace("/tmp/TcDesk-service/ipc_service", path)
                    script = script.replace("/tmp/TcDesk-$uid/ipc", path)
                    command = subprocess.check_output(
                        ["osascript", "-e", script, "test", "0", "", ""],
                        text=True,
                        timeout=10,
                    )
                    command = "launchctl() { echo 'state = running'; }; " + command
                    args = ["/bin/sh", "-c", command]
                    self.assertEqual(subprocess.call(args, timeout=10), 0)
                    listener.setblocking(False)
                    with self.assertRaises(BlockingIOError):
                        connection, _ = listener.accept()
                        connection.close()
                    listener.close()
                    self.assertNotEqual(subprocess.call(args, timeout=10), 0)

    @unittest.skipUnless(sys.platform == "darwin", "requires macOS AppleScript")
    def test_manual_update_requires_matching_bundle_identity(self):
        validation = next(
            line for line in MANUAL_SCRIPT.splitlines()
            if "set validate_verified_app" in line
        )
        script = "\n".join([
            "on run {app_bundle, expected_bundle_id}",
            "set app_bundle_q to quoted form of app_bundle",
            'set installed_info_q to quoted form of (app_bundle & "/Contents/Info.plist")',
            "set expected_bundle_id_q to quoted form of expected_bundle_id",
            validation,
            "return validate_verified_app",
            "end run",
        ])
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        bundle_id = "org.tonycloud.tcdesk"
        cases = (
            ("new", None, bundle_id, 0),
            ("installed", bundle_id, bundle_id, 0),
            ("wrong_candidate", None, "com.carriez.rustdesk", 1),
            ("wrong_destination", "com.carriez.rustdesk", bundle_id, 1),
        )
        for name, installed_id, candidate_id, exit_code in cases:
            with self.subTest(case=name):
                installed = root / name / "installed.app"
                candidate = root / name / "candidate.app"
                write_bundle_id(installed, installed_id)
                write_bundle_id(candidate, candidate_id)
                command = subprocess.check_output(
                    ["osascript", "-e", script, str(installed), bundle_id],
                    text=True, timeout=10,
                )
                result = subprocess.run(
                    ["/bin/sh", "-c", 'set -e; verified_app="$1"; ' + command,
                     "update-test", str(candidate)],
                    text=True, capture_output=True, timeout=10,
                )
                self.assertEqual(result.returncode, exit_code, result.stderr)


if __name__ == "__main__":
    unittest.main()
