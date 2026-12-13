# Bang & Olufsen BeoNetRemote API (BeoLink / ASE)

B&O speakers on the BeoLink / ASE platform (Beoplay M3; the A6, M5 and A9 2nd generation use the same API) are controlled over HTTP on **port 8080**, the "BeoNetRemote" API. It is unofficial; our checks were on a **Beoplay M3**, software 6.5, in November 2026.

Implementation: [`src/speaker/beo.rs`](../../src/speaker/beo.rs). Fixtures: [`tests/fixtures/speakers/beoplay_m3_notify_*.jsonl`](../../tests/fixtures/speakers/) and [`beo_notifications_dlna_playing.txt`](../../tests/fixtures/speakers/beo_notifications_dlna_playing.txt) (raw notification feeds).

## Discovery

mDNS service `_beocore._tcp`. TXT `name` (the speaker name) and `jid`, the stable id: `<type>.<item>.<serial>@products.bang-olufsen.com`. The control API is on port 8080 of the same host. Implementation: [`src/speaker/discovery.rs`](../../src/speaker/discovery.rs).

## Endpoints we use

| Endpoint | What it does | Status |
|----------|--------------|--------|
| `GET /BeoNotify/Notifications` | Long-poll feed of state changes (below) | Verified |
| `POST /BeoZone/Zone/Stream/Play`, then `POST …/Play/Release` | Play. A press is two requests: press, then release | Verified |
| `POST /BeoZone/Zone/Stream/Pause`, then `…/Pause/Release` | Pause. The speaker's own radio (`beoradio`) really pauses and resumes; on a Cast stream pause ends the stream | Verified |
| `PUT /BeoZone/Zone/Sound/Volume/Speaker/Level` `{"level":n}` | Volume, in the speaker's range (0–90 on the M3, from the feed). **Ignored while paused**: answers 200 and keeps its level, so the audioserver reports a volume change while paused as failed | Verified |
| `PUT /BeoZone/Zone/Sound/Volume/Speaker/Muted` `{"muted":false}` | Unmute | Used, not checked separately |
| `GET /BeoDevice/powerManagement/standby` | `{"standby":{"powerState":"on"\|"standby"}}` | Verified |
| `PUT /BeoDevice/powerManagement/standby` `{"standby":{"powerState":"on"\|"standby"}}` | Wake / standby. The API stays up in standby; waking resets the volume to the speaker's default level | Verified |
| `POST /BeoZone/Zone/ActiveSources` `{"primaryExperience":{"source":{"id":"<source id>"}}}` | Select a source, e.g. `beoradio:<jid>` to bring the radio back after a voice message; then press Play | Used, not checked separately |
| `POST /BeoZone/Zone/ActiveSources` `{"primaryExperience":{"source":{"id":"beoradio:<jid>"}},"contentId":"<stationId>"}` | Plays that B&O Radio station (the `stationId` from `NOW_PLAYING_NET_RADIO`), also one not among the speaker's favourites. Starts playing from pause, from another source and from standby (the speaker wakes itself); no Play press needed. From a [Home Assistant forum post](https://community.home-assistant.io/t/beolink-bang-olufsen/57192?page=12) (A9 2nd gen) | Verified (2026-12-13) |
| `GET /BeoDevice` | `beoDevice.productId` (`typeNumber`, `itemNumber`, `serialNumber`): the `jid` is `<type>.<item>.<serial>@products.bang-olufsen.com`. Also software version and MAC | Verified |
| `GET /BeoContent/radio/netRadioProfile/favoriteList/{favorite,presetDefault}/favoriteListStation` | The B&O Radio favourites and presets in order, each with `station.beoradio.stationId`, `name` and `image[]` | Verified; not used |
| `POST /BeoZone/Zone/Stream/Forward` / `Backward`, then `…/Release` | On B&O Radio: the next / previous station of the favourites list | Verified; not used |
| `POST /BeoZone/Zone/Digits` `{"digits":n}` | On B&O Radio: favourite *n*, counting from 1 | Verified; not used |
| `POST /BeoZone/Zone/PlayQueue?instantplay` with `station.beoradio.stationId` | HTTP 403 "PQ with id radio doesn't exist!": the play queue takes stations from Deezer only (`supportedItems`) | Verified (refused) |

**Stalls:** the HTTP server sometimes takes several seconds to answer, and the request still takes effect. Send commands one at a time with a long timeout (we use 12 s per request); cancelling early would drop the Release half of a press.

## Notification feed

`GET /BeoNotify/Notifications` keeps the connection open and streams JSON objects separated by blank lines. It starts with a snapshot (current source, now playing, progress, volume) and then sends changes. The feed can go quiet without closing: we reconnect after 90 s of silence.

