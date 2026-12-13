# Agent guide (qobuz-connect-rs)

Virtual Qobuz Connect speaker → UPnP/DLNA renderer. Port of
[qobuz-proxy](https://github.com/leolobato/qobuz-proxy). Design, mapping to the
Python and open questions: [docs/design.md](docs/design.md).

## Build and test

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all --check
```

## Layout

| Path | Role |
|---|---|
| `crates/qconnect-proto` | `.proto` files + `protox`/`prost` build |
| `crates/qobuz-connect/src/main.rs` | CLI, wiring, servers |
| `src/connect/codec.rs` | Frame format, message builders |
| `src/connect/discovery.rs` | mDNS + `/streamcore/*` |
| `src/connect/session.rs` | Websocket task (owns the socket, encodes on send) |
| `src/player.rs` | `SET_STATE` → renderer (`decide` is pure and tested), polling, state reports |
| `src/qobuz.rs` | OAuth, signed API calls, `getFileUrl` |
| `src/upnp.rs` | Description, SOAP, DIDL-Lite |
| `src/relay.rs` | HTTPS → HTTP audio relay |
| `src/web.rs`, `src/web.html` | Status page (`/api/status`), Qobuz login |
| `src/status.rs` | Snapshot the player publishes for the page |
| `Dockerfile` | arm64 image → `ghcr.io/kkerssem/qobuz-connect-rs`, built by `.github/workflows/ci.yml` after the checks |
| `mikrotik/qobuz-connect.yaml` | RouterOS App (one app per speaker) |

## Rules

- `tracing` only, fields first, lowercase message: `warn!(error = %e, "seek failed")`.
- Never type or store the user's Qobuz password; login is OAuth on qobuz.com.
- Do not commit `data/`, `credentials.json`, `device.json`.
- Live tests need the Qobuz app on a phone and a renderer on the LAN. On macOS
  the user runs the binary from their own terminal (the app finds it by mDNS;
  running it from the agent's sandboxed shell is untested).
- The agent's shell does reach LAN hosts over plain HTTP: use it while
  debugging to ask the renderer directly (SOAP `GetTransportInfo`,
  `GetMediaInfo`, `GetMute`, `GetVolume` on its control URLs) or to fetch from
  the relay (`curl -r 0-15 http://<us>:7120/audio/<key>.flac`). Read-only
  queries only: do not send Play, Stop or Seek to a speaker someone is
  listening to.
