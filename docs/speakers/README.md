# Speaker APIs

The local network APIs the audioserver uses to control speakers. They are all unofficial: what is written here comes from our own probes of real speakers and from other people's notes, and each page marks which is which. For the APIs the audioserver itself offers to Loxone, see [web-ui-protocol.md](../web-ui-protocol.md) (port 7091) and [miniserver-protocol.md](../miniserver-protocol.md) (port 7095).

| Speakers | API | Page | Backend |
|----------|-----|------|---------|
| KEF W2 (LS60 Wireless, LSX II, LS50 Wireless II), Naim Mu-so 2nd gen | StreamUnlimited, HTTP port 80 | [streamunlimited.md](streamunlimited.md) | `kef_stream800`, `naim_stream800` in [`stream800.rs`](../../src/speaker/stream800.rs) |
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
| Live radio pause | None: stop, then replay `mediaRoles` | None: stop, then `/nowplaying?cmd=play` | Real pause (`beoradio`) | None (HTTP 500): UPnP `Stop`, then `Play` (or the stream again after standby) |
| Next / previous | Untested | `/nowplaying?cmd=next\|prev` | Not used | Register `31` (`130`/`131`); not used |
| Seek | `seekTime` control (checked on Naim only) | `seekTime` control | Not used | Not used (live radio only) |
| Volume | `player:volume` 0–100 | `player:volume` 0–100 | `Level` 0–90, ignored while paused | Register `25` 0–100, `+128` muted |
| Browse a music service | `getRows` `airable:` (Qobuz under airable; browsed by the audioserver) | `getRows` `qobuz:` | Not known | None: plays stream URLs the audioserver sends (UPnP `SetAVTransportURI`) |
| Quirks | `pause` on radio is HTTP 500; app standby reads `powerOn` | `play` does not resume a paused player | HTTP server stalls for seconds | One 50001 client at a time (the KEF Control app too); no HTTPS (relayed); chunked FLAC fails |

## Shared lessons

- **Pause is often a toggle.** Read the state first and only send it when it moves the player the right way; a second pause shortly after the first must not undo it.
- **Live radio has no pause on StreamUnlimited or the KEF LSX.** The audioserver stops it and replays it on play.
- **A Cast stream can't be restarted by anyone but its Cast sender**, on any of these platforms.
- **A sleeping speaker forgets what it played.** In standby it reports an empty player, and after waking `play` has nothing to start. The audioserver keeps the zone's last station or Qobuz item in `audioserver-config.json` (`players[].last_played`, with the speaker's `mediaRoles`). While the speaker sleeps, the zone shows that item instead of "No Music Selected", and Play wakes the speaker and plays it again (KEF and Naim).
- **Speakers report changes late.** After a volume step or a toggle, take the commanded value as current for a few seconds.
- **Never log or commit** stream URLs (Qobuz URLs are signed with the account id), account names, serials, MAC or home network addresses. Sanitize captures before adding them to [`tests/fixtures/speakers/`](../../tests/fixtures/speakers/).

## Checking a real speaker

Read-only status check from a terminal with local-network access:

```bash
STREAM800_LIVE=<ip>:kef cargo test live_status -- --ignored --nocapture
```

(`:naim` for a Mu-so.)
