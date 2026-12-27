# Radio playback: TuneIn and custom streams, on the speaker or through Google Cast

V2 Loxone UI wire commands for radio, implemented in this audioserver.

## Where a station plays

A station started from the Loxone App plays on the zone's own speaker, through its UPnP renderer ([`src/upnp/`](../src/upnp/)), whenever a speaker is bound to the zone. Google Cast is the fallback:

| Zone | Radio |
|------|-------|
| Speaker bound (KEF LSX, KEF W2, Naim Mu-so, Beoplay M3) | On the speaker over UPnP |
| Speaker bound, the station is HLS or the renderer does not start it, `cast_device_id` set | Through Cast instead |
| No speaker bound, `cast_device_id` set | Through Cast |
| Neither | **Offline** (idle until mapped) |

How it works:
1. The coordinator sends `PlayStation({"audiopath": …})` to the zone's speaker ([`transport.rs`](../src/coordinator/transport.rs)).
2. The backend wakes the speaker (a KEF into its Wi-Fi input), resolves the station to a fresh stream URL, and plays it with `SetAVTransportURI` + `Play` ([`upnp/stream.rs`](../src/upnp/stream.rs)). The renderer is found by SSDP on the speaker's address and remembered; the KEF LSX has a fixed one on port 8080.
3. The play counts only once the renderer reports `PLAYING` (within 8 s; the KEF LSX, which has no Cast, only logs a warning). Otherwise, or for an HLS stream (no renderer plays HLS), the zone task sends `SpeakerEvent::RadioFailed`, and the coordinator plays the station through Cast when the zone has a `cast_device_id`.
4. The speaker's own status shows the stream as UPnP with the title we sent (StreamUnlimited `serviceID: UPnP`, B&O source `dlna:…`). The backend recognises it by that title and adds the station (live, its audiopath), so it is kept as the zone's last played station and as a room favorite.
5. Pause stops the stream (live radio has no pause), and play starts it again. A voice message through Cast restarts it afterwards.

Some renderers get the stream through the audioserver's relay on 7091 (`/cors-proxy/stream/<signature>?url=…`, one parameter, HTTP/1.0 without chunking, Ogg FLAC repackaged as FLAC):

| Speaker | Relayed | Why |
|---------|---------|-----|
| KEF LSX | HTTPS and Ogg FLAC | It fetches neither |
| Naim Mu-so | HTTPS and Ogg FLAC | Plays them directly too; relayed like the LSX |
| KEF W2 (LS60) | Every stream | It closes the connection for internet radio URLs given directly |
| Beoplay M3 | Every stream, at `/cors-proxy/stream/beo` | It checks the server's `Content-Type`: `audio/flac` is sent as `audio/x-flac`, `audio/aac` / `audio/aacp` as `audio/vnd.dlna.adts` |

