# Native V1 loopback session

Run the macOS host and viewer under an ordinary logged-in user. The test uses the app's native Rust session threads, a separate viewer settings process, and the host's connection manager. Each process opens its own temporary home directory. The viewer and its settings process share one fixture IPC name. The host and its connection manager share another. The driver creates a new password, enrolled host device key and file for every run.

Use a disposable native profile checkout containing the candidate app, matching hbb_common adapter, patched manifests and locked graph. The checkout must include `src/transport_v1/integration_tests.rs` and its macOS test module export. The instrumenter checks its source inputs against the source checkout from which it runs. Restore those inputs from the same candidate before instrumenting the overlay a second time.

```sh
python3 /path/to/rustdesk/tools/native-quic-profile/instrument-native-session.py /path/to/overlay
cd /path/to/overlay
cargo +1.90.0 test --locked -p rustdesk --lib --features flutter,transport-v1 --no-run \
    transport_v1::integration_tests::subprocess
```

Use the unit-test executable path printed by Cargo as `CLIENT_TEST`. Build `STRICT_SERVER` using the strict fixture instructions. Supply the same native library search paths used to build the client when invoking the driver. The server command runs in the temporary fixture directory, so give it absolute paths. [Strict listener build](server-fixture/README.md)

```sh
python3 "$SOURCE/tools/native-quic-profile/native_session.py" \
  --client "$CLIENT_TEST" --purpose files --evidence /private/tmp/v1-files-events \
  -- python3 "$SOURCE/tools/native-quic-profile/server-fixture/strict_fixture.py" \
     run --binary "$STRICT_SERVER"

python3 "$SOURCE/tools/native-quic-profile/native_session.py" \
  --client "$CLIENT_TEST" --purpose files --control-loss \
  --evidence /private/tmp/v1-control-loss-events \
  -- python3 "$SOURCE/tools/native-quic-profile/server-fixture/strict_fixture.py" \
     run --binary "$STRICT_SERVER"

python3 "$SOURCE/tools/native-quic-profile/native_session.py" \
  --client "$CLIENT_TEST" --purpose desktop --evidence /private/tmp/v1-desktop-events \
  -- python3 "$SOURCE/tools/native-quic-profile/server-fixture/strict_fixture.py" \
     run --binary "$STRICT_SERVER"
```

Each evidence directory must be new. It receives the public event transcripts and the result on success. The temporary run directory, credentials, payload and private IPC directories are removed at teardown. Each role runs in its own process group so children such as the macOS wake helper can be stopped with the fixture.

## Bounded Files and UDP recovery

Use a fresh overlay for each instrumenter mode. For the Base writer test, add `--bounded-files` to the instrumenter command, build as above and run the driver with `--purpose files --bounded-files`. That overlay forces bounded I/O for the two test sessions while host and viewer negotiate Base (`0x01`).

For recovery, add `--recovery-files` to the instrumenter command and rebuild. Use a private copy of the test executable under `/private/tmp` with no hard links or group-writable parent directories below `/private/tmp`. Run the driver with both flags shown here.

```sh
python3 "$SOURCE/tools/native-quic-profile/native_session.py" \
  --client "$CLIENT_TEST" --purpose files --bounded-files --recovery-udp-loss \
  --evidence /private/tmp/v1-files-udp-loss-events \
  -- python3 "$SOURCE/tools/native-quic-profile/server-fixture/strict_fixture.py" \
     run --binary "$STRICT_SERVER"
```

The driver sets `TCDESK_QUIC_RECOVERY=files` only for the host and viewer. The test overlay substitutes the disposable executable for the installed app identity, including in the settings process that owns the viewer's authority watches. The production offer, registration, file writer selection, policy verification and console checks stay in place. This run cannot qualify a signed installation under `/Applications`.

Both cases require HBBS service features `0x0f`, a proven host registration for Desktop and Files (`0x21`), and a Files viewer offer and negotiated profile of `0x11` on the committed pair. The driver drops traffic in both directions on the host's UDP leg, restores it after a missed proof window and compares the downloaded and uploaded files byte for byte. One case closes normally and the other revokes file permission through the connection manager. Desktop remains on Base in production.

## Session checks

The isolated build records the actual Ready attempt, pairing and local socket at each endpoint. It records the host connection ID and local socket on allocation, each decoded LoginRequest and the authorization transition. The host starts through `start_server`. The instrumenter excludes its unrelated public STUN probe from this build. Classic rendezvous and API options point to reserved loopback ports, direct IP access is disabled, and the unpackaged test executable passes the host's uninstalled-app check. V1 uses the production registration, handshake, password, authorization and file-transfer paths.

All runs check the reported encrypted, relayed QUIC route, one viewer round, one Commit and invitation, the matching relay pair, one host LoginRequest, and authorization in the connection manager. The original login baseline reported the viewer round captured at startup. The current fixture checks the session's live round before requesting the download and again after the viewer thread exits. It also checks that the session's reconnect count is zero. File mode downloads a fresh 524307-byte file and requires the completion callback and matching contents. The result reports the receiver SHA-256. Desktop mode also checks the enrolled fingerprint. Add `--require-frame` to the desktop command to require a nonempty decoded video frame. The observer reads frame dimensions and does not save screen pixels.

`--control-loss` waits for the file session to authenticate and for the connection manager to authorize it. It cancels strict HBBS and checks for TCP connection refusal on its WSS port twice, at least two seconds apart. HBBr stays live. The driver restarts HBBS at the same address and waits for a second proof from the enrolled host before requesting the file on the original session. The verdict requires the initial Ready and pairing IDs, host connection, viewer round, and a single Commit, LoginRequest and authorization across the run. It also requires that the viewer display no message and that the received bytes match. The result includes the listener address and the time between the two refusal checks. This run exercises WSS control loss. UDP interruption and recovery require a separate test.

On 2026-12-03, the macOS arm64 fixture observed refusals 2.052 seconds apart at `127.0.0.1:49925`. HBBS restarted there and host `815001234` registered again. Viewer round 1 and host connection 642 kept their original QUIC pair, with zero reconnects and no viewer message. Job 37 downloaded 524,307 matching bytes with SHA-256 `9d88503348bea6b1254766ed01d1b747358f7412b623a6daf528e5be876b69da`. The result and event transcripts are in `/private/tmp/native-v1-control-loss-evidence-20261203-e2e02`.
