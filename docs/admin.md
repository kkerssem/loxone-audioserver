# Admin web page

A small web page for checking the audioserver and choosing which speaker and Cast device play each Loxone zone, like the web interface of a hardware Loxone Audioserver.

- **Address:** `http://<audioserver>/` (port 80, where the Loxone App's "Admin interface" link points on a hardware Audioserver), and also `http://<audioserver>:7091/admin/`.
- **Port:** `AUDIOSERVER_ADMIN_PORT` / `--admin-port` (default 80). `0` serves the page on 7091 only. If the port cannot be bound (taken, or no permission outside a container), the log says so and the page stays reachable on 7091.
- **Login:** set `AUDIOSERVER_ADMIN_PASSWORD` / `--admin-password` to require HTTP Basic auth as user `admin`. Without it the page is open to everyone on the LAN, and the General tab says so. A hardware Audioserver checks a Miniserver admin user instead; that is not available here. The daemon logs a warning at startup when no password is set.
- **Web pages are refused:** the page answers only to a `Host` that is an IP address, a name without dots, a local domain (`.local`, `.lan`, `.home`, `.internal`, `.home.arpa`, `.localdomain`, `.fritz.box`; a trailing dot is ignored) or the configured hostname / public host, so a web page that rebinds its internet name to this address gets `403`. A change (`PUT`/`POST`) whose `Origin` is not this page's own origin (scheme, host and port) is refused too, so a page served on 7091 cannot post to the admin page on 80, nor the other way round. Reaching the page through a reverse proxy under an internet name needs the proxy to pass the original `Host`, or `--public-host` set to that name.

Code: [`src/admin/`](../src/admin/) (router, handlers, embedded [`page.html`](../src/admin/page.html)), coordinator side in [`src/coordinator/admin.rs`](../src/coordinator/admin.rs).

## Tabs

| Tab | Shows / does |
|-----|--------------|
| **General** | Name, serial, version (and commit), uptime, hostname, address, Miniserver serial and whether it is paired, when the Miniserver last sent its configuration (this run), whether the page has a login, and the same problem list as the App's Diagnosis |
| **Zones** | A card per Loxone zone: cover, title, source, progress and [streaming rate](#streaming-rate) of what plays, and the speaker (product type, brand, address). **Change speaker** opens the **speaker** list (discovered speakers, those not used by a zone first; or a manual address and type for a speaker mDNS cannot see) and, under **Advanced**, the **Cast device** (radio the speaker cannot play itself, voice messages). **Save** applies it at once: the speaker poll is rebound, and Cast radio playing on a device the zone no longer uses is stopped. |
| **Music** | The music services the Loxone App offers, each with an on/off switch and what plays from it now, with its rooms; one **Save** for both appears after a change. **Qobuz**: also the speaker its menus and search come from (Automatic, or a Naim or KEF W2 speaker a zone uses). A Qobuz account plays one stream at a time, so rooms with the same Qobuz track are shown as one stream |
| **Network** | Interface, MAC, link, IP address, subnet mask, gateway and DNS as the audioserver sees them (from `/proc` and `/sys` on Linux; empty elsewhere), the ports in use, and every speaker and Cast device found with its address and zone. Read-only: the IP setup belongs to the router or container host |
| **Actions** | Search for speakers and Cast devices; check for updates; show or download the last 2000 log lines; restart; unpair; factory reset |

### Streaming rate

What the zone's speaker or the station's directory says ([`src/speaker/quality.rs`](../src/speaker/quality.rs)); otherwise the card says "Streaming rate not reported":

| Plays | Shown | From |
|-------|-------|------|
| UPnP on a Naim or KEF W2, including our radio | Codec, bitrate or bit depth, sample rate | `activeResource` in the player data |
| Qobuz on a Naim | FLAC or MP3 with the format's highest sample rate ("up to 96 kHz") | `format=` in `contentStateChangePath` (Qobuz format ids 5, 6, 7, 27; only 7 seen on a speaker) |
| Qobuz on a KEF W2 | "Hi-Res" or "Lossless"; the details of a Naim that plays the same track, if one does | `trackRoles.quality` |
| TuneIn on a KEF LSX or B&O | Codec and bitrate | TuneIn's stream list |
| Another app over UPnP on a KEF LSX | Codec, bit depth, sample rate | The `<res>` of the track's DIDL |
| Radio from the speaker's own app, AirPlay, Spotify, Cast radio | Not reported | |

The product type comes from the model the speaker announces ([`src/speaker/product.rs`](../src/speaker/product.rs)); an unlisted model is shown as announced.

### Actions

- **Check for updates** compares the commit the binary was built from (`AUDIOSERVER_GIT_SHA` at build time; CI passes `github.sha` to the image build) with `main` on GitHub. It only reports: update by pulling the new image (restart the MikroTik App). A local build without the variable reports the latest version only.
- **Restart** stops the daemon. A container with a restart policy (the MikroTik App has `restart: always`) starts it again; `cargo run` simply stops.
- **Unpair** clears the Miniserver's configuration and renames `private.pem` to `private.pem.bak-<time>`, then restarts, which makes a new pairing key. The Miniserver cannot use the audioserver until it is paired again in Loxone Config. Zone settings are kept.
- **Factory reset** is Unpair plus removing every zone setting (speakers, Cast devices, favorites, volumes, last played). It first copies `audioserver-config.json` to `audioserver-config.json.bak-<time>`. Custom radios, recents and voice messages are kept.

Restart, Unpair and Factory reset ask for confirmation in the page, and the API refuses them without `{"confirm": true}`.

## Music services

| Switched off | Hidden in the Loxone App | Still works |
|--------------|--------------------------|-------------|
| **Qobuz** (`qobuz_disabled`) | The Qobuz service (`getservices` answers `[]`), its menus, global search and "show more" lists | Room favorites, recents and the last played item of Qobuz items (they play on the zone's speaker) |
| **TuneIn** (`tunein_disabled`) | "TuneIn Presets" in the Radio menu (`getradios`), TuneIn browse folders, the station part of search | Custom streams (menu and search), saved TuneIn room favorites and the last played station |

Switching Qobuz pushes `reloadmusicapp_event` + `service_changed_event` (cause `spotify`) on 7091 and 7095, so an open App reloads its music services at once. For TuneIn no such event is known: the App shows the change when it next connects or reopens the Radio menu. The App's own `audio/cfg/tunein/enable|disable` set the same TuneIn switch.

TuneIn account presets are not offered: TuneIn's presets call (`Browse.ashx?c=presets&username=…`) answers HTTP 403 without a TuneIn partner id, and the audioserver does not have one of its own.

## API

JSON over HTTP, relative to the page (`/` or `/admin/`). Every change goes through the coordinator as an `IoCommand`.

| Route | Purpose |
|-------|---------|
| `GET api/status` | `audioserver`, `miniserver`, `bindings` (per zone: `speaker_id`, `speaker_host`, `speaker_kind`, `cast_device_id`), `music` (`qobuz_enabled`, `tunein_enabled`, `qobuz_browse_speaker`), `now_playing` (per zone that plays or is paused: title, cover path, source, position, `quality` with `label`, `detail` and `level` 1–3) and `diagnosis` (the `audio/cfg/diagnosis` report) |
| `PUT api/zones/{player_id}` | Body: the four binding fields; an empty value clears it. `400` with a reason for an unknown zone, an unknown speaker type, or an address without a type. Answers with the new status |
| `PUT api/music` | Body `{"qobuz_enabled": bool, "tunein_enabled": bool, "qobuz_browse_speaker": "<id>"}`; absent fields stay as they are, an empty speaker means automatic. `400` for a speaker no zone uses or one that cannot browse Qobuz. Answers with the new status |
| `POST api/rescan` | Browse speakers and Cast devices (about 3 s); answers with the new status |
| `GET api/network` | Interface, address and ports |
| `GET api/update` | `state`: `up_to_date`, `available` or `unknown` |
| `GET api/logs` | The kept log lines as text; `?download=1` as a file |
| `POST api/restart`, `api/unpair`, `api/factory-reset` | Need `{"confirm": true}` |

The admin routes on 7091 sit outside the CORS layer of the App routes, and changes need a JSON body, so other web pages cannot make a browser change the audioserver.

## Setting a binding clears what you leave empty

Normal config saves restore a speaker or Cast mapping that an in-memory row lost (see `restore_preserved_fields_from` in [`src/config/zone.rs`](../src/config/zone.rs)). A save from the admin page uses `ZoneConfig::set_binding`, which writes the zone's four fields exactly, so clearing one sticks.
