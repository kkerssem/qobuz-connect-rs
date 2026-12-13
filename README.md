# qobuz-connect-rs

A virtual **Qobuz Connect** speaker that plays on a UPnP/DLNA renderer. Pick it
in the Qobuz app like any Connect speaker; it fetches the stream from Qobuz and
hands it to the renderer (a first-generation KEF LSX, a Naim, a Sonos, …) over
plain HTTP, at the best quality the track has up to the limit you set. Nothing
is resampled.

It is a Rust port of [qobuz-proxy](https://github.com/leolobato/qobuz-proxy) by
leolobato (Python, MIT). The protocol knowledge comes from the Qobuz Connect
reverse engineering in [StreamCore32](https://github.com/tobiasguyer/StreamCore32)
by Tobias Guyer.

> **Status: first slice.** Login, discovery, one speaker, play/pause/seek/
> volume/next track on one configured renderer. See
> [docs/design.md](docs/design.md) for what is ported, what is not, and the
> open questions, and [docs/live-test.md](docs/live-test.md) for the hardware test.

## Read this first

- **Unofficial.** Qobuz Connect has no public specification. This speaks a
  reverse-engineered protocol and uses the Qobuz desktop app's API credentials,
  as qobuz-proxy does. Qobuz can change or block it at any time.
- **Qobuz terms.** You need your own paid Qobuz subscription. Use this only for
  your own listening on your own network, within the
  [Qobuz terms of use](https://www.qobuz.com/legal/terms). It does not download,
  store or share music; it relays the stream to your renderer while it plays.
- Not affiliated with or endorsed by Qobuz.

## Run

Requires Rust (stable). It must run on the same LAN as the phone and the
renderer **with host networking**: the app finds it by mDNS. On macOS run it
natively (containers there have no host networking).

```bash
cargo run --release -- \
  --renderer http://192.168.10.211:8080/description.xml \
  --name "Office"
```

Then:

1. Open `http://<this machine>:8689/` and click **Log in to Qobuz**. You sign in
   on qobuz.com; the token is saved in `data/credentials.json`.
2. In the Qobuz app, open the speaker picker and choose **Office**.
3. Play something.

| Option | Env | Default | |
|---|---|---|---|
| `--renderer` | `QOBUZ_CONNECT_RENDERER` | — | Renderer description URL |
| `--name` | `QOBUZ_CONNECT_NAME` | `Qobuz Connect` | Name in the app |
| `--max-quality` | `QOBUZ_CONNECT_MAX_QUALITY` | `27` | 5 MP3, 6 CD, 7 ≤ 24/96, 27 ≤ 24/192 |
| `--device-type` | | `speaker` | App icon: speaker, streamer, tv, soundbar, computer, headphones |
| `--http-port` | `QOBUZ_CONNECT_HTTP_PORT` | `8689` | Web page + discovery |
| `--relay-port` | `QOBUZ_CONNECT_RELAY_PORT` | `7120` | Audio relay for the renderer |
| `--advertise-ip` | `QOBUZ_CONNECT_ADVERTISE_IP` | route to renderer | LAN address to announce |
| `--data-dir` | `QOBUZ_CONNECT_DATA_DIR` | `data` | `credentials.json`, `device.json` |
| `--fixed-volume` | | off | Hide the volume control in the app |

Logging: `RUST_LOG=qobuz_connect=debug`.

To find a renderer's description URL: it is the `LOCATION` header of its SSDP
answer (for example with `gssdp-discover` or any UPnP browser).

## Develop

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all
```

`crates/qconnect-proto` holds the `.proto` files (from qobuz-proxy) and
compiles them with `protox`, so no `protoc` is needed.
`crates/qobuz-connect` is the daemon. Agent notes: [AGENTS.md](AGENTS.md).

## Credits

- [qobuz-proxy](https://github.com/leolobato/qobuz-proxy) © 2026 leolobato, MIT —
  the design, protocol handling and DLNA behaviour this ports.
- [StreamCore32](https://github.com/tobiasguyer/StreamCore32) by Tobias Guyer —
  the Qobuz Connect reverse engineering and `.proto` definitions.
- Device type names as documented by
  [qobuz-connect](https://github.com/ciaens/qobuz-connect) and
  [qonductor](https://github.com/nickblt/qonductor), via qobuz-proxy.

## License

MIT, see [LICENSE](LICENSE) (keeps the qobuz-proxy copyright notice).
