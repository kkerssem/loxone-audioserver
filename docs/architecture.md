# Audioserver architecture

High-level overview of **loxone-audioserver**: what it does, which components it talks to, and how the internal pieces fit together. For wire formats and field tables, follow the links in [Related documentation](#related-documentation).

## Purpose and scope

This repository implements a software **Loxone Audioserver**. It speaks the Loxone Audioserver protocol to Loxone Config, the Miniserver and the Loxone App, and maps each Loxone audio zone to a playback backend on the LAN:

- **Speaker control backends** — local APIs of the speakers for play/pause, volume, power and now-playing: the KEF W2 platform and Naim Mu-so 2nd gen ([`speaker/stream800/`](../src/speaker/stream800/)), first-generation KEF (LSX, [`speaker/kef_legacy.rs`](../src/speaker/kef_legacy.rs)) and B&O BeoLink (Beoplay M3, [`speaker/beo.rs`](../src/speaker/beo.rs)).
- **Radio on the speaker** — TuneIn and custom radio started from the Loxone App play on the zone's speaker through its UPnP renderer ([`upnp/`](../src/upnp/)), through the audioserver's relay when the renderer needs it.
- **Google Cast** — radio for zones without a speaker, the fallback when a speaker cannot play a station, and voice messages ([radio-cast.md](radio-cast.md)).
- **Qobuz through the speaker** — browse and play via a Naim or KEF that has Qobuz, shown in the App as a virtual Spotify account ([`qobuz.rs`](../src/qobuz.rs)).

The Qobuz Connect controller that earlier versions used was removed in November 2026 after its upstream crates disappeared; it remains in git history.

The binary runs as a single **daemon** (`loxone-audioserver --serial … --name …`): LAN discovery, Miniserver pairing (7095), Web UI (7091), the admin page (port 80 and `/admin/` on 7091, [admin.md](admin.md)) and the coordinator.

## Zones and players

| Term | Where it appears | Meaning |
|------|------------------|---------|
| **Audio zone** | Loxone App structure (`AUDIO_ZONE_V2`), `AudioZoneControl` | A room/music tile in the smart-home UI |
| **Player** | Audioserver wire protocol (`audio/{playerid}/…`), `setconfig` → `players[]`, `PlayerState.playerid` | The audioserver's identifier for that output |

One audio zone maps 1:1 to one `playerid`. Internal names such as [`ZoneDescriptor`](../src/loxone_config.rs) and [`zone_transport`](../src/zone_transport.rs) mean "the player entry for that Loxone audio zone".

## Loxone ecosystem

- **Loxone Config** discovers Audioservers on the LAN (UDP **7070** / mDNS `_loxaudio._tcp`) so the installer can add the device. It keeps no runtime connection.
- **Loxone Miniserver** connects on WebSocket **7095** for pairing, config sync (`setconfig`, `playername`, `volumes`, `ready`, …) and some transport commands. See [miniserver-protocol.md](miniserver-protocol.md#initial-onboarding-loxone-config-add).
- **Loxone App / Web UI** connects primarily on **7091**; some transport also arrives on **7095** depending on the client build. See [traffic-paths.md](traffic-paths.md).

## Runtime topology

[`run_serve_daemon`](../src/main.rs) starts [`discovery::start_discovery`](../src/discovery/) (UDP/mDNS for Loxone Config), spawns speaker discovery ([`speaker::manager::spawn_discovery`](../src/speaker/manager.rs), every 60 s) and three `tokio` tasks: `remote` (7091), `miniserver` (7095) and `coordinator`. They are wired through:

- `mpsc::Sender<IoCommand>` — inbound commands from both WebSocket adapters to the coordinator
- `broadcast::Sender<IoEvent>` — outbound events (`audio_event`, config, room favorites) to both adapters
- `mpsc::Sender<SpeakerEvent>` — speaker discovery results and per-zone speaker status into the coordinator

```mermaid
flowchart TB
    subgraph loxone [Loxone]
        Config[Loxone_Config]
        LoxMS[Miniserver]
        UI[Loxone_App_WebUI]
    end

    subgraph daemon [loxone_audioserver]
        Discovery[discovery_UDP_mDNS]
        MS7095[miniserver_7095]
        Remote[remote_7091]
        Coordinator[coordinator]
        Cast[cast_manager]
    end

    Speakers[LAN_speakers]

    Config -->|UDP_7070_mDNS| Discovery
    LoxMS -->|7095_WS| MS7095
    UI -->|7091_WS| Remote
    MS7095 -->|IoCommand| Coordinator
    Remote -->|IoCommand| Coordinator
    Coordinator -->|IoEvent| MS7095
    Coordinator -->|IoEvent| Remote
    Coordinator --> Cast
    Cast --> Speakers
```

## Internal components

| Component | Source | Responsibility |
|-----------|--------|----------------|
| Entry | [`main.rs`](../src/main.rs) | CLI flags, task spawn, shutdown |
| Miniserver adapter | [`miniserver/`](../src/miniserver/) | 7095 WebSocket, secure pairing, config sync; shared transport/`getqueue` fallback |
| Remote adapter | [`remote/`](../src/remote/) | 7091 WebSocket, bootstrap, radio browse/search, room favorites, EQ |
| Coordinator | [`coordinator/`](../src/coordinator/) | `IoCommand` loop, config sync, radio browse, transport dispatch |
| Zone registry | [`zone_registry.rs`](../src/zone_registry.rs) | Authoritative per-zone state, ownership invariants, dedup |
| Zone publish | [`zone_publish.rs`](../src/zone_publish.rs) | Registry commit and `IoEvent::State` fan-out |
| Zone enrich | [`zone_enrich.rs`](../src/zone_enrich.rs) | Cover proxy, Loxone envelope |
| Zone queue | [`zone_queue.rs`](../src/zone_queue.rs) | Per-zone rows of the Qobuz list the speaker plays from: `getqueue` pages, playing row (`qid`), `queue/play` target |
| Connect bootstrap | [`connect_bootstrap.rs`](../src/connect_bootstrap.rs) | Snapshots for newly connected clients and lag resync |
| Zone transport | [`zone_transport.rs`](../src/zone_transport.rs) | Route parsing for play/pause/volume/seek on 7091 and 7095 |
| Cast | [`cast/`](../src/cast/) | Cast discovery, radio session, remote volume/transport mirroring, voice message playback |
| Radio | [`radio/`](../src/radio/) | TuneIn API, custom streams, radio audiopaths |
| Speaker control | [`speaker/`](../src/speaker/) | `SpeakerBackend` trait, mDNS discovery, zone binding, polling manager, status → `PlayerState` mapper; backends for StreamUnlimited (KEF W2, Naim), KEF LSX and B&O |
| UPnP renderers | [`upnp/`](../src/upnp/) | SOAP client, DIDL, SSDP lookup, `UpnpRadio` and the stream relay rules |
| Relay | [`remote/ws.rs`](../src/remote/ws.rs), [`proxy_sign.rs`](../src/proxy_sign.rs), [`ogg_flac.rs`](../src/ogg_flac.rs) | `/cors-proxy` for covers and speaker streams; only URLs the audioserver signed |
| Qobuz | [`qobuz.rs`](../src/qobuz.rs), [`coordinator/qobuz.rs`](../src/coordinator/qobuz.rs) | Virtual Spotify account; browse and play through the speaker |
| Voice messages | [`voice_upload.rs`](../src/voice_upload.rs), [`coordinator/voice.rs`](../src/coordinator/voice.rs) | Recorded messages from the App, cast once per zone |
| Admin page | [`admin/`](../src/admin/) | Status, zone ↔ speaker/Cast binding, network, logs, restart and reset |
| Persisted config | [`config/`](../src/config/) | `audioserver-config.json`, wire CRC, zone mapping sync |
| Player state | [`player_state.rs`](../src/player_state.rs) | Loxone wire shape for now-playing / idle |
| Wire response | [`wire_response.rs`](../src/wire_response.rs) | Consistent `*_result` JSON envelope |

## PlayerState pipeline

| Question | Owner |
|----------|-------|
| Zone ownership, invariants, dedup | [`ZoneRegistry`](../src/zone_registry.rs) |
| Live Cast session | [`cast/manager.rs`](../src/cast/manager.rs) |
| Speaker polls and commands | [`speaker/manager.rs`](../src/speaker/manager.rs), [`coordinator/speaker.rs`](../src/coordinator/speaker.rs) |
| Cover proxy, EQ overlay, Loxone envelope | [`zone_enrich.rs`](../src/zone_enrich.rs) |
| Commit and `audio_event` fan-out | [`zone_publish.rs`](../src/zone_publish.rs) |
| Async orchestration | [`coordinator/`](../src/coordinator/) |

Only the coordinator task writes the registry, and producers publish only through `zone_publish`. [`PlaybackSource`](../src/zone_registry.rs) records who owns a zone: `Idle`, `CastRadio` (an audioserver-started radio session) or `External` (playback reported by the zone's speaker). Speaker polls arrive as `ZoneUpdate::SetPlayerState`; while a zone is `CastRadio` they are ignored, so a radio session started from Loxone wins until it ends.

### Speaker binding

1. Speaker discovery browses `_sues800device._tcp` (KEF / Naim on StreamUnlimited), `_airplay._tcp` (first-gen KEF, confirmed via TCP 50001) and `_beocore._tcp` (B&O) every 60 s. The coordinator **remembers** every speaker seen ([`discovery::remember`](../src/speaker/discovery.rs)): a speaker missing from one browse stays bound, and a failed browse changes nothing. A speaker that is really gone is reported by its zone's poll loop as unreachable.
2. [`speaker/binding.rs`](../src/speaker/binding.rs) auto-binds zones whose Loxone name equals a speaker name (persisting `speaker_id`), then resolves each zone's `speaker_id` / `speaker_host` / `speaker_kind` to an address and API. Rows that can never bind as written (manual host without a valid kind) are logged as `speaker binding misconfigured`.
3. [`SpeakerManager`](../src/speaker/manager.rs) runs one task per bound zone. It polls the speaker (1 s while playing, 5 s otherwise, 300 ms for 4 s after a command), reports changes, and executes queued transport commands **in order**, so the coordinator only enqueues and a slow speaker never blocks other zones. After a power-on it waits until the speaker reports on before the next command (e.g. Play). Three failed polls mark the zone unreachable; it is then polled less often, backing off to once a minute, except right after a command.
4. While a Cast radio session owns a zone, speaker statuses (including volume) are skipped. When the session ends, the coordinator calls `SpeakerManager::refresh`, which re-publishes the speaker's current status.
5. Binding re-runs when the known speaker list changes, and on `setconfig` and `playername`.

[`refresh_zone_from_backends`](../src/coordinator/status.rs) is the explicit cold-start exception for `Status`: when a zone slot is empty it polls the Cast manager before seeding the registry.

### Radio play flow

A zone with a speaker plays the station on the speaker; a zone without one, or whose speaker cannot play the station, plays it through Cast ([radio-cast.md](radio-cast.md)). Cast I/O never runs on the coordinator loop: each Cast radio session is a task of its own that starts the station, reports `Started`, then runs the zone's play / pause / volume / stop in order.

```mermaid
sequenceDiagram
    participant UI as Loxone_UI
    participant Adapter as remote_7091_or_miniserver_7095
    participant ZC as coordinator
    participant Zone as speaker_zone_task
    participant Cast as cast_manager

    UI->>Adapter: audio/1/serviceplay/radio/nouser/tunein:station:…
    Adapter->>ZC: IoCommand::Play
    alt zone has a speaker
        ZC->>Zone: PlayStation (UPnP renderer)
        Zone-->>ZC: status, or RadioFailed
        ZC->>Cast: start_radio (on RadioFailed, with a cast_device_id)
    else Cast only
        ZC->>Cast: start_radio
    end
    Cast-->>ZC: CastRemoteUpdate::Started (from the zone's session task)
    ZC-->>Adapter: IoEvent::State
    Adapter-->>UI: audio_event
```

## Persistence

| File | Purpose |
|------|---------|
| `audioserver-config.json` | Loxone `setconfig` snapshot and CRC; `players[]` with zone mappings, volume presets, room favorites. Written through a temporary file and a rename; volume and last-played changes are batched (at most every 2 s) |
| `recents/{playerid}.json` | Per-zone recents for the Loxone UI |
| `custom-radios.json`, `custom-radio-covers/` | Custom radio stations |
| `private.pem` | Secure pairing key for 7095 (via [`app_config`](../src/app_config.rs)); also keys the relay URL signatures |
| `voice-uploads/` | Voice messages recorded in the App, kept for an hour |

**Authentication model:** the LAN is the trust boundary, plus the App's login on 7091. **7095** answers the Miniserver's `secure/hello` / `secure/init` pairing handshake ([`secure_session.rs`](../src/miniserver/secure_session.rs)) but authenticates nothing ([miniserver-protocol.md § Trust model](miniserver-protocol.md#trust-model)); **7091** `secure/authenticate` checks the App's login with the Miniserver and turns away an unreadable login or a refused token, letting the App in when the Miniserver is unknown or unreachable ([`app_login.rs`](../src/remote/app_login.rs)). Each 7091 connection is greeted with its own random `Session-Token`; 7095 keeps the fixed one its `secure/init` reply carries.

## Observability

Set `LOXONE_AUDIT=1` to append `port<TAB>command` lines to `command-audit.log`. Capture procedure: [traffic-paths.md § Capture procedure](traffic-paths.md#capture-procedure).

## Out of scope / known gaps

- Streaming services other than Qobuz through the speaker — other music is started from the speaker apps
- Queue panel — shows only the Qobuz album or playlist the zone's speaker plays from (read-only; [web-ui-protocol.md § getqueue_result](web-ui-protocol.md#appendix-getqueue_result)); other playback answers an empty queue
- NAS / local library / LMS playlists — not implemented ([web-ui-protocol.md](web-ui-protocol.md))
- TLS on 7095 — not implemented

## Related documentation

| Document | Contents |
|----------|----------|
| [README.md](../README.md) | Build, onboarding, configuration |
| [miniserver-protocol.md](miniserver-protocol.md) | 7095 pairing, config sync, secure session, `audio_event` |
| [web-ui-protocol.md](web-ui-protocol.md) | 7091 bootstrap, browse, transport |
| [traffic-paths.md](traffic-paths.md) | Which commands use 7091 vs 7095; audit capture |
| [radio-cast.md](radio-cast.md) | TuneIn / custom radio over Google Cast |
| [ui-wire-commands.md](ui-wire-commands.md) | Exhaustive wire command inventory |
