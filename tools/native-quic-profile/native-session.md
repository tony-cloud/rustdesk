# Native V1 loopback session

Run the macOS host and viewer under an ordinary logged-in user. The test uses the app's native Rust session threads, a separate viewer settings process, and the host's connection manager. Each process opens its own temporary home directory. The viewer and its settings process share one fixture IPC name. The host and its connection manager share another. The driver creates a new password, enrolled host device key and file for every run.

Use a disposable native profile checkout containing the candidate app, matching hbb_common adapter, patched manifests and locked graph. The checkout must include `src/transport_v1/integration_tests.rs` and its macOS test module export. The instrumenter checks its source inputs against the source checkout from which it runs. Restore those inputs from the same candidate before instrumenting the overlay a second time.

```sh
python3 /path/to/rustdesk/tools/native-quic-profile/instrument-native-session.py /path/to/overlay
cd /path/to/overlay
cargo +1.90.0 test --locked --lib --features transport-v1 --no-run \
    transport_v1::integration_tests::subprocess
```

Use the unit-test executable path printed by Cargo as `CLIENT_TEST`. Build `STRICT_SERVER` using the strict fixture instructions. Supply the same native library search paths used to build the client when invoking the driver. The server command runs in the temporary fixture directory, so give it absolute paths. [Strict listener build](server-fixture/README.md)

```sh
python3 "$SOURCE/tools/native-quic-profile/native_session.py" \
  --client "$CLIENT_TEST" --purpose files --evidence /private/tmp/v1-files-events \
  -- python3 "$SOURCE/tools/native-quic-profile/server-fixture/strict_fixture.py" \
     run --binary "$STRICT_SERVER"

python3 "$SOURCE/tools/native-quic-profile/native_session.py" \
  --client "$CLIENT_TEST" --purpose desktop --evidence /private/tmp/v1-desktop-events \
  -- python3 "$SOURCE/tools/native-quic-profile/server-fixture/strict_fixture.py" \
     run --binary "$STRICT_SERVER"
```

Each evidence directory must be new. It receives the public event transcripts and the result on success. The temporary run directory, credentials, payload and private IPC directories are removed at teardown. Each role runs in its own process group so children such as the macOS wake helper can be stopped with the fixture.

The isolated build records the actual Ready attempt, pairing and local socket at each endpoint. It records the host connection ID and local socket on allocation, each decoded LoginRequest and the authorization transition. The host starts through `start_server`. The instrumenter excludes its unrelated public STUN probe from this build. Classic rendezvous and API options point to reserved loopback ports, direct IP access is disabled, and the unpackaged test executable passes the host's uninstalled-app check. V1 uses the production registration, handshake, password, authorization and file-transfer paths.

Both runs check the reported encrypted, relayed QUIC route, one viewer round, one Commit and invitation, the matching relay pair, one host LoginRequest, and authorization in the connection manager. File mode downloads a fresh 524307-byte file and requires the completion callback and matching contents. The result reports the receiver SHA-256. Desktop mode also checks the enrolled fingerprint. Add `--require-frame` to the desktop command to require a nonempty decoded video frame. The observer reads frame dimensions and does not save screen pixels.
