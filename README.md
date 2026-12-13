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

Empty values count as unset. Logging: `RUST_LOG=qobuz_connect=debug`; colours
only on a terminal (or never, with `NO_COLOR`); `LOG_TIMESTAMPS=false` leaves out
the timestamp, for a runtime that adds its own.

To find a renderer's description URL: it is the `LOCATION` header of its SSDP
answer (for example with `gssdp-discover` or any UPnP browser).

## MikroTik App

The image `ghcr.io/kkerssem/qobuz-connect-rs` (arm64, about 5 MB) runs as an
App on a MikroTik router with RouterOS 7.26 or later and the container package.
[mikrotik/qobuz-connect.yaml](mikrotik/qobuz-connect.yaml) defines the app: one
speaker on one renderer. The CI workflow checks the code, then builds the image and pushes
`latest` and the short commit sha on every push to `main`.

The app gets its own VETH on your LAN bridge, with its own address. The Qobuz
app finds the speaker by mDNS, so that bridge must be the LAN the phone is on.
The speaker answers on port 8689 (page and discovery) and port 7120 (audio for
the renderer) of that address; no port forwarding is needed.

1. **Once:** RouterOS 7.26+, the container package, container mode on
   (`/system/device-mode/update container=yes` and the reset button), and
   external storage for the apps.
2. **Add the app,** from the raw GitHub URL
   (`https://raw.githubusercontent.com/kkerssem/qobuz-connect-rs/main/mikrotik/qobuz-connect.yaml`)
   or as an uploaded file:

   ```routeros
   /app/settings/set disk=usb1 lan-bridge=<your-bridge>
   /app/add yaml=[/file/get qobuz-connect.yaml contents]
   # only for a VLAN on a vlan-filtering bridge; leave out for the untagged LAN
   /app/set qobuz-connect network-pvid=<vlan-id>
   # plain HTTP on the app's own address, no RouterOS reverse proxy
   /app/set qobuz-connect use-https=no
   ```

3. **Set the renderer** in the app's environment setting:
   `qobuz-connect:QOBUZ_CONNECT_RENDERER=http://<renderer>/description.xml`,
   and the name with `qobuz-connect:QOBUZ_CONNECT_NAME=<name>`. The YAML can't
   be edited on the router. Without a renderer the speaker stops at startup and
   the log says what to set.
4. `/app/enable qobuz-connect`, give the app's VETH a static DHCP lease, open
   `http://<app address>:8689/` and log in to Qobuz. The login and the
   speaker's identity are kept in the app's `data` volume.

**More speakers:** one app per speaker. Copy the YAML, change `name:` (for
example `qobuz-connect-kitchen`), and add it the same way with its own
renderer and name. Each app has its own address and data, so the ports stay
the same.

**Updating:** the app's **Update** action pulls `latest` again. To pin a
version, use `ghcr.io/kkerssem/qobuz-connect-rs:<short sha>` as the image; each
workflow run lists its tags.

### Verified on an RB5009

- The app runs from [mikrotik/qobuz-connect.yaml](mikrotik/qobuz-connect.yaml)
  with the renderer and the name set in the app's environment
  (`qobuz-connect:QOBUZ_CONNECT_RENDERER=…`, `qobuz-connect:QOBUZ_CONNECT_NAME=…`),
  pulling the public image without a registry login.
- Resource use (RouterOS app stats): about 0.2 % CPU and 10.3 MiB of memory
  while playing, down to 0.1 % CPU and 3.2 MiB idle. For comparison, natively
  on an Apple Silicon Mac while playing a 24/48 track: 0.3–0.6 % of one core
  and 19 MB.

The rest of the setup follows the one verified for
[nibe-hub](https://github.com/kkerssem/nibe-hub) on the same router.

### Build the image locally

With [Apple Containers](https://github.com/apple/container) on an Apple Silicon
Mac (a native arm64 build):

```bash
container build --platform linux/arm64 -t qobuz-connect:latest .
container run --rm -e QOBUZ_CONNECT_RENDERER=http://<renderer>/description.xml qobuz-connect:latest
```

On a Mac the container has no host networking, so the Qobuz app won't find it
there; it is for checking the image.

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
