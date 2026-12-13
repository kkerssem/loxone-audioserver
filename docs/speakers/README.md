# Speaker APIs

The local network APIs the audioserver uses to control speakers. They are all unofficial: what is written here comes from our own probes of real speakers and from other people's notes, and each page marks which is which. For the APIs the audioserver itself offers to Loxone, see [web-ui-protocol.md](../web-ui-protocol.md) (port 7091) and [miniserver-protocol.md](../miniserver-protocol.md) (port 7095).

| Speakers | API | Page | Backend |
|----------|-----|------|---------|
| KEF W2 (LS60 Wireless, LSX II, LS50 Wireless II), Naim Mu-so 2nd gen | StreamUnlimited, HTTP port 80 | [streamunlimited.md](streamunlimited.md) | `kef_stream800`, `naim_stream800` in [`stream800/`](../../src/speaker/stream800/) |
| Naim Mu-so 2nd gen | Naim REST, HTTP port 15081 | [naim.md](naim.md) | `naim_stream800` |
| Bang & Olufsen BeoLink / ASE (Beoplay M3, A6, M5, A9 2nd gen) | BeoNetRemote, HTTP port 8080 | [beo.md](beo.md) | `beo` in [`beo.rs`](../../src/speaker/beo.rs) |
| KEF first generation (LSX, LS50 Wireless) | Binary protocol on TCP 50001, UPnP MediaRenderer on 8080 | [kef-legacy.md](kef-legacy.md) | `kef_legacy` in [`kef_legacy.rs`](../../src/speaker/kef_legacy.rs) |

## Comparison

| | KEF W2 | Naim Mu-so 2 | B&O ASE | KEF LSX (1st gen) |
|--|--------|--------------|---------|-------------------|
| Discovery (mDNS) | `_sues800device._tcp` | `_sues800device._tcp` | `_beocore._tcp` | `_airplay._tcp` with `model=LSX`/`LS50W`, confirmed by TCP 50001 |
| Stable id | TXT `uuid` | TXT `uuid` | TXT `jid` | TXT `deviceid` (the MAC) |
| State | Poll `player:player/data` | Poll `player:player/data`, `/power` | Push: `/BeoNotify/Notifications` feed | Poll registers `30`/`25` on TCP 50001, plus UPnP `GetTransportInfo`/`GetPositionInfo` on Wi-Fi |
| Power | Input `standby` / select an input | `/power?system=lona\|on` | `powerManagement/standby` | Source register `30`: `+128` off; writing an input wakes it (about 10 s) |
| Pause | `pause` control (a toggle) | `pause` control (a toggle) | `Stream/Pause` press + release | UPnP `Pause` |
| Live radio pause (the speaker's own radio) | None: stop, then replay `mediaRoles` | None: stop, then `/nowplaying?cmd=play` | Real pause (`beoradio`) | — (no radio of its own) |
| Radio from the Loxone App (UPnP renderer) | UPnP `Stop`, then the stream again | UPnP `Stop`, then the stream again | UPnP `Stop`, then the stream again | None (HTTP 500): UPnP `Stop`, then `Play` (or the stream again after standby) |
| Next / previous | `player:player/control` `next` / `previous` (not `next_`) | `/nowplaying?cmd=next\|prev` | Not used | Register `31` (`130`/`131`); not used |
| Seek | `seekTime` control (checked on Naim only) | `seekTime` control | Not used | Not used (live radio only) |
| Volume | `player:volume` 0–100 | `player:volume` 0–100 | `Level` 0–90, ignored while paused | Register `25` 0–100, `+128` muted |
| Browse a music service | `getRows` `airable:` (Qobuz under airable; browsed by the audioserver) | `getRows` `qobuz:` | Not known | None: plays stream URLs the audioserver sends (UPnP `SetAVTransportURI`) |
| Quirks | `pause` on radio is HTTP 500; app standby reads `powerOn` | `play` does not resume a paused player | HTTP server stalls for seconds | One 50001 client at a time (the KEF Control app too); no HTTPS (relayed); chunked FLAC fails |

## Shared lessons

- **Pause is often a toggle.** Read the state first and only send it when it moves the player the right way; a second pause shortly after the first must not undo it.
- **Live radio has no pause on StreamUnlimited or the KEF LSX.** The audioserver stops it and replays it on play. Radio started from the Loxone App plays on the UPnP renderer of every speaker, and is stopped and replayed the same way on all four.
- **A Cast stream can't be restarted by anyone but its Cast sender**, on any of these platforms.
- **A sleeping speaker forgets what it played.** In standby it reports an empty player, and after waking `play` has nothing to start. The audioserver keeps the zone's last station or Qobuz item in `audioserver-config.json` (`players[].last_played`, with the speaker's `mediaRoles`). While the speaker sleeps, the zone shows that item instead of "No Music Selected", and Play wakes the speaker and plays it again (KEF and Naim).
- **Speakers report changes late.** After a volume step or a toggle, take the commanded value as current for a few seconds.
- **Never log or commit** stream URLs (Qobuz URLs are signed with the account id), account names, serials, MAC or home network addresses. Sanitize captures before adding them to [`tests/fixtures/speakers/`](../../tests/fixtures/speakers/).

