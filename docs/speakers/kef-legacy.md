# KEF first generation (LSX, LS50 Wireless)

The first-generation KEF wireless speakers have no Google Cast and no StreamUnlimited API. They offer two local APIs, and the audioserver uses both:
- the binary control protocol on **TCP 50001**, the one the KEF Control app uses
- a **UPnP MediaRenderer** on port 8080

Our checks were on a **KEF LSX** (AirPlay `fv=p20.5202205110…`) in December 2026. The control protocol comes from [aiokef](https://github.com/basnijholt/aiokef); what we confirmed on the LSX is marked **Verified**.

Implementation: [`src/speaker/kef_legacy.rs`](../../src/speaker/kef_legacy.rs) (`kef_legacy`). Fixture: [`lsx_upnp_position_playing.xml`](../../tests/fixtures/speakers/lsx_upnp_position_playing.xml).

## Discovery

The speakers advertise only `_airplay._tcp`, with TXT `manufacturer=KEF`, `model=LSX` or `LS50W`, and `deviceid=<MAC>` (the stable id). Discovery confirms a speaker by opening TCP 50001. The UPnP renderer also answers SSDP (`urn:schemas-upnp-org:device:MediaRenderer:1`, server `KnOS/3.2 UPnP/1.0 DMP/3.5`), but the audioserver does not use SSDP: port 8080 on the same host is enough.

## Control protocol (TCP 50001)

| Message | Bytes | Reply | Status |
|---------|-------|-------|--------|
| Read a register | `47 <reg> 80` | `52 <reg> 81 <value> <checksum>` | Verified |
| Write a register | `53 <reg> 81 <value>` | `52 11 ff` | Verified |

| Register | Value | Status |
|----------|-------|--------|
| `30` source | Low nibble: input (Wi-Fi `2`, Bluetooth `9` / `15`, Aux `10`, Optical `11`, USB `12`). `+16` / `+32`: standby timer 60 min / never (none: 20 min). `+64`: speakers swapped (R/L). `+128`: off (standby) | Verified for Wi-Fi, R/L, on/off |
| `25` volume | 0–100; `+128` muted | Verified (read) |
| `31` transport | Read: `128` paused, `129` playing, `132` stopped. Write `129` play/pause, `130` next, `131` previous | Read verified; not used |

- **One client at a time.** A second connection is refused while one is open (Verified). The KEF Control app needs that slot too, so the audioserver opens a connection per burst of requests and closes it right away. It retries a refused connect for up to 3 s.
- **Connecting takes about 0.02 s and a request about 0.05–0.1 s, but after a connection is closed the port refuses a new one for about 0.13 s** (Verified, 2026-12-05). Back-to-back bursts therefore retry the connect every 50 ms; with the 300 ms pause used earlier a volume step plus its status poll took about 1.1 s, now about 0.5 s.
- **Volume presses are merged**: steps still waiting while one is being sent go out as one (the last level), for every speaker ([`merge_volume_steps`](../../src/speaker/manager.rs)), so quick presses in the Loxone App no longer queue up seconds of writes.
- **Standby and wake.** Writing the off bit puts the speaker in standby after about 10 s. Writing the source byte without it (any input) wakes it after about 10 s. The speaker answers on 50001, and UPnP stays up, while in standby (Verified). Keep the timer and R/L bits when writing.

## UPnP MediaRenderer (port 8080)

Description: `GET :8080/description.xml`. Control URLs: `/AVTransport/ctrl`, `/RenderingControl/ctrl`, `/ConnectionManager/ctrl`, plus Tencent's `QPlay`.

| Action | Behaviour | Status |
|--------|-----------|--------|
| `SetAVTransportURI` + `Play` | Plays an HTTP stream (MP3 live radio checked) within about 1.5 s | Verified |
| `SetAVTransportURI` with an **HTTPS** URL | HTTP 500 "Invalid Args Value": the LSX cannot fetch HTTPS. The same stream relayed as plain (chunked) HTTP plays | Verified |
| FLAC | Plays 16-bit/44.1 kHz and 24-bit/96 kHz, as a file and as an endless stream (length unknown, ends when the connection closes; also with an HTTP/1.0 status line). A FLAC stream sent **chunked** fails with `ERROR_OCCURRED`; chunked MP3 plays | Verified with test tones |
| **Ogg FLAC** (`application/ogg`, e.g. Radio Paradise's `/flac` stream) | Never starts: `ERROR_OCCURRED` or stays `STOPPED`, whatever MIME type the DIDL gives (`audio/mpeg`, `application/ogg`, `audio/flac`). The same audio repackaged as plain FLAC plays | Verified (2026-12-05) |
| URL with a `&` | The speaker drops what follows the first `&`: `cors-proxy?url=…&id=stream` arrived without `id`. Relay URLs carry a single parameter | Verified (2026-12-05) |
| `GetTransportInfo` | `PLAYING`, `STOPPED`, `NO_MEDIA_PRESENT`; `ERROR_OCCURRED` when the stream refused it (HTTP 403 from the radio server). Briefly `TRANSITIONING` for a stream it then cannot play | Verified |
| `GetPositionInfo` | Running `RelTime`; `TrackDuration` (none for live radio); `TrackMetaData` echoes the DIDL-Lite sent with the URL as it was sent: our radio sends a title only (the stream's own song titles do not show), another app its title, artist, album and `upnp:albumArtURI` ([`lsx_upnp_position_qobuz_proxy.xml`](../../tests/fixtures/speakers/lsx_upnp_position_qobuz_proxy.xml): a Qobuz track from [qobuz-proxy](https://github.com/leolobato/qobuz-proxy)) | Verified |
| `Pause` on live radio | HTTP 500 "Action Failed"; keeps playing | Verified |
| `Play` after a refused `Pause` | Restarts the stream | Verified |
| `Stop` | `STOPPED`; the URI stays set | Verified |
| `GetVolume` (RenderingControl) | Same level as register `25` | Verified |

Other apps use the renderer too: Roon had left its own `NextURI` (a FLAC URL) on it.

## What the audioserver does

- **Status:** registers `30` and `25` in one burst give power, input, volume and mute. On Wi-Fi, `GetTransportInfo` and `GetPositionInfo` give the transport state and title; for a stream another app started, also artist, album, cover and duration from its DIDL-Lite.
- **Radio:** a TuneIn or custom station, or a URL, plays on the speaker itself, as on the other speakers ([radio-cast.md](../radio-cast.md#where-a-station-plays)):
  1. The station is resolved to a fresh stream URL. It goes through our own relay, `http://<audioserver>:7091/cors-proxy/stream/<signature>?url=<encoded>`, when it is HTTPS (most TuneIn streams; the LSX cannot fetch HTTPS) or Ogg FLAC (read from the stream's first bytes). The relay:
     - answers the Icecast way (HTTP/1.0, no chunking, the body ends when the connection closes), because the LSX refuses a chunked FLAC stream;
     - repackages Ogg FLAC as plain FLAC ([`ogg_flac.rs`](../../src/ogg_flac.rs)): the FLAC frames pass unchanged, so it stays lossless. A chained Ogg stream (a new logical stream per song) keeps only the first song's headers.

     Other plain HTTP streams (MP3, AAC, plain FLAC) are fetched by the speaker directly.
  2. The speaker is woken into Wi-Fi.
  3. `SetAVTransportURI` + `Play` are sent, again while the woken speaker has not started.
  4. If the transport does not reach `PLAYING` within 8 s, a warning is logged ("kef speaker did not start the stream; its format may not be supported"): the speaker accepts any URL and fails silently.

  The zone shows the station's name and cover. Its audiopath stays `tunein:station:…`, so room favorites, the last played item and Play from standby work as for Cast radio.
- **Pause** on that radio sends `Stop`. The zone shows it as paused, and Play restarts it. After standby, Play loads the stream again.
- **Pause** on a track another app sent (a Qobuz Connect bridge, told apart from our radio by the DIDL title in `GetPositionInfo`) sends `Pause`, so Play resumes it where it was: a `Stop` would drop its position (Play then starts it over) and show "No music selected". If the speaker refuses that `Pause` (another app's live stream), it is stopped.
- **Not yet:** voice messages, and showing what the KEF Stream app, AirPlay or Spotify plays. Those don't go through this UPnP renderer as far as we know; this is unchecked.
