# Live test (first slice)

Needs: this Mac on the LAN, the Qobuz app on a phone on the same network, a
renderer (here the KEF LSX at `192.168.10.211`). Stop qobuz-proxy first (same
ports 8689/7120, and two Connect speakers would confuse the test).

Run from a terminal with macOS local-network access:

```bash
cd ~/Local/qobuz-connect-rs
cargo build --release
RUST_LOG=info,qobuz_connect=debug ./target/release/qobuz-connect \
  --renderer http://192.168.10.211:8080/description.xml --name "LSX Rust"
```

| # | Step | Expect in the log / on the device |
|---|---|---|
| 1 | Start | `renderer found`, `mdns service registered`, `qobuz-connect ready page=http://…:8689/` |
| 2 | Open the page, **Log in to Qobuz**, sign in on qobuz.com | Back on the page: "Logged in to Qobuz as …"; `qobuz login saved` |
| 3 | Qobuz app → speaker picker | **LSX Rust** listed |
| 4 | Pick it | `qobuz app selected this speaker`, `qconnect joined session is_active=true`, `renderer set active active=true` |
| 5 | Play a CD-quality album track | `playing … format_id=6`, `relay upstream answered`; audio on the LSX; app shows progress |
| 6 | Pause / resume / seek in the app | LSX follows; app bar stays in sync |
| 7 | Volume slider | LSX volume changes |
| 8 | Let a track end | Next album track starts (`track ended`, then `playing`) |
| 9 | Play a 24/96 and a 24/192 track | `format_id=7` / `27`, rates 96000 / 192000; note any `relay stream closed` with few bytes (the 192k drop seen with the Python) |
| 10 | Pick another speaker in the app | `renderer set active active=false`, LSX stops |

If a step fails, keep the log around the failure (debug level). Things to
look for: `qconnect server error raw=…` (pins open question 2), the websocket
closing right after the join (msgId / join fields), `track/getFileUrl` HTTP
errors (signature or session).