## UPnP renderers

All four speakers announce a UPnP MediaRenderer (SSDP `urn:schemas-upnp-org:device:MediaRenderer:1`) with AVTransport, RenderingControl and ConnectionManager: the LS60, Mu-so and Beoplay M3 on GUPnP, the LSX on KEF's own KnOS stack. The audioserver plays radio from the Loxone App through them, with Google Cast as the fallback for what a renderer cannot play ([radio-cast.md](../radio-cast.md#where-a-station-plays)). Probed 2026-12-05 by sending `SetAVTransportURI` + `Play` and watching `GetTransportInfo` for 8 s:

| Stream | Mu-so | Beoplay M3 | LSX | LS60 |
|--------|-------|------------|-----|------|
| Formats in `GetProtocolInfo` (http-get) | 76 | 68 | 28 | 82 |
| MP3, HTTP | Plays | Plays | Plays | Radio Paradise direct: connection closed on `SetAVTransportURI`. The same stream through our relay: plays |
| MP3, HTTPS | Plays | Plays | No: "Invalid Args Value" | Direct: connection closed; through the relay not tried |
| AAC, HTTPS (`audio/aac`) | Plays | No: "Illegal MIME-type" | No (HTTPS) | Direct: connection closed |
| HLS (`.m3u8`) | No: "Illegal MIME-type" | No: "Illegal MIME-type" | Not tried | Direct: connection closed |
| Ogg FLAC (Radio Paradise `/flac`) | Plays | No: "Illegal MIME-type" | No: never starts | Direct: connection closed |
| FLAC sent chunked | No: stays `TRANSITIONING` | Not tried | No: `ERROR_OCCURRED` | Not tried |
| FLAC served as `audio/x-flac` | | Plays (refused as `audio/flac`) | | |
| FLAC from a LAN web server, with and without a length | | | | Plays (it sends `HEAD`, then `GET`) |

