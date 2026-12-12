# Loxone UI reference dumps

Read-only material from the Loxone media client. **Protocol truth** for this audioserver is in [`docs/`](../../docs/) and [`src/`](../../src/) — use these files when investigating UI behaviour or regenerating wire inventories.

The three JavaScript bundles are Loxone's own code and are **not in this repository**. To use them, copy them from the Loxone app (Web UI or desktop app resources) into this folder; they are git-ignored. The two traces are tracked, with addresses, serials and login data replaced.

| File | Provenance | Use |
|------|------------|-----|
| `scripts6.js` (local only) | Loxone media bundle (`MediaEnum`, wire path templates) | `just wire-docs` / [`tools/extract_ui_wire_commands.py`](../../tools/extract_ui_wire_commands.py) |
| `controls1.js` (local only) | Zone control widgets (`sendAudioZoneCommand`) | Legacy transport UI |
| `comps.js` (local only) | React media schemas (Zod), miniplayer, loudness/EQ | `cmd` discriminated unions, scrubber behaviour |
| `trace.txt` | Captured 7091 session | Bootstrap / browse reference |
| `trace-7095.txt` | Captured 7095 session | Pairing / config reference |

These files are large and minified; read the docs and code first.

**App 17.3 (build 285493) renamed and split the bundles.** In the desktop app they sit inside `Loxone.app/Contents/Resources/app.asar` under `www/`; the Web UI serves the same paths. Copy them in under the names above:

| Name here | App 17.3 file |
|-----------|---------------|
| `scripts6.js` | `www/scripts/scripts10.js` (same `MediaEnum`, same commands) |
| `controls1.js` | `www/scripts/controls1.js` |
| `comps.js` | `www/scripts/legacy/comps.js`: no longer holds the media schemas |
| `shared-app.js` (new) | `www/shared-app.js`: typed media layer (Zod schemas, repositories, feature table) |
| `AppHub.js` (new) | `www/scripts/AppHub.js`: audioserver connection targets |

[`tools/extract_v2_schemas.py`](../../tools/extract_v2_schemas.py) still reads `comps.js` and finds nothing in the 17.3 file, and [`tools/extract_ui_wire_commands.py`](../../tools/extract_ui_wire_commands.py) looks for Rust routes in `src/remote/mod.rs` instead of [`router.rs`](../../src/remote/router.rs). Until both are updated, do not commit what they generate from 17.3 bundles.
