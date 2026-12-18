# Native Transport V1 loopback server

The fixture runs the pinned HBBS strict WSS and HBBr QUIC listeners in one foreground process. Each listener gets an OS-assigned IPv4 loopback port. The overlay adds fixture startup and event recording to the server source. The listeners handle registration proof, admission signing, Commit and relay forwarding.

## Build the fixture

Provide a RustDesk server checkout with its `libs/hbb_common` submodule initialized and the commits named in `strict_fixture.py` available locally. The prepare command exports those Git objects and applies `server.patch` in a new directory. The SQLite databases in this overlay are the tracked build schemas used by SQLx.

```sh
python3 /path/to/strict_fixture.py prepare \
  --server-source /path/to/rustdesk-server \
  --destination /private/tmp/rustdesk-native-v1-strict-server-overlay

cd /private/tmp/rustdesk-native-v1-strict-server-overlay
DATABASE_URL="sqlite://$PWD/db_v2.sqlite3" SCTGDESK_SKIP_WEB_BUILD=1 \
  CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 \
  cargo +1.100.1 build --locked --no-default-features --features transport-v1 \
  --example native_v1_strict_fixture
```

## Start a run

Write `enrollment.json` in a fresh mode `0700` directory. Use the exact RustDesk host ID and its Ed25519 public key in standard padded Base64.

```json
{"id":"815001234","public_key":"<32-byte Ed25519 public key in Base64>"}
```

```sh
python3 /path/to/strict_fixture.py run \
  --binary /path/to/target/debug/examples/native_v1_strict_fixture \
  --root /path/to/private-fixture-run
```

The runner can supply `NATIVE_V1_FIXTURE_ROOT` in place of `--root`. Allow at least 20 seconds for both listeners and the relay's production replay cutoff. `profile.json` appears atomically after that cutoff and contains `control_url`, `authority_id`, `key` and `ca_pem`. Use those public settings for both native endpoints. The ephemeral CA and issuer signing keys stay in memory. The listener key is stored in `server-material` inside the private run directory.

`server-events.jsonl` records one JSON object per event. After HBBS verifies the host proof and updates its registry, `registered` records the host ID, server service features and the host's signed peer features and purposes. The purpose numbers are Desktop (`0`) and Files (`1`). The `negotiated` event records the requested purpose, the viewer's offer and the selected peer features. A host can register both purposes with `0x21` while a session selects only Base (`0x01`) or Recovery (`0x11`).

Pairing records include `attempt_id` and `pairing_id` in lowercase hex. `commit` counts each received Commit in the viewer control handler, `invitation` counts each successful host queue insertion, `accepted` counts each successful Accepted reply, and `relay_pair` counts each fully attached pair entering forwarding. The runner can use `SIGTERM` to shut down the foreground process and then remove the run directory.

For the WSS loss run, the native driver creates `stop-control` inside the private run directory. The fixture cancels the strict HBBS listener and its accepted WSS tasks, then records `control_stopped` with the listener's loopback `address`. The driver probes that port while HBBr continues forwarding. The `restart-control` marker rebinds HBBS to the same address with the original TLS identity, issuer and host enrollment. The fixture records `control_restarted` before accepting connections. The next `registered` event comes from a new proof on the restarted listener.
