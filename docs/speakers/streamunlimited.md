# StreamUnlimited speaker API (KEF W2, Naim Mu-so 2nd gen)

KEF's W2 platform (LS60 Wireless, LSX II, LS50 Wireless II) and Naim's Mu-so 2nd generation both run StreamUnlimited's "Stream800" streaming module (SUES). They share one local HTTP API on **port 80**. This page covers that API and the KEF-only paths. The Naim speakers also have their own API on port 15081: see [naim.md](naim.md).

The API is unofficial: it was reverse-engineered by others (reference: [pykefcontrol](https://github.com/N0ciple/pykefcontrol)) and by probing our own speakers. Unless a row says otherwise, behaviour was checked on an **LS60 Wireless** and a **Mu-so Qb 2** in November 2026.

Implementation: [`src/speaker/stream800/`](../../src/speaker/stream800/). Fixtures: [`tests/fixtures/speakers/`](../../tests/fixtures/speakers/) (`ls60_*`, `muso_player_data_*`).

**Confidence:** **Verified** = we sent it to a real speaker and saw the effect. **Read** = we read it from a real speaker but don't act on it. **Reported** = from other people's notes, not checked by us.

## Discovery

mDNS service `_sues800device._tcp`. TXT records:

| Key | Example | Use |
|-----|---------|-----|
| `manufacturer` | `KEF`, `Naim Audio` | Picks the vendor |
| `model` | `Mu-so Qb` | Display only: the product type on the admin page ([`product.rs`](../../src/speaker/product.rs)) |
| `name` | `Living room` | Speaker name as set in its app; matched against the Loxone zone name for automatic binding |
| `uuid` | `ls60w-<uuid>`, `naims810x-<uuid>` | Stable id: what `speaker_id` in `audioserver-config.json` holds |
| `ip` | | Address (the resolved host is used) |

Implementation: [`src/speaker/discovery.rs`](../../src/speaker/discovery.rs).

## Request forms

Every path is a typed node, like `player:volume` or `settings:/mediaPlayer/mute`.

| Verb | Form | Notes |
|------|------|-------|
| Read a value | `GET /api/getData?path=<path>&roles=value` | Answers a one-element array with the value, or `{"error":{"message":…}}` |
| Read a folder | `GET /api/getRows?path=<path>&roles=@all&from=<n>&to=<m>` | Answers `{"roles":{…}, "rows":[…], "rowsCount":n}`. **`to` is inclusive**: `from=0&to=3` returns four rows. Fails (HTTP 500) on leaf nodes and unknown roots |
| Write / act | `POST /api/setData` with body `{"path":…,"role":"value"\|"activate","value":…}` | `role: "value"` writes a setting; `role: "activate"` runs a control. A JSON body with `error` means it failed |

Typed values are objects with a type tag: `{"type":"i32_","i32_":42}`, `{"type":"bool_","bool_":true}`. Other tags seen: `i64_`, `double_`, `string_`, `kefPhysicalSource`.

## Nodes we use

| Path | Verb | Value | Status |
|------|------|-------|--------|
| `player:player/data` | getData | Current player: state, track, stream description, allowed controls (below) | Verified |
| `player:player/data/playTime` | getData | `{"type":"i64_","i64_":<ms>}`: position in the current track | Verified |
| `player:volume` | getData / setData `value` | `i32_` 0–100 | Verified |
| `settings:/mediaPlayer/mute` | getData / setData `value` | `bool_` | Verified |
| `settings:/mediaPlayer/playMode` | getData / setData `value` | Repeat and shuffle in one setting (below) | Verified; a KEF on firmware 3.0 takes setData only signed on port 4430 |
| `player:player/control` | setData `activate` | Transport controls (below) | Verified |
| `settings:/kef/play/physicalSource` | getData / setData `value` | **KEF only.** `kefPhysicalSource`: the active input, which is also the power state (below) | Verified on LS60 |

## `player:player/data`

The fields we read (trimmed from [`muso_player_data_vtuner_radio_playing.json`](../../tests/fixtures/speakers/muso_player_data_vtuner_radio_playing.json)):

```json
{
  "state": "playing",
  "playId": { "systemMemberId": "<speaker uuid>", "timestamp": 545638249 },
  "trackRoles": {
    "title": "Radio Paradise - Main Mix",
    "icon": "https://…/2822.png",
    "type": "audio",
    "mediaData": { "metaData": { "serviceID": "VTuner", "live": true, "artist": "…", "album": "…" } }
  },
  "mediaRoles": {
    "type": "audio",
    "path": "vtuner:<base64>",
    "title": "Radio Paradise - Main Mix",
    "mediaData": { "metaData": { "serviceID": "VTuner", "live": true } }
  },
  "controls": { "next_": true, "previous": true, "seekTime": false, "seekTrack": true },
  "status": { "duration": -1 }
}
```

| Field | Meaning |
|-------|---------|
| `state` | `playing`, `paused`, `stopped`, or transitional (`transitioning`, `buffering`); re-read after ~300 ms until settled |
| `trackRoles` | What plays now: `title`, `icon` (cover URL), `mediaData.metaData` with `artist`, `album`, `serviceID`, `live`, `originalTrackNumber` |
| `mediaRoles` | The stream or item that was started. With a `path` it can be started again (see [Replaying a stream](#replaying-a-stream-or-playing-an-item)) |
| `mediaData.metaData.serviceID` | Where it comes from: `qobuz`, `spotify`, `airplay`, `googlecast`, `VTuner` (Naim radio), `airableRadios` (KEF radio), … |
| `mediaData.metaData.live` | `true` for internet radio: no pause, no seek |
| `controls` | Which `player:player/control` actions the current stream accepts. Missing or `false` means not allowed |
| `status.duration` | Track length in ms; `-1` or missing for live streams |
| `playId.timestamp` | Changes when a new stream starts: a cheap "is this still the same session" check |

States seen per source:

| Source | Playing | Stopped / paused |
|--------|---------|------------------|
| Qobuz Connect | Full track data, `controls.pause` and `seekTime` true | `paused` keeps the track |
| Speaker's own radio (vTuner, airable) | Full data, `live: true`, `controls.pause` false | After `stop`: `{"state":"stopped"}` with no track or `mediaRoles` at all |
| Google Cast | `serviceID: googlecast`, `mediaRoles.path` present | `paused` keeps the track |
| Standby (after waking) | | `stopped`, empty: there is no queue left to resume |

On a Naim, the radio station a stop cleared stays visible in [`/nowplaying`](naim.md#nowplaying) on port 15081.

## Transport: `player:player/control`

`POST /api/setData` with `{"path":"player:player/control","role":"activate","value":{"control":…}}`.

| `control` value | Effect | Status |
|-----------------|--------|--------|
| `{"control":"pause"}` | **Toggles** pause and resume. Sending it to a paused player resumes it | Verified (Mu-so, Qobuz Connect) |
| `{"control":"play"}` | Starts a **stopped** player. Does **not** resume a paused one. On an empty player (after standby, or radio after `stop`) it fails with "Directory is empty" | Verified |
| `{"control":"stop"}` | Stops. On live radio this clears the player data | Verified |
| `{"control":"seekTime","time":<ms>}` | Seek within the track; only when `controls.seekTime` is true | Verified (Mu-so, Qobuz Connect) |
| `{"control":"play","mediaRoles":<mediaRoles>}` | Starts that stream or item (see next section) | Verified |
| `{"control":"next_"}`, `{"control":"previous"}` | The names `controls` lists. On a Mu-so they answer 200 but **did nothing** on a Qobuz album started from `getRows`, so a Naim uses [`/nowplaying?cmd=next`](naim.md#nowplaying). On a KEF LS60 `next_` answers **HTTP 500 and stops** a Qobuz playlist, clearing the player | Verified (Mu-so 2026-11-18, LS60 2026-12-06) |
| `{"control":"next"}`, `{"control":"previous"}` | KEF: next / previous track of a Qobuz playlist. `previous` first restarts the track; sent again within a second or two, it goes back a track | Verified (LS60, 2026-12-06) |
| `{"control":"seekTrack", …}` | Listed in `controls`, but `trackNumber`, `index` and `track` parameters did nothing; the right form is unknown | Tried, unknown |

Reported by others: port-80 `play`, `next_` and `previous` end a Spotify Connect session, so Naim transport is better sent to port 15081.

Live radio lists no `pause` control. A Naim ignores the toggle; a KEF LS60 answers `pause` with **HTTP 500**. So "pause" on radio is a `stop`, and "play" restarts it (next section).

## Replaying a stream or playing an item

`play` with a `mediaRoles` object starts that stream. (Radio started from the Loxone App does not use this: it plays on the speaker's UPnP renderer, see [README.md](README.md#upnp-renderers) and [radio-cast.md](../radio-cast.md#where-a-station-plays).) The `mediaRoles` can come from:

- **A stopped live stream:** `player:player/data` `mediaRoles` read before the `stop`. Verified on an LS60 (airable radio) and a Mu-so (vTuner). This is how play restarts radio, how a radio station started from the speaker's app becomes a room favorite, and how radio comes back after a voice message.
- **A `getRows` row:** a row is itself a `mediaRoles` object (see [Browsing](#browsing-getrows)). Verified on the Mu-so for a Qobuz album and Qobuz tracks.
- **An airable radio station by its id (KEF):** a B&O Radio room favorite (`{"beoradio":{"stationId":…}}`) plays on a KEF from the station's own description: `getData` of `airable:https://<n>.airable.io/id/airable/radio/<id>` with `roles=@all` (an object, not the usual array) is sent as `mediaRoles`. A description built from the path alone (`type`, `path`, `audioType`, `mediaData.metaData`) is refused with HTTP 500. `<n>` comes from the KEF's `airable:` folder (its Qobuz or Radio row). B&O Radio uses the same airable ids ([beo.md](beo.md#what-the-audioserver-does)). Verified on the LS60 (2026-12-13, NPO Radio 2), after switching it to Wi-Fi as the backend does; on the TV input the play is refused too.

Not replayable:

- A **Google Cast** stream (`serviceID: googlecast`) has a `path`, but only its Cast sender can start it. Replaying is accepted and plays nothing, and `play` fails afterwards (LS60, 2026-11-15).
- **Qobuz Connect** from the Qobuz app has no `path`.

`mediaRoles.path` per source:

| Source | `path` |
|--------|--------|
| Naim radio (vTuner) | `vtuner:<base64>`: the base64 holds the station id, stream id and a `radioeu.naimaudio.com/api/ir/stationstream?id=…` URL |
| KEF radio (airable) | `airable:https://…airable.io/…` |
| Qobuz item (browsed, Naim) | `qobuz:/track?id=<id>`, `qobuz:/album?id=<id>`, `qobuz:/playlist?id=<id>` |
| Qobuz item (KEF, airable) | `airable:https://<n>.airable.io/id/qobuz/{track,album,playlist,artist}/<id>` |
| Qobuz from the Naim app | `playlists:pq/getitems` (the Naim play queue) |
| Qobuz Connect (Qobuz app) | none |

When a Qobuz item plays, `trackRoles.mediaData.activeResource.uri` holds a **signed stream URL with the account id**. Never store or log it.

## Browsing: `getRows`

Folder trees of the services the speaker is logged into. Checked on the Mu-so (2026-11-18) and the LS60 (2026-12-05); the two differ, see [Qobuz on a KEF](#qobuz-on-a-kef-airable). The tables below are the Naim's.

| Root | Result |
|------|--------|
| `qobuz:` | `roles.title` "Qobuz root", with rows: Discover (`qobuz:/featured/`), My Playlists (`qobuz:/user/playlists/`), Favourites (`qobuz:/user/favourites/`), Purchases (`qobuz:/user/purchases/`), Search (`qobuz:/search/node`, `type: "query"`). `roles.search` describes `qobuz:searchContainer` |
| `qobuz:/featured/` | Albums (`featured/albums`, 100), Artists (100), Playlists (`featured/playlists`, 1024) |
| `qobuz:/artist?id=<id>` | The artist's albums |
| `qobuz:/user/purchases/` | Tracks, Albums |
| `qobuz:/search/{artists,albums,tracks,playlists}?query=<text>` | Search results of that kind (`rowsCount` capped at 1000). `qobuz:/search/node?query=…` returns artists only; without a `query` the speaker answers HTTP 500 "Missing parameter" |
| `qobuz:/user/favourites/` | Tracks (`containerType: "playlist"`, playable as a whole), Albums, Artists |
| `playlists:pq/getitems` | The Naim play queue (filled by Naim favourites and the Naim app) |
| `vtuner:` | Empty, with `rowsRedirect: "vtuner:loginPage/55"` |
| `ui:`, `playlists:`, `airable:` | HTTP 500 (Mu-so; on the LS60 `ui:` and `airable:` answer, and `qobuz:` is HTTP 500) |

Row shape:

| Field | Meaning |
|-------|---------|
| `title`, `icon` | Display name and cover |
| `path` | `qobuz:/album?id=…`, `qobuz:/track?id=…`, … |
| `type` | `container` (open it with `getRows`) or `audio` (a track) |
| `containerType` | `none`, `playlist`, `search` |
| `containerPlayable` | `true` when the whole container can be played |
| `mediaData.metaData` | Artist, album, `serviceID` |

Row `path` forms: `qobuz:/album?id=…`, `qobuz:/playlist?id=…`, `qobuz:/track?id=…`, `qobuz:/artist?id=…` (`containerType: "person"`).

Playing (all via `play` + the row as `mediaRoles`, Mu-so 2026-11-18):

| Row | Result |
|-----|--------|
| Album | Plays from track 1; [`/nowplaying?cmd=next`/`prev`](naim.md#nowplaying) move through the album |
| Track inside an album | Plays that track only, as a one-track queue: `next` stays on it. To start a list at a track, see [Starting a track inside a playlist](#starting-a-track-inside-a-playlist-kef-and-naim) |
| Single track (e.g. favourite tracks) | Plays that track |

These plays do not show up in the Naim play queue (`playlists:pq/getitems`).

A minimal `mediaRoles` is enough for containers: `{"type":"container","path":"qobuz:/album?id=…","containerPlayable":true}` plays an album or playlist. A track needs more: `{"type":"audio","path":…}` alone stops the player; with `mediaData.metaData.prePlayPath` (`qobuz:/preplay?id=…`) and `serviceID: "qobuz"` it plays, but reports no title unless the `mediaRoles` carries `title` (Mu-so, 2026-11-18).

While a browsed item plays, `trackRoles.path` is the track (`qobuz:/track?id=…`) and `mediaRoles.path` the album or playlist that was started.

## KEF: input and power

`settings:/kef/play/physicalSource` (`kefPhysicalSource`) is the active input and the power state at once.

| Value | Meaning |
|-------|---------|
| `wifi` | Streaming (app, Qobuz, AirPlay, Cast, radio) |
| `optic`, `analog`, `tv`, `bluetooth`, … | Physical inputs. Names follow pykefcontrol; on our LS60 only `wifi`, `standby` and `powerOn` were checked |
| `standby` | Auto-standby |
| `powerOn` | Standby from the KEF app. The app shows standby while the source reads `powerOn` (LS60, verified) |

- **Standby:** write `standby`.
- **Wake:** select an input. Writing `powerOn` leaves an LS60 in its app-standby state; selecting an input (the last one seen, or `wifi`) wakes it.
- `powerOn` is also reported briefly while a KEF wakes up; it is not an input.
- **Playing a station or a service item from standby:** the audioserver wakes the KEF by selecting `wifi`, not the last input. Waking with the last input starts that input (often `tv`), and a `play` sent while the speaker starts up is lost. A KEF that is on another input is switched to `wifi` as well. After a wake, the `play` is sent again until the player leaves `stopped` (user report, LS60, 2026-11-21).

## Repeat and shuffle

`settings:/mediaPlayer/playMode` holds both: `{"type":"playerPlayMode","playerPlayMode":<mode>}` with `normal`, `repeatAll`, `repeatOne`, `shuffle`, `shuffleRepeatAll` or `shuffleRepeatOne` (the list is `settings:/mediaPlayer/playModes`). Changing one keeps the other, so a write starts from the last reading.

- **Mu-so:** read and written on port 80 (2026-12-06, also in standby).
- **LS60 (firmware 3.0.132):** read on port 80, but `setData` there answers **HTTP 401**. KEF's 3.0 release ("security enhancements to meet EU RED Directive cybersecurity requirements") moved some writes to an authenticated API on TLS port 4430. Verified 2026-12-06 with every mode and back to `normal` (`live_play_mode`).

## KEF: authenticated API (firmware 3.0)

A write port 80 refuses with HTTP 401 goes to `https://<speaker>:4430/api/setData` with the same JSON body and an `Authorization: HMAC_SHA256 …` header ([`kef_auth.rs`](../../src/speaker/kef_auth.rs), following [go-kef-w2](https://github.com/hilli/go-kef-w2) `kefw2/auth.go`, which recovered it from KEF Connect):

| Step | Request | Answer (LS60) |
|------|---------|---------------|
| Add the user, once | Unsigned `{"path":"webserver:addUser","role":"activate","value":{"name":<user>,"password":<password>,"title":""}}` | 200 `null`; again: 500 "given name already exists" |
| Signed write before the user exists | | 401 "Forbidden" |
| Signed write | `Authorization: HMAC_SHA256 base64(user).nonce_b64.timestamp_ms.signature` | 200 with `{"timestamp":…,"value":…}` |

The user is KEF Connect's fallback user (a fixed UUID); the password is `hex(md5("yek_" + user + "_user"))`. The signature: a random 6-byte nonce in base64 (`nonce`), that base64-encoded again (`nonce_b64`); key `sha256(nonce + password)`; HMAC-SHA256 over `user.nonce_b64.timestamp_ms.<full URL>.<body>`, in base64. The speaker's TLS certificate comes from KEF's own CA and is not checked. The device webpage's password (also new in 3.0) is not involved. Adding the user is the one change to the speaker; a factory reset presumably removes it.

## Volume

`player:volume` (`i32_`, 0–100). A muted speaker keeps its level; the Loxone App shows mute as volume 0, so raising the volume also writes `mute` false. Speakers report a new level a moment late: a second quick step must not start from the old reading.

## Music services on the speakers

What `getRows` shows (2026-12-05, read-only; the audioserver supports Qobuz only):

| Speaker | Path | Result |
|---------|------|--------|
| LS60 | `airable:` | Radio, Podcasts, TIDAL, Deezer, Qobuz, Amazon Music, HIGHRESAUDIO, Sony Select (`airable:https://<n>.airable.io/<service>`) |
| LS60 | `ui:` | The KEF app's menu: Presets, Recently Played, airable Radio and Podcasts, the music services "via airable", Huawei HiMusic, … |
| LS60, Mu-so | `spotify:` | Spotify Connect only: instructions, User, Resume Playback, Presets (empty), Log Out, library version. No catalogue to browse |
| Mu-so | `tidal:` | HTTP 500 "User is not logged in!" (a TIDAL tree once logged in, presumably like `qobuz:`) |
| Mu-so | `ui:`, `airable:` | HTTP 500 (do not exist) |

Spotify can only be played on these speakers from the Spotify app (Connect). Browsing it from the audioserver would need Spotify's own Web API with a Spotify login, which the audioserver does not have.

## airable radio search (KEF)

`getRows` of `airable:https://<n>.airable.io/airable/radios/search\?q\=%22<url-encoded query>%22` (backslashes as shown, as the KEF's Search form submits it) answers three filter folders (By Location, By Language, By Genre: `…/radios/filter/…`) and then the stations, each with `path` `airable:https://<n>.airable.io/id/airable/radio/<id>`, `title` and `icon`. LS60 (2026-12-13): "npo radio 2" and "radio paradise" answered in under half a second. The audioserver uses it for the airable section of the App's station search (`search_radio`); live check: `STREAM800_RADIO=<host> STREAM800_RADIO_QUERY="radio paradise" cargo test live_radio_search -- --ignored --nocapture` (reads only).

## Qobuz on a KEF (airable)

A KEF has no `qobuz:` tree (`getRows qobuz:` answers HTTP 500 "Node at path 'qobuz:' does not exist"). Its Qobuz is one of the airable services, with the speaker's own Qobuz login (LS60, 2026-12-05, read-only):

| Path | Result |
|------|--------|
| `airable:` | Radio, Podcasts, TIDAL, Deezer, Qobuz, …: `airable:https://<n>.airable.io/<service>`. `<n>` belongs to the speaker; never store it in fixtures |
| `airable:https://<n>.airable.io/qobuz` | Search, Discover, Playlists, Favorites (Albums, Tracks, Artists), Purchases |
| Rows | `id` `airable://qobuz/<kind>/<id>`, `path` `airable:https://<n>.airable.io/id/qobuz/<kind>/<id>`, with the same Qobuz ids as on the Naim. Albums and playlists have `containerPlayable: true`; artists do not |
| Track row | `type: "audio"`; `mediaData.metaData` has `prePlayPath` `airable:preplay\?serviceType\=qobuz&dataType\=track&objectId\=<id>` (with those backslashes), `contentPlayContextPath` `airable:playContext:https://<n>.airable.io/id/qobuz/track/<id>`, `playbackStateChangePath` `airable:statechange`; `mediaData.resources` holds account stream URLs (never store them) |

More of the tree (LS60, 2026-12-05, read-only):

| Path under `…/qobuz` | Result |
|------|--------|
| `/discover` | All Genres (`/discover/all`) and one folder per genre (`/genre/<id>`) |
| `/discover/all` | New Releases (`/releases`), Qobuz Playlists (`/playlists`), Streaming and Download charts, Selected by Qobuz, Selected by the Media |
| `/playlists` | The account's playlists |
| `/favorites/{albums,tracks,artists}` | Favourites |
| `/collection/{albums,tracks}` | Purchases |
| `…/id/qobuz/artist/<id>` | Albums (`/qobuz/artist/<id>/albums`), Top tracks, Similar artists |
| `/search` | `rowsRedirect` to a form (`airable:form<n>`: fields `:q`, `:t` with `all`/`tracks`/`albums`/`artists`/`playlists`, action `:submit`). Submitting answers the result path, which also works directly: `…/qobuz/search\?q\=%22<url-encoded query>%22&t\=<type>` (backslashes as shown; a plain `?q=` is ignored) |

A fresh track search took 2.3 s (the KEF asks airable's servers), so `getRows` gets an 8 s timeout instead of the client's 1.5 s.

The audioserver browses and plays Qobuz on a KEF by turning the `qobuz:/…` paths it uses for a Naim into the KEF's ([`qobuz::kef_browse_path`, `qobuz::kef_media`](../../src/qobuz.rs)): home folders to the table above (featured playlists → `/discover/all/playlists`, featured albums → `/discover/all/releases`, `user/playlists/` → `/playlists`, favourites, purchases), items by their Qobuz id, searches to the search path. The base comes from the `Qobuz` row of `airable:`, looked up once per speaker. KEF items get the same Loxone ids as Naim items (`qobuz:album:<id>`); other KEF folders get a `qobuz:folder:` id holding their airable path (only paths in the KEF's Qobuz tree are accepted back). Browsing goes through the speaker chosen on the admin page while it answers, else a Naim when one is not unreachable, else a KEF, so folder ids stay with the speaker kind that handed them out. An artist is a folder on a KEF (Albums, Top tracks, Similar artists) instead of its album list. A KEF Qobuz track's `trackRoles.path` is its airable path, read back as `qobuz:track:<id>`.

Verified on the LS60 (2026-12-05): a playlist played this way (`play` with `mediaRoles` `{"type":"container","containerPlayable":true,"path":"airable:…/id/qobuz/playlist/<id>"}`) starts its first track and reports it as playing, with `trackRoles.path` the track's airable path. A single track (`type: "audio"` with the airable `prePlayPath`, `contentPlayContextPath` and `playbackStateChangePath` above, without `resources`) plays too, and the speaker fills in its title and artist itself. Albums and artists are built the same way but not played yet. Live check: `STREAM800_QOBUZ=<host>:kef STREAM800_QOBUZ_ITEM=qobuz:album:<id> cargo test live_qobuz_play -- --ignored --nocapture`.

### Starting a track inside a playlist (KEF and Naim)

Verified on the LS60 and the Mu-so (2026-12-06), with the same Qobuz playlist of 60 tracks (on the Mu-so its path is `qobuz:/playlist?id=…`):

| Request (`player:player/control`, `activate`) | Result |
|------|--------|
| `{"control":"play","mediaRoles":<track row>}` (a track row taken from the playlist) | Plays that track alone: `mediaRoles.path` becomes the track, and `next` answers HTTP 500 |
| `{"control":"play","type":"itemInContainer","index":<n>,"mediaRoles":<playlist container>}` | Plays the playlist from position `n` (0-based); `next` / `previous` (on a Naim [`/nowplaying?cmd=next\|prev`](naim.md#nowplaying)) move through the playlist and `mediaRoles.path` stays the playlist. A `trackRoles` with the row at `n` is accepted but not needed |

The track rows' `context` is only a menu ("Add to Qobuz favorites", "Add to playlist"), and `contentPlayContextPath` points at the track alone, so neither says where the track sits in the list. `itemInContainer` is the form [go-kef-w2](https://github.com/hilli/go-kef-w2) uses to start its play queue (`playlists:pq/getitems`) at an index. Albums are not tried yet. The audioserver uses it on both for a track tapped inside a Qobuz album or playlist in the Loxone App (`StartTrack`): it reads the few rows around the App's position to find the track's index, and plays the list from the start when the track is not there.

### What plays from a list: the zone queue (KEF and Naim)

Neither speaker reports a queue or a position in one, but while it plays a Qobuz album or playlist the audioserver started, the list and the track are enough to build one. Verified on the LS60 and the Mu-so (2026-12-06) with a Qobuz playlist of 25 tracks (fixtures [`ls60_player_data_qobuz_playlist_playing.json`](../../tests/fixtures/speakers/ls60_player_data_qobuz_playlist_playing.json), [`muso_player_data_qobuz_playlist_playing.json`](../../tests/fixtures/speakers/muso_player_data_qobuz_playlist_playing.json)):

| What | Seen |
|------|------|
| `mediaRoles.path` | The list that was started (`airable:…/id/qobuz/playlist/<id>` on a KEF, `qobuz:/playlist?id=<id>` on a Naim), for as long as it plays |
| `trackRoles.path` | The playing track, exactly the `path` of one of the list's `getRows` rows (same Qobuz ids on both speakers) |
| `next` / `previous` | Follow the list's row order (0 → 1 → 2) |
| Row fields | `title`, `icon`, `mediaData.metaData.artist` / `album`; a KEF also gives each row's length (`mediaData.resources[0].duration`, ms), a Naim does not |
| Shuffle on | `next` plays rows in an order nothing reports (2 → 0 → 9 → 10 → 3 on the LS60, 14 → 10 → 5 on the Mu-so); the rows keep their list order, and `previous` steps back through the shuffled history. Setting shuffle is signed on a KEF ([authenticated API](#kef-authenticated-api-firmware-30)), plain on a Naim |
| Play queue (`playlists:pq/getitems`) | Empty on both for these plays (the Naim fills it only from its own app and favourites) |
| Qobuz Connect, a single track, radio | `mediaRoles` is the session (`Qobuz Connect`) or the item itself: no list |

The audioserver uses this as the zone's queue ([`zone_queue`](../../src/zone_queue.rs), see [web-ui-protocol.md § getqueue_result](../web-ui-protocol.md#appendix-getqueue_result)). Live check, while a speaker plays a Qobuz album or playlist started from the Loxone App: `STREAM800_QUEUE=<host>:kef|naim cargo test live_queue -- --ignored --nocapture`.

