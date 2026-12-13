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
| `src/web.rs` | Login page |

## Rules

- `tracing` only, fields first, lowercase message: `warn!(error = %e, "seek failed")`.
- Never type or store the user's Qobuz password; login is OAuth on qobuz.com.
- Do not commit `data/`, `credentials.json`, `device.json`.
- Live tests need the Qobuz app on a phone and a renderer on the LAN. On macOS
  run the binary from a terminal that has local-network access (the agent's
  sandboxed shell does not).
