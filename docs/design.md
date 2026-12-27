# Design: qobuz-connect-rs

A virtual Qobuz Connect speaker that plays on UPnP/DLNA renderers. This is a Rust
port of [qobuz-proxy](https://github.com/leolobato/qobuz-proxy) (Python, MIT,
© 2026 leolobato), which builds on the Qobuz Connect reverse-engineering in
[StreamCore32](https://github.com/tobiasguyer/StreamCore32) by Tobias Guyer.

The reference was read at qobuz-proxy commit `1a4e0905` (2026-12-11, v1.7.x).
File references below (`connect/ws_manager.py`, …) are paths in that repository
under `qobuz_proxy/`.

## Scope

A standalone product: its own web page and config, no Loxone protocol and no
dependency on loxone-audioserver or any other project. Other software can
interoperate only through standard UPnP (the DIDL-Lite metadata the renderer
receives and echoes in `GetPositionInfo`).

## What the Python version proved on our hardware

Tested natively on macOS against a first-generation KEF LSX (renderer at
`http://192.168.10.211:8080/description.xml`, AVTransport at `/AVTransport/ctrl`):

- It shows up in the Qobuz app as a Connect speaker and plays CD, 24/96 and
  24/192 FLAC.
- It asks for the stream with `format_id` = the maximum quality (5 MP3, 6 CD,
  7 = 24/96, 27 = 24/192); Qobuz sends the best version up to that. Nothing is
  resampled.
- The renderer gets the stream as plain HTTP from the relay (the LSX cannot
  play HTTPS), with DIDL-Lite title, artist, album, `upnp:albumArtURI` and
  duration. The LSX echoes those in `GetPositionInfo`.
- The first 24/192 start dropped twice before it played; 24/96 started cleanly.
- About 2–3% CPU and 50–60 MB RSS. A Rust build should be well under that.
- It must run with host networking (mDNS); on macOS that means natively, not in
  an Apple container.

## How it works

```
 Qobuz app ──mDNS _qobuz-connect._tcp──▶ us (HTTP :8689 /streamcore/*)
 Qobuz app ──POST connect-to-qconnect (session id, WS JWT + endpoint)──▶ us
 us ──WSS──▶ Qobuz Connect cloud ◀── Qobuz app (controller)
 cloud ──SET_ACTIVE / SET_STATE(track id, position, play/pause) ──▶ us
 us ──track/getFileUrl(format_id) ──▶ Qobuz REST API  (user token from OAuth)
 us ──SetAVTransportURI(relay URL + DIDL) / Play ──▶ renderer
 renderer ──GET http://us:7120/audio/<id>.flac ──▶ relay ──HTTPS──▶ Qobuz CDN
 us ──STATE_UPDATED (5 s heartbeat + on change), VOLUME_CHANGED ──▶ cloud ──▶ app
```

The app never sends audio. It hands us a session; the cloud tells us which
track to play; we fetch the stream URL ourselves with the logged-in user's token.

## Mapping to Rust

| Part (Python) | What it does | Rust module / crates |
|---|---|---|
| `connect/discovery.py` (mDNS) | Registers `<name>._qobuz-connect._tcp.local.` on the HTTP port with TXT `path=/streamcore`, `type=SPEAKER`, `sdk_version` (a Qobuz SDK version, not ours: the macOS app ignores speakers below 0.9.5), `Name`, `device_uuid`. Binds only to the LAN interface. | `connect::discovery` — `mdns-sd` `ServiceDaemon` + `ServiceInfo`; local IP picked by the route to the renderer (UDP `connect` trick). |
| `connect/discovery.py` (HTTP) | `GET /streamcore/get-display-info` (type, friendly_name, model/brand, serial = device uuid, `max_audio_quality` = MP3/LOSSLESS/HIRES_L1/HIRES_L3); `GET /streamcore/get-connect-info` (`current_session_id`, `app_id`); `POST /streamcore/connect-to-qconnect` (`session_id`, `jwt_qconnect{jwt,exp,endpoint}`, `jwt_api{jwt,exp}`). | `connect::discovery` — `axum` routes on the shared web server (:8689). |
| `connect/protocol.py` | Frame = `[type u8][varint len][protobuf]`. Envelope types: 1 AUTHENTICATE, 2 SUBSCRIBE, 6 PAYLOAD, 9 ERROR, 10 DISCONNECT. PAYLOAD carries a `QConnectBatch` of `QConnectMessage`s. Envelope `msgId` must rise with small gaps (else error 1003); batch `messagesId` is a separate counter. | `connect::codec` — hand-written frame/varint, messages from `qconnect-proto` (`prost`, compiled by `protox` so no `protoc`). |
| `protos/*.proto` | proto2 schema from StreamCore32. | `crates/qconnect-proto` (copied verbatim). |
| `connect/ws_manager.py` | Connects with `Origin: https://play.qobuz.com`, subprotocol `qws` (the server does not echo it; the Rust port omits it, since tungstenite rejects a handshake without the echo), ping 10 s. Sends AUTHENTICATE(jwt) → SUBSCRIBE(session uuid) → JOIN_SESSION (DeviceInfo, capabilities, `isActive`, reason 1 = app selection / 2 = reconnect). Tracks `SET_ACTIVE` ownership; only an active renderer reports state. Reconnects with backoff; re-mints the WS token (`qws/createToken`) when it nears expiry, but only after 60 s of quiet. | `connect::session` — `tokio-tungstenite` (rustls + webpki roots); one task owns the socket, an `mpsc` carries outgoing messages, so send order = msgId order by construction. |
| `auth/oauth.py`, `auth/credentials.py` | OAuth: redirect to `https://www.qobuz.com/signin/oauth?ext_app_id=…&redirect_url=…/auth/callback`, then `oauth/callback?code=…&private_key=…` → `{token, user_id}`, validated with `user/login`. Token cached in `credentials.json`. | `qobuz::oauth` + `web` (`axum`), `reqwest`, `serde_json`; cache in the data dir. |
| `auth/api_client.py` | MD5-signed requests: `session/start` (profile `qbz-1`) → `X-Session-Id`; `track/getFileUrl` (`format_id`, `intent=stream`) → `url`, `format_id`, `bit_depth`, `sampling_rate`, `mime_type`, `blob`; `track/get` for metadata; `qws/createToken|refreshToken`; `track/reportStreamingStart` / `reportStreamingEndJson`. | `qobuz::api` — `reqwest`, `md-5`. |
| `playback/command_handler.py`, `player.py` | `SET_STATE` (41): queue version, current item (track id, queue item id, context), next item, position, playing state 1 stop / 2 play / 3 pause; all-ones ids mean "none". Apply load → seek → play/pause as one unit, newest wins. At track end play the stored `nextQueueItem`. `SET_ACTIVE false` stops audio. | `player` — one task with a command channel (newest-wins is natural: commands are applied in order, a load in progress is cancelled by the next one). |
| `playback/state_reporter.py` | `STATE_UPDATED` (23): playing/buffer state, position `{timestamp, value}`, duration, current queue item id, queue version echoed from `SET_STATE`. Every 5 s while playing and on every change. LOADING goes out as PLAYING + BUFFERING. | `player::report`. |
| `playback/volume_handler.py` | `SET_VOLUME` (42) absolute or delta → renderer; report `VOLUME_CHANGED` (25), also when a controller attaches. | `player` + `upnp` RenderingControl. |
| `playback/queue*.py` | Full queue mirror (for controller messages 90–105). Renderer-only connections get track info via `SET_STATE`, so the queue is mostly bookkeeping. | Not needed for the slice; later only if loop/shuffle/autoplay need it. |
| `playback/play_reporter.py` | Streaming start/end reports (listening history, Last.fm). | `qobuz::reports` — later. |
| `backends/dlna/discovery.py` | SSDP `M-SEARCH` for `MediaRenderer:1`. | `upnp::ssdp` — later (slice uses a configured description URL). Small UDP code on `tokio`. |
| `backends/dlna/client.py` | SOAP (single-line envelope, `SOAPAction: "urn…#Action"`), retries, AVTransport `SetAVTransportURI`/`Play`/`Pause`/`Stop`/`Seek REL_TIME`/`GetTransportInfo`/`GetPositionInfo`/`SetNextAVTransportURI`, RenderingControl `Get/SetVolume`, ConnectionManager `GetProtocolInfo`. | `upnp::soap`, `upnp::device` — `reqwest` + `roxmltree`. |
| `backends/dlna/capabilities.py` | Parse `GetProtocolInfo` Sink; pick the matching `res@protocolInfo`; derive max quality (Sonos override 48k/16). | `upnp::caps` — later; slice uses `http-get:*:audio/flac:DLNA.ORG_OP=01`. |
| `backends/dlna/backend.py` (`_build_didl`) | DIDL-Lite item: title, creator/artist, album, class musicTrack, `albumArtURI`, `res` with protocolInfo, `duration`, `sampleFrequency`, `bitsPerSample`. | `upnp::didl`. |
| `backends/dlna/proxy_server.py` | HTTP relay on :7120, `/audio/{id}.flac`: forwards `Range`, answers `HEAD` from upstream headers, reconnects mid-stream with a `Range` resume, refreshes an expired Qobuz URL. | `relay` — `axum` + `reqwest` streaming body. |
| `webui/` | Status page, login, speaker editor. | `web` — one minimal page (status + "Log in to Qobuz"); no speaker editor yet. |
| `backends/local/` | PortAudio output. | Out of scope. |
| `sonos_topology.py`, Sonos queue | Sonos specifics. | Out of scope until someone has a Sonos. |

### Process layout

One binary, one tokio runtime:

- `web` server (:8689): login page, OAuth callback, `/streamcore/*`.
- `relay` server (:7120): audio to renderers.
- `mdns-sd` daemon thread.
- Per speaker: a `connect::session` task (websocket) and a `player` task
  (renderer polling + state), talking through `mpsc` channels. The slice runs
  one speaker; the config is already a list so more speakers are a loop.

### Design choices that differ from the Python

- **Single owner per resource instead of locks + generation counters.** The
  Python guards every await with a generation number because handlers run as
  independent tasks. Here the session task owns the socket and the player task
  owns the renderer; commands arrive in wire order over a channel.
- **Proto compile with `protox`**, so CI and contributors need no `protoc`.
- **Renderer chosen by description URL** in the slice (`--renderer
  http://ip:port/description.xml`); SSDP comes later.

## First vertical slice (this repo, now)

1. Log in: `http://<host>:8689/` → Qobuz OAuth → token cached in the data dir.
2. Announce one speaker over mDNS, answer `/streamcore/*`.
3. Accept the app's connect request, open the websocket, join the session.
4. On `SET_STATE` with a track: `getFileUrl` (max quality), `track/get`
   metadata, register in the relay, `SetAVTransportURI` with DIDL + `Play`.
5. Pause/resume/stop, seek on load, volume, track end → next item.
6. Report state (5 s heartbeat + on change) and volume.

Not in the slice: SSDP discovery, protocol-info capability detection, gapless
(`SetNextAVTransportURI`), mid-stream relay resume, URL refresh, streaming
reports, WS token self-refresh, loop/shuffle/autoplay, multi-speaker web editor.

## Open questions

1. **Envelope msgId across reconnects.** The Python keeps one codec per speaker,
   so msgIds keep rising across reconnects. We copy that. Does a fresh
   connection accept starting at 1? (Would simplify the session task.)
2. **ERROR frame schema.** The Python decodes type 9 with an envelope `Error`
   message that is not in the shipped `.proto` files. We log the raw bytes for
   now; capture one to pin the schema.
3. **The 24/192 start drops on the LSX.** Is it the relay (first bytes slow,
   renderer times out), the LSX's buffer, or the CDN? Needs relay timing logs
   (time to first byte, bytes sent before close) and the mid-stream `Range`
   resume. Consider defaulting the LSX to 24/96 if it persists.
4. **Hard-coded Qobuz app id / secret / private key.** The Python uses the
   desktop app's OAuth credentials. That is an unofficial use of Qobuz's API;
   we keep them in one module so they are easy to replace, and say so in the
   README.
5. **WS token lifetime (~60 min).** Self-minting via `qws/createToken`
   (form `jwt=jwt_qws`; an older implementation also sent
   `user_auth_token_needed=true` and `strong_auth_needed=true`) takes the
   `X-App-Id` and `X-User-Auth-Token` headers; qobuz-proxy also sends
   `X-Session-Id` from `session/start`. Without it the speaker drops out of the
   app after an hour of idle until the app reselects it. Second slice.
6. **Volume on fixed-volume renderers** (`volumeRemoteControl` 1 vs 2). The LSX
   supports RenderingControl; confirm range 0–100 maps 1:1.
7. **Optional fields in `connect-to-qconnect`.** An older controller-side
   implementation sent `jwt_qconnect` and `jwt_api` with or without
   `endpoint`, and sometimes `become_active: true`. We require
   `jwt_qconnect.endpoint` (as qobuz-proxy does) and ignore `become_active`.
   If the app ever omits the endpoint, fall back to the last known one, or
   mint one with `qws/createToken`.
8. **Context UUID and queue version semantics** beyond echoing what `SET_STATE`
   sent — only matter once we report plays and handle autoplay.
