# Agent guide (loxone-audioserver)

Software Loxone Audioserver for LAN speakers: per-speaker control (KEF W2 / Naim Mu-so 2nd gen) and Cast radio. Human setup: [README.md](README.md). Architecture: [docs/architecture.md](docs/architecture.md). Doc index: [docs/README.md](docs/README.md).

## Build and test (required)

Test protocol changes with:

```bash
cargo test
```

Other common commands:

```bash
cargo build
cargo run -- --serial YOUR_SERIAL
just test      # cargo test
just check     # fmt + clippy -D warnings
just audit     # cargo audit (also in CI)
```

CI (`.github/workflows/ci.yml`) runs `fmt`, instrumented tests/coverage gates, and `cargo audit` on push/PR; `clippy -D warnings` on PRs only.

## Module map

| Area | Path | Role |
|------|------|------|
| Entry / daemon | [`src/main.rs`](src/main.rs) | Flat-args daemon: discovery, miniserver, remote, coordinator |
| Coordinator hub | [`src/coordinator/`](src/coordinator/) | `IoCommand` / `IoEvent` loop, browse, config, transport dispatch |
| Zone authority | [`src/zone_registry.rs`](src/zone_registry.rs) | Sync per-zone state, invariants, dedup |
| Zone publish | [`src/zone_publish.rs`](src/zone_publish.rs) | Commit registry + fan-out `IoEvent::State` (`audio_event`) |
| Zone presentation | [`src/zone_enrich.rs`](src/zone_enrich.rs) | Cover proxy, Loxone UI envelope, Cast status enrichment |
| Zone queue | [`src/zone_queue.rs`](src/zone_queue.rs) | Rows of the Qobuz album/playlist a zone's speaker plays from (`SpeakerStatus::list_path` → `SpeakerEvent::Queue`, read by the speaker task); `getqueue` pages, playing row (`qindex`/`qid`), `queue/play` → `PlayServiceItem` from that row; `audio_queue_event` on change |
| Connect bootstrap | [`src/connect_bootstrap.rs`](src/connect_bootstrap.rs) | Connect-time / lag-resync snapshots via Status |
| 7091 Web UI | [`src/remote/`](src/remote/) | [`mod.rs`](src/remote/mod.rs) types + dispatch; [`ws.rs`](src/remote/ws.rs) Axum/WS; TLS and plain on one port ([`tls.rs`](src/tls.rs): the Miniserver relays remote sessions over TLS); [`handlers/`](src/remote/handlers/) command handlers; [`router.rs`](src/remote/router.rs) route table; `secure/authenticate` in [`handlers/secure.rs`](src/remote/handlers/secure.rs) checks the App's login with the Miniserver and answers `authentication failed` to an unreadable or refused one (unreachable Miniserver: let in) ([`app_login.rs`](src/remote/app_login.rs)); pairing/crypto on 7095 |
| Admin web page | [`src/admin/`](src/admin/) | Port 80 (`AUDIOSERVER_ADMIN_PORT`) and `/admin/` on 7091: status, what each zone plays with its stream quality ([`coordinator/now_playing.rs`](src/coordinator/now_playing.rs), [`speaker/quality.rs`](src/speaker/quality.rs)), zone ↔ speaker/Cast binding (`IoCommand::SetZoneBinding` → [`coordinator/admin.rs`](src/coordinator/admin.rs)), network, logs ring buffer, restart/unpair/factory reset; embedded [`page.html`](src/admin/page.html). See [docs/admin.md](docs/admin.md) |
| 7095 Miniserver | [`src/miniserver/`](src/miniserver/) | [`mod.rs`](src/miniserver/mod.rs) handlers; [`ws.rs`](src/miniserver/ws.rs) Axum/WS; [`router.rs`](src/miniserver/router.rs) route table; pairing, config sync, secure session; transport/`getqueue` fallback |
| Shared wire helpers | [`src/loxone_wire.rs`](src/loxone_wire.rs) | `not_implemented`, base64 config decode, stripped command echo — see [docs/wire-handler-overlap.md](docs/wire-handler-overlap.md) |
| Zone transport (7091 + 7095) | [`src/zone_transport.rs`](src/zone_transport.rs) | play/pause/volume/seek via shared `zone_transport::dispatch` |
| Persisted config | [`src/config/`](src/config/) | `audioserver-config.json` load/save, wire CRC, Loxone + audioserver sections, zone mapping sync ([`mapping.rs`](src/config/mapping.rs)) |
| Loxone config wire (shim) | [`src/loxone_config.rs`](src/loxone_config.rs) | Re-exports [`src/config/loxone.rs`](src/config/loxone.rs) |
| Zone equalizer | [`src/zone_equalizer.rs`](src/zone_equalizer.rs) | Per-zone EQ wire handlers |
| Zone audio prefs | [`src/zone_audio_prefs.rs`](src/zone_audio_prefs.rs) | Loudness preference persistence |
| Speaker control | [`src/speaker/`](src/speaker/) | `SpeakerBackend` trait, status → `PlayerState` mapper, mDNS discovery, zone binding, polling manager; KEF/Naim HTTP backend in [`stream800/`](src/speaker/stream800/) (quirks: `pause` is a toggle and `play` does not resume; live radio has no `pause` control (a KEF answers `pause` with HTTP 500), so it is stopped (and shown as paused) and `play` restarts it — Naim via 15081 `GET /nowplaying?cmd=play`, otherwise by replaying the stopped stream's `mediaRoles`; KEF app-standby reads as source `powerOn`, and waking means selecting an input; a KEF write refused on port 80 with HTTP 401 (firmware 3.0: repeat/shuffle `playMode`) goes signed to TLS port 4430 via [`kef_auth.rs`](src/speaker/kef_auth.rs)); first-gen KEF (LSX) backend in [`kef_legacy.rs`](src/speaker/kef_legacy.rs) (binary control on TCP 50001, one client at a time, so connect per burst; radio always plays over UPnP AVTransport on :8080, Cast only when the play command fails (a stream that silently never starts is only logged); pause stops live radio); B&O BeoLink/ASE (Beoplay M3) backend in [`beo.rs`](src/speaker/beo.rs) (state from the `/BeoNotify/Notifications` long-poll feed; volume range 0–90 and ignored while paused; commands serialized with a long timeout, the speaker stalls); coordinator glue in [`coordinator/speaker.rs`](src/coordinator/speaker.rs) |
| UPnP renderers | [`src/upnp/`](src/upnp/) | SOAP client and DIDL ([`mod.rs`](src/upnp/mod.rs)), SSDP lookup by the speaker's address ([`ssdp.rs`](src/upnp/ssdp.rs)), the stream relay rules and `UpnpRadio` ([`stream.rs`](src/upnp/stream.rs)): every speaker plays Loxone radio (`PlayStation({"audiopath"})`) through its renderer; HLS or a renderer that does not start sends `SpeakerEvent::RadioFailed`, and the coordinator falls back to Cast when the zone has a `cast_device_id`. Relay per renderer: LSX and Mu-so for HTTPS / Ogg FLAC, LS60 always, Beoplay M3 always at `/cors-proxy/stream/beo` (its own content types). See [docs/radio-cast.md](docs/radio-cast.md) |
| Google Cast | [`src/cast/`](src/cast/) | Cast discovery, radio playback session (fallback for radio, voice messages), remote volume/transport sync |
| Voice messages | [`src/voice_upload.rs`](src/voice_upload.rs), [`coordinator/voice.rs`](src/coordinator/voice.rs), [`cast/announce.rs`](src/cast/announce.rs) | App recording: `PUT /audio/cfg/upload/audioupload/add/{file}` (7091) stores the WAV in `voice-uploads/`; `audio/grouped/playuploadedfile/{file}/{zones}` casts it once per zone (TTS volume as minimum), then restarts our Cast radio or the speaker's own live radio (a track stays stopped) |
| Radio | [`src/radio/`](src/radio/) | TuneIn browse/search, custom streams, radio audiopaths; airable stations in the TuneIn search through a bound KEF W2 ([`airable.rs`](src/radio/airable.rs): `airable:radio:<id>`, played on a KEF or B&O zone by id) |
| Qobuz | [`src/qobuz.rs`](src/qobuz.rs), [`coordinator/qobuz.rs`](src/coordinator/qobuz.rs) | Virtual Spotify account; Loxone ids ↔ speaker paths, `getRows` rows → browse items, `mediaRoles` to play; browse and play through Naim (`qobuz:/…`) or KEF (the same folders and items under airable: `kef_browse_path`, `kef_media`) |
| Player wire shape | [`src/player_state.rs`](src/player_state.rs) | `PlayerState` / `audio_event` |
| Wire envelopes | [`src/wire_response.rs`](src/wire_response.rs) | `{name}_result` before `command` |

Full tables and sequence diagrams: [docs/architecture.md](docs/architecture.md).

## Zone state placement checklist

When adding or changing playback state behaviour, use this table:

| Question | Module |
|----------|--------|
| Who owns the zone? Invariants? Dedup? | [`zone_registry.rs`](src/zone_registry.rs) |
| Live Cast session / listener? | [`cast/manager.rs`](src/cast/manager.rs) |
| Queue rows / playing row (`getqueue`, `qid`)? | [`zone_queue.rs`](src/zone_queue.rs) (set and observed by the coordinator only) |
| Speaker poll / command? | [`speaker/manager.rs`](src/speaker/manager.rs), mapping in [`speaker/map.rs`](src/speaker/map.rs) |
| Cover proxy, EQ, Loxone idle shells? | [`zone_enrich.rs`](src/zone_enrich.rs) |
| Commit + fan-out `audio_event`? | [`zone_publish.rs`](src/zone_publish.rs) |
| `IoCommand` loop, browse, config, side effects? | [`coordinator/`](src/coordinator/) |
| Connect bootstrap / lag resync? | [`connect_bootstrap.rs`](src/connect_bootstrap.rs) |

**Hard rules:**

1. `zone_registry` stays sync — no tokio, Cast, speaker, or filesystem I/O.
2. Only the coordinator task mutates `ZoneRegistry`.
3. Producers never call `events.send(IoEvent::State)` except via `zone_publish`.
4. [`refresh_zone_from_backends`](src/coordinator/status.rs) is the only documented Status cold-start bypass (polls Cast when the registry slot is empty).

[`CastPlaybackManager`](src/cast/manager.rs) owns the live Cast device session; [`ZoneRegistry`](src/zone_registry.rs) holds the Loxone wire snapshot.

## Where to change what

| Task | Start here |
|------|------------|
| New **7091** command | [`src/remote/router.rs`](src/remote/router.rs) route + [`IoCommand`](src/remote/mod.rs) + [`src/coordinator/`](src/coordinator/) handler |
| **7091 + 7095** transport / `getqueue` fallback | [`src/remote/mod.rs`](src/remote/mod.rs), [`src/miniserver/mod.rs`](src/miniserver/mod.rs), [`src/zone_transport.rs`](src/zone_transport.rs), [`src/coordinator/transport.rs`](src/coordinator/transport.rs) |
| Radio / Cast playback | [`src/radio/`](src/radio/), [`src/upnp/`](src/upnp/), [`src/cast/`](src/cast/), [docs/radio-cast.md](docs/radio-cast.md) |
| Speaker control (KEF / Naim / B&O) | [`src/speaker/`](src/speaker/), [docs/speakers/](docs/speakers/README.md) — speaker API reference |
| Wire format / UI expectations | [docs/web-ui-protocol.md](docs/web-ui-protocol.md) |
| Zone ↔ Loxone mapping | [`src/config/mapping.rs`](src/config/mapping.rs) |
| 7091 vs 7095 routing | [docs/traffic-paths.md](docs/traffic-paths.md) |

## Constraints

- **Qobuz through the speaker only:** `getservices` lists a virtual Spotify account for Qobuz ([`src/qobuz.rs`](src/qobuz.rs)) while a speaker that browses Qobuz (`browses_qobuz`: Naim, or KEF via its airable Qobuz) is bound; switched off by `qobuz_disabled` (admin Music tab; `browse_backend` then answers `None`); browse goes through the speaker chosen on the admin page (`qobuz_browse_speaker`) while it answers, else a reachable Naim, else a KEF (`getRows`), play through the zone's speaker (`plays_qobuz`) with `play` + `mediaRoles` ([docs/speakers/streamunlimited.md](docs/speakers/streamunlimited.md)). No Qobuz login or web API in the daemon. TuneIn can be switched off too (`tunein_disabled`: no TuneIn in `getradios`, browse or station search; custom streams stay). `getavailableservices` stays `[]`; other Qobuz-era commands (`servicecfg`, `isfollowed`, `queue/remove|move`, …) are kept as routes that return empty stubs so the UI does not error.
- **Do not commit:** `audioserver-config.json`, legacy `zone-config.json` / `qobuz-config.json`, tokens, `state.json`, `recents/`, `voice-uploads/`, audit logs.
- **Minimal diffs:** match existing `tracing`, `IoCommand`, `build_wire_result_response` patterns.
- **`getqueue`:** answered locally on both ports ([`build_getqueue_response`](src/remote/mod.rs)) from [`zone_queue`](src/zone_queue.rs): the Qobuz list the zone's speaker plays from, else empty. Read-only: `queue/remove|move` stay stubs. Rows need a 12-hex `unique_id` and a `spotify:track:` audiopath ([docs/web-ui-protocol.md § getqueue_result](docs/web-ui-protocol.md#appendix-getqueue_result)).

## Logging

Use [`tracing`](https://docs.rs/tracing) only — no `println!` / `eprintln!`. The one exception: live hardware tests (`#[ignore]`, run with `--nocapture`) print what the device answered. Import macros per module:

```rust
use tracing::{debug, info, warn, error};
```

Canonical shape (fields first, message last) — see [`command_audit.rs`](src/command_audit.rs):

```rust
info!(port = 7091, api = "remote", session_token, "remote websocket connected");
info!(port, api, session_token, command, "loxone inbound command");
warn!(player_id, error = %e, "failed to persist cast volume");
error!(port = 7095, error = %e, "miniserver api stopped");
debug!(player_id, "connect status skipped: no renderer mapped");
```

| API endpoint | Port | `api` field | Message stem |
|--------------|------|-------------|--------------|
| Remote (Loxone App mobile/desktop, Web UI builds) | 7091 | `remote` | `remote api …`, `remote websocket …` |
| Miniserver upstream (Config pairing, `setconfig`) | 7095 | `miniserver` | `miniserver api …`, `miniserver websocket …` |

Routing reference: [docs/traffic-paths.md](docs/traffic-paths.md).

| Rule | Detail |
|------|--------|
| Errors | `error = %e` (Display); not bare `%error` / `?error` for `anyhow::Error` |
| Strings | `%field` for display strings; bare names for `Copy` numerics |
| Messages | lowercase, short, no trailing period |
| `error!` | handler/task cannot complete; fatal connection/server stop |
| `warn!` | fallback, degraded mode, ignored I/O |
| `info!` | lifecycle outcomes (start/stop, connect/disconnect, config saved, bridge up/down) |
| `debug!` | diagnostics only; no full wire JSON on hot paths |

Do not add logs inside [`zone_registry.rs`](src/zone_registry.rs) (sync hot path).

## Debugging

Default logging: `info`, `mdns_sd=off`. Override when investigating:

```bash
RUST_LOG=loxone_audioserver=debug cargo run -- --serial YOUR_SERIAL
RUST_LOG=loxone_audioserver::cast=debug,loxone_audioserver::coordinator=debug cargo run -- --serial YOUR_SERIAL
LOXONE_AUDIT=1 cargo run -- --serial YOUR_SERIAL   # command-audit.log
```

Capture matrix: [docs/traffic-paths.md](docs/traffic-paths.md).

## Tests and fixtures

- Unit tests live inline (`#[cfg(test)]`) in modules.
- Wire JSON fixtures: [`tests/fixtures/`](tests/fixtures/) — see [tests/fixtures/README.md](tests/fixtures/README.md). Speaker API captures live in `tests/fixtures/speakers/` (stream URLs and per-device tokens stripped).
- Tests that touch the process-wide config must hold the config test lock: `AudioserverConfigFile::with_test_cache` / `with_test_disk`, or `lock_for_test()` in async tests.
- Read-only check against a real KEF/Naim speaker: `STREAM800_LIVE=<ip>:kef|naim cargo test live_status -- --ignored --nocapture` (run from a terminal with macOS local-network access). With a Qobuz album or playlist playing, `STREAM800_QUEUE=<ip>:kef|naim cargo test live_queue -- --ignored --nocapture` reads the list and the playing row.
- Regenerate wire command index after `scripts6.js` updates: `just wire-docs` or `python3 tools/extract_ui_wire_commands.py`.
- Regenerate V2 schema name inventory after `comps.js` updates: `python3 tools/extract_v2_schemas.py` (requires local `reference/loxone-ui/comps.js`).

## Reference assets (read-only)

Minified Loxone UI bundles and captures live under [`reference/loxone-ui/`](reference/loxone-ui/). Prefer **docs/** and **tests/fixtures/** over parsing megabyte JS files unless investigating UI behaviour.

When touching Tier A/B modules ([`docs/testing.md`](docs/testing.md)), run `./scripts/coverage.sh` — overall in-scope line coverage must stay **≥80%**.

## Manual-only verification

Real speakers, Loxone App/Config, and live Cast playback require hardware — use unit tests + fixtures in agent workflows; document manual steps in PR test plans.