```json
{"notification":{"timestamp":"2026-11-15T11:38:19.186859","type":"NOW_PLAYING_NET_RADIO","kind":"playing","data":{…}}}
```

| `type` | `data` fields we read | Meaning |
|--------|-----------------------|---------|
| `SOURCE` | `primary` (source id), `primaryExperience.source.id`, `.friendlyName`, `.sourceType.type`, `primaryExperience.state` | Active source. An empty `data` (`{}`) means none: after standby |
| `SOURCE_EXPERIENCE_CHANGED` | same as `SOURCE` | Source change; one without a source id is ignored |
| `NOW_PLAYING_NET_RADIO` | `name` (station), `liveDescription` (current song), `image[]` (`url`, `size`), `stationId`, `genre`, `country` | Radio playing |
| `NOW_PLAYING_STORED_MUSIC` | `name`, `artist`, `album`, `duration` (s; 0 for a stream), `trackImage[]`, `albumImage[]`, `playQueueItemId`, `originalSource` | Track or stream, also Cast (`playQueueItemId: "googlecast"`) |
| `NOW_PLAYING_ENDED` | | Playback ended: stopped |
| `PROGRESS_INFORMATION` | `state` (`play`, `pause`, `stop`), `position`, `playQueueItemId` | Play state and position. `position` is in seconds, but larger than the track (so milliseconds) on some sources |
| `VOLUME` | `speaker.level`, `speaker.muted`, `speaker.range.minimum` / `.maximum` | Volume and its range |
| `SHUTDOWN` | `reason` (`standby`) | Going to standby |

The source's `_capabilities.supportedNotifications` also lists `PLAY_QUEUE_CHANGED` and `STREAMING_STATUS`, which we don't use.

The feed reports going to standby (`SHUTDOWN`) but not every wake. While the last state says standby, we ask `GET /BeoDevice/powerManagement/standby`.

## Source ids

A source id is `<source>:<jid>`. Seen: `beoradio` (B&O Radio, the built-in internet radio), `googlecast`, `dlna` ("Music stream": what plays on the UPnP renderer, with the DIDL title that was sent). Our code also maps `radio`, `tunein` and `spotify`, which follow other people's notes.

Only `beoradio` can be selected again with `ActiveSources` and resumed. A Cast stream can only be started again by its Cast sender.

## What the audioserver does

- **Status** comes from the feed; while the last state says standby, `GET /BeoDevice/powerManagement/standby` is asked.
- **Volume:** Loxone's 0–100 is scaled to the speaker's range (0–90). Because the ranges differ, one Loxone step can round back to the same speaker level (36 → 35 is 32 → 32), so a step always moves the speaker at least one level ([`step_level`](../../src/speaker/beo.rs)). A level above 0 on a muted speaker also unmutes it.
- **Radio from the Loxone App** (TuneIn, custom streams) plays on the speaker's UPnP MediaRenderer, not through `beoradio` ([radio-cast.md](../radio-cast.md#where-a-station-plays)). The speaker is woken first if it is in standby. The stream always goes through the relay at `/cors-proxy/stream/beo`, because the M3 checks the stream's `Content-Type` against its own list (`audio/x-flac`, `audio/vnd.dlna.adts`). While it plays, the speaker reports source `dlna`, and the zone shows the station when the title matches the one sent.
- **Pause and play:** on that radio, Pause sends UPnP `Stop` and Play starts the stream again. On other sources they are `Stream/Pause` and `Stream/Play` presses; `beoradio` really pauses.
- **Voice messages** play through Cast. Afterwards the speaker goes back to what it played: our Loxone radio is started again on the renderer; its own radio (`beoradio`) is selected again with `ActiveSources` and played. A Cast stream is not resumed.
- **Room favorites of B&O Radio:** while B&O Radio plays, the zone reports the audiopath `speaker:radio:<crc32 of beoradio:<stationId>>` and keeps `{"beoradio":{"stationId":…}}` as the favorite's `speaker_media`. The favorite plays with `ActiveSources` + `contentId`, on any B&O speaker. The `jid` comes from the active source, else from `GET /BeoDevice`. Verified on a Beoplay M3 from the Loxone App (2026-12-13): the favorite is saved and plays. B&O Radio is airable: a station has the same `stationId` as on a KEF (`airable:https://<n>.airable.io/id/airable/radio/<id>`; Radio Paradise Main Mix and NPO Radio 2 compared on an LS60 and the M3, 2026-12-13). So a KEF radio favorite plays here with the id from its path, and a B&O Radio favorite plays on a KEF ([streamunlimited.md](streamunlimited.md#replaying-a-stream-or-playing-an-item)).
- **Standby** (Off from Loxone) forgets the Loxone radio and the source kept for a voice message.