What this shows:
- **The renderers differ a lot**, and `GetProtocolInfo` is a first filter, not a promise: the LSX lists `audio/ogg` and still cannot play Ogg FLAC.
- **The Beoplay M3 checks the `Content-Type` the stream's server sends** against its list and ignores the MIME type in the DIDL: the same FLAC file is refused as `audio/flac` and plays as `audio/x-flac`. Its list has `audio/x-flac`, ADTS / MP4 AAC, MP3, WAV and AIFF, no Ogg and no playlists. A relay that sets an accepted `Content-Type` could open more streams to it.
- **No renderer takes HLS**; Cast does.
- **Chunked FLAC fails on the Mu-so too**, so relays answer without chunking ([kef-legacy.md](kef-legacy.md)).
- **The LS60's renderer (Rygel) works, but not with the internet radio URLs tried directly.** For Radio Paradise and Apple's HLS test stream it closes the connection on `SetAVTransportURI` (with and without DIDL), while a FLAC file or a length-less FLAC stream from a LAN web server plays, and so does Radio Paradise's MP3 stream through the audioserver's relay (`/cors-proxy/stream`). It checks a URL with `HEAD` before playing. Why the direct radio URLs fail (their server's answer, or fetching from the internet itself) is not known yet; through the relay it plays. Reviews mention DLNA from JRiver working on the LS60.
- **Compared with Cast**: Cast takes HTTPS and HLS on every Cast speaker and says when another app takes over, but needs a separate device id per zone (`cast_device_id`). A UPnP renderer is on the speaker's own address, so it could be matched to the zone's speaker automatically, and it could carry voice messages to the LSX, which has no Cast (untested). The Beoplay M3 has Cast as well (`googlecast` is among its sources).

### Playing through a renderer: what else the speakers report (2026-12-05)

- **The speaker's own API shows a UPnP stream:**
  - The Mu-so's `player:player/data` reports `state: playing`, `serviceID: UPnP`, our DIDL title and cover in `trackRoles`, the stream URL in `trackRoles.mediaData.activeResource.uri` and the stream's own station name in `metaData.organization`. It is marked `audioType: musicTrack`, not live ([fixture](../../tests/fixtures/speakers/muso_player_data_upnp_playing.json)).
  - The LS60 reports the same (`serviceID: UPnP`, our title and cover, `organization`), but **without the stream URL** (no `activeResource.uri`), and its `mediaRoles.title` reads "UPnP Renderer" ([fixture](../../tests/fixtures/speakers/ls60_player_data_upnp_playing.json)). So a backend recognises its own stream by the DIDL title it sent, not by URL, and does not take `mediaRoles.title` as the station.
  - The Beoplay M3's notification feed switches the source to `dlna:<jid>` ("Music stream", `DLNA_DMR`), and `NOW_PLAYING_STORED_MUSIC` carries our DIDL title and cover ([fixture](../../tests/fixtures/speakers/beo_notifications_dlna_playing.txt)).
  - So a backend recognises its own stream (by its title) in the normal status and only adds what makes it live radio (station, audiopath).
- **The M3 does not always answer SSDP** (it missed eight searches in a row), while its renderer kept answering at the description URL found earlier: remember a renderer's last address and search only when that fails.
- **The M3 plays what its `Content-Type` list accepts:** Radio Paradise's AAC stream, refused as `audio/aac`, plays when relayed as `audio/vnd.dlna.adts`.
- **A voice message (WAV) plays and its end can be seen** (`STOPPED` after `PLAYING`):

  | WAV | Mu-so | Beoplay M3 | LS60 |
  |-----|-------|------------|------|
  | 44.1 kHz mono / stereo | Plays; `STOPPED` 1.3 s after the end | Plays (mono tried); `STOPPED` about 6 s after the end | Plays (mono tried); `STOPPED` at the end |
  | 16 kHz mono | Stays `TRANSITIONING` | Plays | Plays; `STOPPED` at the end |
  | 22.05 kHz mono | Stays `TRANSITIONING` | Not tried | Not tried |

  The Mu-so needs 44.1 kHz (its list has PCM at 44.1 and 48 kHz only), so a message recorded at another rate is converted before it is sent there.
- **The LS60 plays radio through our relay** (`PLAYING` 0.5 s after `Play`) once woken into its Wi-Fi input, and voice WAVs from a LAN server directly.

## Checking a real speaker

Read-only status check from a terminal with local-network access:

```bash
STREAM800_LIVE=<ip>:kef cargo test live_status -- --ignored --nocapture
```

(`:naim` for a Mu-so.)