A custom station with a login (see [below](#custom-stations-with-a-login)) is relayed on every speaker, and the relay logs in.

Probes behind this: [speakers/README.md](speakers/README.md#upnp-renderers).

## Architecture

```mermaid
sequenceDiagram
  participant UI as V2_Loxone_UI
  participant AS as audioserver
  participant Cast as Google_Cast

  UI->>AS: getradios
  AS-->>UI: local, custom
  UI->>AS: getservicefolder/local/local/start/0/50
  AS-->>UI: RadioFolder + RadioStation items
  UI->>AS: globalsearch/tunein:station#5,custom#5/query
  AS-->>UI: unique ticket
  AS-->>UI: async globalsearch_result type=tunein
  UI->>AS: serviceplay/radio/nouser/tunein:station:id
  AS->>Cast: LOAD stream URL
  AS-->>UI: audio_event audiotype=1
  UI->>AS: pause / play / volume
  AS->>Cast: transport
```

Through Cast there is no stream proxy: the Cast device fetches the HTTPS URL directly. The exception is a custom station with a login: Cast loads it from the relay too.

## V2 wire matrix

| Command | Response | Module |
|---------|----------|--------|
| `audio/cfg/getradios` | `getradios_result: [{cmd, name, icon, root}]` | [`bootstrap.rs`](../src/remote/handlers/bootstrap.rs) |
| `audio/cfg/getservicefolder/{svc}/{user}/{folder}/{start}/{max}` | `getservicefolder_result: [BrowseResult]` | [`radio/tunein_browse.rs`](../src/radio/tunein_browse.rs) |
| `audio/cfg/globalsearch/describe` | `tunein: [station, custom]` | [`browse.rs`](../src/remote/handlers/browse.rs) |
| `audio/cfg/globalsearch/tunein:station#N,custom#N/{query}` | ticket + async `type: tunein` | [`radio/tunein_search.rs`](../src/radio/tunein_search.rs) |
| `audio/cfg/search/radio/{user}/{tag}/arr/{start}/{max}` | `search_result: [{ results: [{ where: radio, tag, totalitems, items }] }]` | TuneIn/custom category drill-down; `arr` resolves via cached globalsearch query (up to 50 items) | [`radio/tunein_search.rs`](../src/radio/tunein_search.rs) |

TuneIn async broadcast uses a **flat** `globalsearch_result` (`station` / `custom` categories directly, no `error`/`result` wrapper) — see reference `notifier.ts` tunein branch.
| `audio/{id}/serviceplay/radio/nouser/{audiopath}` | `serviceplay_result` | [`radio/audiopath.rs`](../src/radio/audiopath.rs) `parse_serviceplay_item_id` |
| `audio/{id}/play` / `pause` / `volume/{n}` | transport (Cast when radio mode) | [`coordinator.rs`](../src/coordinator/mod.rs) |
| `audio/cfg/radios/add/{name}/{url}` | `radios_result` + `customurl_changed_event` | [`browse.rs`](../src/remote/handlers/browse.rs) |
| `audio/cfg/radios/del/{id}` | same | same |
| `audio/cfg/radios/modify/{id}/{name}/{url}` | same | same |
| `PUT /audio/cfg/radios/coverurl/{id}` | HTTP 200 + `{}` (raw image body); emits `customurl_changed_event: []` | [`ws.rs`](../src/remote/ws.rs), [`custom_streams.rs`](../src/radio/custom_streams.rs) |
| `GET /audio/cfg/radios/coverurl/{id}` | stored cover bytes (`Content-Type: image/jpeg` etc.) | same |

`{url}` may be followed by `/?q&{login}`, the station's user name and password ([below](#custom-stations-with-a-login)).

After add/modify/cover upload the server pushes `{"customurl_changed_event":[]}` on 7091 (and 7095) so the custom radio browse list reloads. `coverurl` includes `?v={timestamp}` to bust the client cover cache when the image changes.

### Custom stations with a login

App 17.x lets a custom station have a user name and password for a stream behind HTTP basic auth (feature `AuthenticatedCustomUrls`, firmware 17.0+; we report 17.1). The App sends them after the URL in `radios/add` and `radios/modify`: `…/{url}/?q&{login}`, where `{login}` is base64url of `auth=` followed by the base64 RSA encryption (PKCS#1 v1.5, JSEncrypt) of base64 `user:password`, with the key from `audio/cfg/getkey` (App 17.3 `_createEncodedBasicAuthParamsForCustomRadio`).

- **Stored:** decrypted with our private key and kept with the station in `custom-radios.json` (`auth`). A login that does not decrypt is dropped with a warning; the station is still saved. `radios/modify` without a login keeps the one the station has: the App only sends it when it was entered again.
- **Never sent on:** browse answers carry only the stream URL, and every player gets the stream through the relay (`/cors-proxy/stream/…`), which logs in upstream (`with_stream_credentials`). Speakers relay it whatever their rule above; Cast loads the relay URL instead of the stream.

### Play path (V2)

```
audio/{playerId}/serviceplay/radio/nouser/tunein:station:{id}
```

Not `serviceplay/spotify/…`. `parentpath` suffixes are Spotify-only.

### Browse item shape

| Kind | `type` | Fields |
|------|--------|--------|
| Folder | `1` | `id`, `name`, `audiopath` |
| Station | `2` | `audiopath`, `station`, `coverurl`, optional `streamurl` |

### Player state (`audio_event`)

| Source | `audiotype` | `audiopath` |
|--------|-------------|-------------|
| TuneIn | `1` | `tunein:station:{id}` |
| Custom | `0` | `custom:station:{id}` |

`duration` and `time` are always `0`.

## Cast device mapping

Radio through Cast needs an explicit **`cast_device_id`** per zone in `audioserver-config.json` `players[]` (Google Cast mDNS TXT `id=` — 32 hex chars, no hyphens). A zone with a bound speaker only needs it for stations the speaker cannot play (HLS) and for voice messages.

1. Discover Cast speakers on the LAN: `dns-sd -B _googlecast._tcp`, then `dns-sd -L "<instance>" _googlecast._tcp` and copy the TXT `id=`
2. Set `cast_device_id` on that zone's row in `audioserver-config.json` and restart the daemon
3. Radio `serviceplay` resolves Cast **only** by that id (no auto-match heuristics)

Implementation: [`cast/matcher.rs`](../src/cast/matcher.rs)

If `cast_device_id` is configured but the speaker is not on LAN, a Cast play fails immediately (no fallback to other discovery methods). A Cast play that fails does not leave the zone marked as Cast radio.

## Cast remote sync

Volume and transport changes on the Cast receiver are mirrored back to Loxone via oxicast events ([`cast/sync.rs`](../src/cast/sync.rs), [`cast/manager.rs`](../src/cast/manager.rs)):

| Cast event | Loxone effect |
|------------|---------------|
| `ReceiverStatusChanged` | Update zone volume; if Default Media Receiver app disappears after playback started → clear zone |
| `MediaStatusChanged` | Update play/pause; idle+reason after playback → clear zone (transport only — not volume) |
| `MediaSessionEnded` | Clear radio zone when confirmed; spurious ends within 2s of last Cast transport are ignored by [`ZoneRegistry`](../src/zone_registry.rs) grace window |
| `Disconnected` / listener exit | Force-clear zone (bypass grace) — speaker switched source or Cast link lost |

- Muted receiver → UI shows `volume: 0` (stored level kept for unmute)
- Per-zone volume is persisted in `audioserver-config.json` (`players[].volume_level` / `volume_muted`) and survives audioserver restart; a Cast radio start restores the saved level on Cast load
- Miniserver `audio/cfg/volumes` only **seeds** zones with no saved level yet — it does not overwrite user-adjusted volume
- Loxone-initiated volume/play/pause still drives Cast; echo events are deduped in [`ZoneRegistry`](../src/zone_registry.rs) before fan-out
- Stale Cast receiver volume echoes (arriving late after a UI volume step) are ignored for 2s so slow repeated volume presses do not jump backward
- Spurious `SessionEnded` (receiver app flicker, idle media status) during active playback no longer flashes “no music selected” — the registry ignores `Clear` while Cast still owns the zone within the grace window
- Starting, transport and stopping run on the zone's Cast session task, off the coordinator loop: the coordinator updates the zone at once and queues the operation; a new session (or a voice message) waits until the previous one has let go of the device
- If Cast transport fails (stale session after speaker source switch), the session task ends the session and the coordinator force-clears the zone and publishes idle so the user can start radio again
- **Limitation:** some speakers adjust local amp volume without updating Cast receiver volume — not visible to the audioserver

## Multi-client UI sync

When one Loxone UI device starts radio on a zone, other UI clients on the same audioserver must show that zone as playing without reopening the radio browse folder.

| Mechanism | Source | Behavior |
|-----------|--------|----------|
| Live updates | `ZoneRegistry` → `IoEvent::State` broadcast | Single publish path; Cast ownership blocks other producers' overwrites |
| Connect burst | `fetch_connect_player_states` → `IoCommand::Status` | Reads authoritative registry snapshot (no duplicate watch pass) |
| Lag recovery | `resync_connect_audio_events` → `IoCommand::Status` | Same authoritative registry snapshot as connect bootstrap |
| Poll | `audio/{id}/status`, `audio/cfg/getplayersdetails` | Registry snapshot with Cast fallback seed on first query |

Status queries prefer Cast radio state (enriched like fan-out: Loxone envelope, cover proxy, EQ bands). Live Cast volume is not overwritten by Miniserver config defaults on status.

**Manual check:** play radio on device A → open the same audioserver on device B → zone shows station name and play state immediately.

## Manual test matrix

1. UI → Radios → TuneIn → pick station → play on zone with `cast_device_id` configured
2. Global search `tunein:station#5,custom#5/{query}` → play result
3. Pause / resume / volume on radio zone (Cast transport)
4. Hardware volume on speaker → Loxone mini player updates
5. Pause/resume on speaker → Loxone UI follows
6. Stop on speaker → zone cleared; UI idle; new play needs `serviceplay`
7. Add custom stream via `radios/add` → appears under Custom → plays
7a. Add a custom stream behind a login (user name and password in the App) → plays on a speaker and through Cast; the speaker's stream URL is the relay's, without the password
8. Edit custom stream with cover image → `PUT /audio/cfg/radios/coverurl/{id}` then `radios/modify` → cover visible in browse
9. Two zones, two stations concurrently (parallel Cast sessions)
10. Play radio on UI device A → open same audioserver on UI device B → zone shows playing (multi-client sync)

## Config / data files

- Custom streams: `custom-radios.json` in working directory; cover images in `custom-radio-covers/` beside that file
- **`cast_device_id`** per zone in `audioserver-config.json`

## Dependencies

- In-tree [`radio/tunein_api.rs`](../src/radio/tunein_api.rs) — TuneIn OPML client (reqwest + rustls)
- `oxicast` — async Cast LOAD / play / pause / volume (tokio-native)

## TuneIn API reference (external)

Unofficial OPML documentation for the same endpoints we call (`https://opml.radiotime.com`). Useful when debugging browse trees, outline fields (`key`, `guide_id`, nested `children`), or search row shapes — not Loxone wire formatting.

- **Site:** [tunein-api.corehacked.com](https://tunein-api.corehacked.com)
- **Browse:** [Browse endpoint](https://tunein-api.corehacked.com/endpoints-and-streaming/endpoints/browse-endpoint.md) (`Browse.ashx`, `c=` / `id=`)
- **Search:** [Search endpoint](https://tunein-api.corehacked.com/endpoints-and-streaming/endpoints/search-endpoint.md) (`Search.ashx`)
- **Stream resolve:** [Tune endpoint](https://tunein-api.corehacked.com/endpoints-and-streaming/endpoints/tune-endpoint.md) (`Tune.ashx`; we use `&render=json` for direct stream URLs instead of M3U). Of a station's streams, direct MP3/AAC goes before HLS, then the highest bitrate (AAC counted one and a half times) among those within 25 points of the best `reliability` (`pick_stream_link`).

**Account presets** (`Browse.ashx?c=presets&username=<user>`) answer HTTP 403 without a `partnerId` (2026-12-05). With one they list the account's favourite stations and shows. TuneIn gives partner ids to its registered partners only; the audioserver has none and does not borrow another vendor's, so TuneIn presets are not offered.

We append `&render=json` to all requests; the docs often show XML but the JSON shape matches our `TuneInRow` / `StreamLink` types in `tunein_api.rs`.

TuneIn pivot subfolders (e.g. **Most Popular** under **All Stations**) use outline URLs with extra query params (`filter`, `pivot`). Browse resolution replays the full `Browse.ashx` query from the row URL, not just the `id=` value.
