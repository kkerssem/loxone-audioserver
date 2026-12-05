# Admin web page

A small web page for checking the audioserver and choosing which speaker and Cast device play each Loxone zone, like the web interface of a hardware Loxone Audioserver.

- **Address:** `http://<audioserver>/` (port 80, where the Loxone App's "Admin interface" link points on a hardware Audioserver), and also `http://<audioserver>:7091/admin/`.
- **Port:** `AUDIOSERVER_ADMIN_PORT` / `--admin-port` (default 80). `0` serves the page on 7091 only. If the port cannot be bound (taken, or no permission outside a container), the log says so and the page stays reachable on 7091.
- **Login:** set `AUDIOSERVER_ADMIN_PASSWORD` / `--admin-password` to require HTTP Basic auth as user `admin`. Without it the page is open to everyone on the LAN, and the General tab says so. A hardware Audioserver checks a Miniserver admin user instead; that is not available here.

Code: [`src/admin/`](../src/admin/) (router, handlers, embedded [`page.html`](../src/admin/page.html)), coordinator side in [`src/coordinator/admin.rs`](../src/coordinator/admin.rs).

## Tabs

| Tab | Shows / does |
|-----|--------------|
| **General** | Name, serial, version (and commit), uptime, hostname, address, Miniserver serial and whether it is paired, when the Miniserver last sent its configuration (this run), whether the page has a login, and the same problem list as the App's Diagnosis |
| **Zones** | Per Loxone zone: what plays, a **speaker** list (discovered speakers, those not used by a zone first; or a manual address and type for a speaker mDNS cannot see), and a **Cast device** list for radio. **Save** applies it at once: the speaker poll is rebound, and Cast radio playing on a device the zone no longer uses is stopped. Below the zones, **Qobuz browsing** picks the speaker the Loxone App's Qobuz menus and search come from: Automatic, or a Naim or KEF W2 speaker a zone uses |
| **Network** | Interface, MAC, link, IP address, subnet mask, gateway and DNS as the audioserver sees them (from `/proc` and `/sys` on Linux; empty elsewhere), the ports in use, and every speaker and Cast device found with its address and zone. Read-only: the IP setup belongs to the router or container host |
| **Actions** | Search for speakers and Cast devices; check for updates; show or download the last 2000 log lines; restart; unpair; factory reset |

### Actions

- **Check for updates** compares the commit the binary was built from (`AUDIOSERVER_GIT_SHA` at build time; CI passes `github.sha` to the image build) with `main` on GitHub. It only reports: update by pulling the new image (restart the MikroTik App). A local build without the variable reports the latest version only.
- **Restart** stops the daemon. A container with a restart policy (the MikroTik App has `restart: always`) starts it again; `cargo run` simply stops.
- **Unpair** clears the Miniserver's configuration and renames `private.pem` to `private.pem.bak-<time>`, then restarts, which makes a new pairing key. The Miniserver cannot use the audioserver until it is paired again in Loxone Config. Zone settings are kept.
- **Factory reset** is Unpair plus removing every zone setting (speakers, Cast devices, favorites, volumes, last played). It first copies `audioserver-config.json` to `audioserver-config.json.bak-<time>`. Custom radios, recents and voice messages are kept.

Restart, Unpair and Factory reset ask for confirmation in the page, and the API refuses them without `{"confirm": true}`.

## API

JSON over HTTP, relative to the page (`/` or `/admin/`). Every change goes through the coordinator as an `IoCommand`.

| Route | Purpose |
|-------|---------|
| `GET api/status` | `audioserver`, `miniserver`, `bindings` (per zone: `speaker_id`, `speaker_host`, `speaker_kind`, `cast_device_id`), `qobuz_browse_speaker` (the setting) and `diagnosis` (the `audio/cfg/diagnosis` report) |
| `PUT api/zones/{player_id}` | Body: the four binding fields; an empty value clears it. `400` with a reason for an unknown zone, an unknown speaker type, or an address without a type. Answers with the new status |
| `PUT api/qobuz-browse-speaker` | Body `{"speaker_id": "<id>"}`; empty for automatic. `400` for a speaker no zone uses or one that cannot browse Qobuz. Answers with the new status |
| `POST api/rescan` | Browse speakers and Cast devices (about 3 s); answers with the new status |
| `GET api/network` | Interface, address and ports |
| `GET api/update` | `state`: `up_to_date`, `available` or `unknown` |
| `GET api/logs` | The kept log lines as text; `?download=1` as a file |
| `POST api/restart`, `api/unpair`, `api/factory-reset` | Need `{"confirm": true}` |

The admin routes on 7091 sit outside the CORS layer of the App routes, and changes need a JSON body, so other web pages cannot make a browser change the audioserver.

## Setting a binding clears what you leave empty

Normal config saves restore a speaker or Cast mapping that an in-memory row lost (see `restore_preserved_fields_from` in [`src/config/zone.rs`](../src/config/zone.rs)). A save from the admin page uses `ZoneConfig::set_binding`, which writes the zone's four fields exactly, so clearing one sticks.
