# MyMusicServer

MyMusicServer is a small music server for Windows with a desktop window. You pick a
folder of music on your laptop, it scans the songs, shows a 6-digit pairing code
and a QR code, and then streams your library to **up to two** paired phones over
your home Wi-Fi or, through Tailscale, from anywhere.

- Single windowed `MyMusicServer.exe`, no console window, no services. It runs
  as-is, and an optional MyPlayer-style installer is also built for Start-menu
  and uninstall integration.
  Its HTML/CSS/JS interface is rendered in a single WebView2 window (wry + tao)
  while the Rust backend owns the phone-facing HTTP server. No extra runtime
  download is needed on Windows 11 / current Windows 10, which include WebView2.
  Built-in Tailscale is included: it needs no Tailscale app, Windows service,
  admin rights or VPN adapter on the laptop.
- This repository contains the **server only**. The phone app is a separate
  client that speaks the HTTP API described below.
- **Renamed from HomeTunes in 0.2.0; Settings and in-app updates arrived in
  0.3.0; two-phone pairing arrived in 0.4.0; the add-phone button on Home
  arrived in 0.5.0; live usage graphs, cached covers and faster scans/streaming
  arrived in 0.6.0.** Existing settings, pairing and built-in Tailscale state in `%APPDATA%\HomeTunes` and
  `%LOCALAPPDATA%\HomeTunes` are migrated automatically to
  `%APPDATA%\MyMusicServer` and `%LOCALAPPDATA%\MyMusicServer` on first launch.
  The phone app contract is unchanged: `hometunes://pair?...` links and the
  `/api/v1` API still work.
- The server listens only on private LAN and Tailscale addresses, accepts only
  private LAN / Tailscale / localhost clients, and never touches your music
  files (they are only ever read).

---

## 1. Requirements

| What | Why |
| --- | --- |
| Windows 10 or 11 (x64) | The app is a Windows desktop binary. |
| Microsoft Edge WebView2 Runtime | Renders the HTML/CSS/JS window. Already included with Windows 11 and current Windows 10. |
| Rust (stable) via [rustup](https://rustup.rs) | To build. Built and tested with Rust 1.100.1 (`x86_64-pc-windows-msvc`). |
| Visual Studio **Build Tools for Visual Studio** with the **Desktop development with C++** workload | The MSVC linker, Windows SDK and C++ headers that Rust needs on Windows. |
| Tailscale account (optional) | Needed only for **Anywhere (Tailscale)** / built-in Tailscale. The Tailscale app is optional: built-in Tailscale is bundled. |
| Go 1.27.5 (only to rebuild the bundled Tailscale helper) | The prebuilt helper in `sidecar\bin\hometunes-tailscale.exe` is checked in; ordinary `cargo build` does not need Go. |

Nothing else is needed at runtime: the `.exe` is self-contained and statically
links the C runtime. The built-in Tailscale helper is embedded in `MyMusicServer.exe`
and unpacked into `%LOCALAPPDATA%\MyMusicServer\bin\` on first use. `ffmpeg` is
**not** required (it was only used once to create the test fixtures in
`tests\fixtures`).

### Installing the toolchain

1. **Rust.** Install rustup from <https://rustup.rs> and accept the default
   `x86_64-pc-windows-msvc` toolchain. Open a new terminal and check:

   ```bat
   rustc --version
   cargo --version
   ```

2. **C++ Build Tools.** If you do not already have Visual Studio, download
   [Build Tools for Visual Studio](https://visualstudio.microsoft.com/visual-cpp-build-tools/),
   run the installer, tick **Desktop development with C++** and install. rustup
   will also offer to install these for you if they are missing. The pieces
   that matter are *MSVC v143 – VS 2022 C++ x64/x86 build tools* and the
   *Windows 10/11 SDK*.

3. **Tailscale (optional).** For built-in Tailscale you only need an account
   and a browser; nothing has to be installed on the laptop. See
   [Remote access with Tailscale](#8-remote-access-with-tailscale).

---

## 2. Build and test

From the project folder, build the release app:

```powershell
cargo build --release
```

The result is `target\release\MyMusicServer.exe`. Release builds use the Windows
GUI subsystem, so double-clicking the `.exe` opens the window without any
console window behind it. `build.rs` embeds `assets\MyMusicServer.ico` into the
executable (using `rc.exe` from the Windows SDK) when the Windows SDK is
available.

To assemble the downloadable files in `dist\`, copy the app there and run NSIS
on `installer.nsi` (the version comes from `Cargo.toml`):

```powershell
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target\release\MyMusicServer.exe dist\ -Force
& "${env:ProgramFiles(x86)}\NSIS\makensis.exe" "/DPRODUCT_VERSION=$version" installer.nsi
```

If NSIS is not installed, electron-builder's cached copy at
`%LOCALAPPDATA%\electron-builder\Cache\nsis\nsis-3.0.4.1\Bin\makensis.exe` works
too. The output is:

```
dist\MyMusicServer.exe               portable app
dist\MyMusicServer-Setup-0.6.0.exe   installer (versioned like MyPlayer-Setup-<version>.exe)
```

The installer mirrors MyPlayer's assisted setup: choose **Only for me** (default,
`%LOCALAPPDATA%\Programs\MyMusicServer`) or **Anyone who uses this computer**
(elevates through UAC, `%ProgramFiles%\MyMusicServer`), pick the install folder,
install, then Finish with **Run MyMusicServer** checked. It writes an
`Uninstall MyMusicServer.exe` uninstaller, registers the app in Windows
Settings > Installed apps, creates one Start-menu shortcut directly under
Programs (no desktop shortcut), and removes the old `MyMusicServer` folder,
desktop shortcut and registry entries left by earlier builds.

`.github/workflows/release.yml` runs the tests and release build on
`windows-latest`, builds the NSIS installer, writes `update.json` (with the
portable exe URL and SHA-256) and `SHA256SUMS.txt`, uploads the Windows
artifacts, and on the default branch publishes a GitHub Release tagged
`v<version>` when that tag does not exist yet. Bump `version` in `Cargo.toml`
to publish the next release; the in-app updater reads
`releases/latest/download/update.json` from that release.

Run the automated tests:

```bat
cargo test
```

The suite has 83 tests (37 unit tests, 19 API tests, 7 backend/lifecycle tests,
13 library tests, 4 performance tests, 3 built-in Tailscale backend tests) and covers, among other
things: pairing and key hashing, the two-phone limit (including simultaneous
pairing attempts and per-phone removal), the 5-attempt lockout and code rotation,
unauthenticated access, search (accents, case, partial words, non-Latin scripts,
ranking, 10,000-song performance), Range requests (200 / 206 / 416), concurrent
streams, stream cancellation when a phone is removed, rescanning while running,
peer allowlisting, Tailscale/LAN address selection, live built-in Tailscale
address switching and sign-out, the loopback forwarder, and the
start/stop/restore lifecycle. The integration tests spin up real servers on
loopback ports and use a small fixture library in `tests\fixtures`.

To rebuild the bundled Tailscale helper (only needed when changing
`sidecar\main.go`), install Go 1.27.5 and run:

```powershell
powershell -ExecutionPolicy Bypass -File sidecar\build.ps1
```

The script runs `go vet`, builds `sidecar\bin\hometunes-tailscale.exe` with
`-trimpath -ldflags="-s -w"` and prints its SHA-256. That file is embedded into
`MyMusicServer.exe` by `src\tailscale.rs`; third-party licenses are listed in
`sidecar\THIRD_PARTY_NOTICES.md`.

---

## 3. Using the app

The window is a compact, frameless, always-on-top black glass card. The title
bar has a **Settings** gear button beside the minimize button. All remaining
server details live there: **Music folder**, **Remote · Tailscale**,
**Connections** (only **Anywhere (Tailscale)**), **Port**, **Refresh network**,
an **Application update** card and a **Server details** card with version,
folder, library counts, network addresses, paired phones and storage paths. To
go back, press **Done**, the gear again, or `Esc`.

Before the server starts, the main window shows a short summary card with the
chosen folder, song count, **Start server** and **Server settings**. After
starting, the QR code and the phone status appear at the top. After pairing,
the window opens **Home** with a card for each connected phone (up to two) and
the number of songs found in its folder. While one phone is paired and a slot
is free, the top of **Home** has a **+** button; pressing it shows the pairing
QR code and 6-digit code at the top of **Home** so a second phone can be added.
The panel closes on its own once the second phone pairs, and the **+** button
is hidden when both slots are full. Below the phone cards, **Home** shows a
**Live server usage** graph: CPU, memory, active streams and the server running
state are drawn as separate coloured lines (each line scales to its own recent
range), with a legend underneath naming each colour and showing the latest
reading.

1. **Start `MyMusicServer.exe`.**
2. **Music folder.** Open **Settings** (gear in the title bar or **Server
   settings**) and press **Change music folder** (or **Choose a music folder** on first run) and pick the top folder of your music. `.mp3` and
   `.m4a` files in every subfolder are included.
3. **Remote · Tailscale.** In **Settings**, the switch turns the embedded Tailscale node on or
   off without installing Tailscale on Windows.
   - Turning it on starts the node and opens Tailscale's sign-in page in your
     default browser. Sign in with the same Tailscale account as your phone.
     Approve the computer in Tailscale if prompted.
   - The card shows the connection status (for example `Connected` and
     `Signed in · 100.x.y.z`) and any helper error. The signed-in state is
     remembered across restarts until you press **Sign out**.
   - **Sign in** opens the browser again (and starts the node if it was off).
     **Sign out** stops the node, forgets its identity on this computer and
     switches the node off. Removing the Tailscale app from Windows is not
     required.
4. **Connections (Anywhere only).** In **Settings**, the single **Anywhere (Tailscale)** option
   is selected when Tailscale is connected; it is greyed out with a short hint
   until Tailscale is turned on and signed in. The **Server address** row shows
   the URL encoded in the QR code, with a copy button. Problems (port already
   in use, folder missing, no network address, cannot write settings) appear
   in a **Needs attention** banner at the top of the window and can be
   dismissed. Scanning, rescanning and streaming all happen off the UI thread,
   so the window stays responsive.
5. **Port.** Default `8080`. It can only be changed while the server is
   stopped; invalid values show an inline message.
6. **Start / Refresh.** **Start server** on the stopped screen requires a chosen folder and a
   connected Tailscale address, scans the folder, and starts listening. While
   running, the window shows **Stop server** in the pair/home views, which stops listening and
   cancels active streams. **Refresh network** (in **Settings**) re-detects Wi-Fi and Tailscale
   addresses while the server is stopped.
7. **Phone pairing.**
   - After **Start server**, the QR code appears at the top, with the phone
     status card below it. The 6-digit pairing code is shown under the QR code
     (the URI it encodes is `hometunes://pair?host=<ip>&port=<port>&code=<code>`).
   - Enter the code (or scan the QR code) in the MyMusicServer phone app. Up
     to two phones can pair at once; each successful pairing receives its own
     random 256-bit key, and the code rotates for the next phone. Once both
     slots are full, every further `POST /pair` is refused with
     `409 already_paired`, including simultaneous attempts; using one code
     concurrently can pair only one new phone.
   - After pairing, the window opens **Home**, showing one connected-phone card
     per paired phone and the number of songs found in the folder. With one
     phone paired, press the **+** button at the top of **Home** to show the
     pairing QR code and 6-digit code at the top of **Home** and add a second
     phone; press it again (now shown as **×**) to close the panel. The panel
     closes automatically when the second phone pairs, and the **+** button is
     hidden once both slots are full. **Rescan**
     picks up added or removed songs even while the server is running;
     `library_version` only increases when the library content actually
     changed. Files that could not be read are reported below the song count.
   - The trash button on a phone's card opens a **Remove phone** confirmation
     for that phone. Removing it invalidates only its key immediately, cuts any
     stream that phone is still downloading, leaves the other paired phone
     connected, saves the change and creates a fresh pairing code. Removing the
     last phone returns the window to the pairing view.
   - After 5 wrong codes, pairing is paused for 60 seconds, the code is rotated,
     and the card shows a live countdown. While a slot is free, every attempt
     during the pause is refused with `429 too_many_attempts`; when both slots
     are already full, pairing attempts return `409 already_paired` first.
8. **Updates.** Release builds check the latest GitHub Release a few seconds
   after launch, and **Check for updates** in **Settings → Application update**
   checks manually. The card shows installed/latest versions, download progress
   and **Download update** / **Restart & install** actions; a MyPlayer-style
   prompt also appears when an update is available or downloaded. The portable
   `MyMusicServer-<version>.exe` is downloaded into
   `%LOCALAPPDATA%\MyMusicServer\updates`, verified against the required
   SHA-256 checksum in `update.json`, then a hidden PowerShell helper waits for
   the current app to exit, swaps the executable in place and restarts it.
   Per-user installs under
   `%LOCALAPPDATA%\Programs\MyMusicServer` update the same way; an install under
   `Program Files` needs a user who can write to that folder. Debug builds show
   that updates are only available in the release build.
9. **Closing the window** stops the server and exits. Nothing runs in the
   background.

### Saved settings

Settings live in:

```
%APPDATA%\MyMusicServer\settings.json
```

They are written atomically (temp file + rename) and restored on the next
launch: the **music folder**, the **port**, the **pairing** (each paired
phone's name and the SHA-256 hash of its key, never the key itself), and the
**built-in Tailscale** on/off switch. In the file, paired phones are stored as
`pairing.devices` entries containing `device_name` and `key_hash`; settings
written by older single-phone versions are migrated into that list on load and
the legacy top-level fields are omitted on the next save. The pairing code is
never written to disk, and neither codes nor keys are ever logged. The
connection mode is not saved; it is chosen again from the addresses found at
launch.

Built-in Tailscale keeps its node identity (machine key, node preferences and
a small signed-in marker) separately in `%APPDATA%\MyMusicServer\tailscale`, and
unpacks the bundled helper to `%LOCALAPPDATA%\MyMusicServer\bin\` under a
content-hashed name (`hometunes-tailscale-<hash>.exe`). **Sign out** clears that state
folder. Deleting it manually has the same effect as signing out.

On first launch after upgrading from HomeTunes, an existing
`%APPDATA%\HomeTunes` folder is moved to `%APPDATA%\MyMusicServer` (and
`%LOCALAPPDATA%\HomeTunes` to `%LOCALAPPDATA%\MyMusicServer`) so your saved
folder, paired phones and Tailscale identity carry over automatically. A folder
that already exists under `MyMusicServer` is never overwritten.

A damaged or unreadable settings file never prevents startup – MyMusicServer falls
back to defaults (no folder, port 8080, unpaired). Delete the file to reset
everything, including every paired phone.

### Music library rules

- Recursively scans the chosen folder for `.mp3` (`audio/mpeg`) and `.m4a`
  (`audio/mp4`); the extension check is case-insensitive.
- Reads title, artist, album, album artist, track, disc, year, genre, duration
  and embedded cover art. Missing values fall back to: title = file name
  without extension, artist = `Unknown Artist`, album = `Unknown Album`,
  album artist and genre = `""`, track/disc/year = `null`.
- A song's `id` is the lowercase hex SHA-256 of its path relative to the
  chosen folder, with `/` separators (for example
  `M83/01 - Midnight City.mp3`). IDs are stable across rescans and restarts.
- Files that cannot be read or are not valid audio are counted as skipped and
  left alone; one bad file never stops a scan.
- Links and junctions that point outside the chosen folder are never followed,
  and file symlinks are never served. Only songs in the scanned list can be
  requested, and only by ID – no endpoint accepts a file path.
- Music files are never modified, moved, renamed or deleted.

**Scan index, covers and compression.** Files whose size and modification time
did not change are not parsed again on a rescan; their tag metadata is kept in
`library-index.json` next to `settings.json` so a restart skips re-reading
unchanged files as well. A damaged index is ignored and rebuilt. Recently
served covers and thumbnails are kept in a bounded in-memory cache (up to
16 MiB) with ETag revalidation (`304 Not Modified`), and JSON responses over
1 KiB are gzip-compressed when the client asks for it. Audio is streamed in
128 KiB reads except when a Range request asks for smaller pieces.

---

## 4. Windows Firewall

The first time you press **Start server**, Windows may show a *Windows Security
Alert* for `MyMusicServer.exe`. Tick **Private networks** and click **Allow
access**. If you use Tailscale and the Tailscale adapter is classified as a
Public network on your PC, tick **Public networks** as well – MyMusicServer still
only listens on the private LAN and Tailscale addresses and rejects any peer
outside private LAN / Tailscale / localhost, so this does not expose it to the
internet.

If no prompt appeared (or you dismissed it), add a rule from an **administrator**
Command Prompt, using the full path to your built `.exe`:

```bat
netsh advfirewall firewall add rule name="MyMusicServer" dir=in action=allow program="C:\Users\<you>\Documents\server\target\release\MyMusicServer.exe" enable=yes profile=private
```

Built-in Tailscale connects out to the tailnet from the bundled helper, so it
does not need an inbound firewall rule for Tailscale traffic (the `MyMusicServer`
rule above still covers Home Wi-Fi). If you use the separately installed
Tailscale app, its adapter can be on the Public profile; either allow the app
for that profile too:

```bat
netsh advfirewall firewall add rule name="MyMusicServer (Tailscale)" dir=in action=allow program="C:\Users\<you>\Documents\server\target\release\MyMusicServer.exe" enable=yes profile=public
```

Remove the rules later with:

```bat
netsh advfirewall firewall delete rule name="MyMusicServer"
netsh advfirewall firewall delete rule name="MyMusicServer (Tailscale)"
```

Because the rule is tied to the program, changing the port does not require a
new rule. If you move or rebuild the `.exe` somewhere else, point the rule at
the new path.

---

## 5. Keeping the laptop awake

If the laptop sleeps, the phone loses its connection. While you are using
MyMusicServer as a server:

- **Settings → System → Power & battery → Screen and sleep**: set *When
  plugged in, put my device to sleep after* to **Never**. Or, from an
  administrator Command Prompt:

  ```bat
  powercfg /change standby-timeout-ac 0
  ```

  (`0` means never; restore a value such as `30` when you are done. With no
  argument, `powercfg /query` shows the current settings.)
- **Lid close**: *Control Panel → Power Options → Choose what closing the lid
  does* → **Do nothing** (plugged in), otherwise closing the lid still puts
  the laptop to sleep.
- If the Wi-Fi adapter drops while idle, open *Device Manager → Network
  adapters → your Wi-Fi adapter → Power Management* and untick *Allow the
  computer to turn off this device to save power*.
- Tailscale (the Windows app or the built-in node) reconnects on its own after
  network changes, but the laptop still has to be awake for the phone to reach
  it.

These settings increase power use; switch them back when you no longer need
the server running.

---

## 6. API reference

Base path: **`/api/v1`**. All responses are JSON (`application/json;
charset=utf-8`), including errors. The Windows build speaks plain HTTP – see
[Security notes](#9-security-notes).

Every error has this shape:

```json
{ "error": "invalid_code", "message": "The pairing code is incorrect." }
```

| `error` | HTTP | Meaning |
| --- | --- | --- |
| `bad_request` | 400 | Invalid JSON body, bad `device_name`, or non-numeric `offset`/`limit`. |
| `unauthorized` | 401 | Missing, invalid, or revoked API key. Also sent as `invalid_code` for a wrong pairing code. The response carries `WWW-Authenticate: Bearer`. |
| `invalid_code` | 401 | Wrong pairing code (counts towards the lockout). |
| `already_paired` | 409 | Both phone slots are occupied (two phones already paired). |
| `too_many_attempts` | 429 | Pairing is locked after 5 wrong codes. Carries `Retry-After: <seconds>`. |
| `not_found` | 404 | Unknown endpoint or unknown song ID. |
| `cover_not_found` | 404 | The song has no embedded cover art. |
| `range_not_satisfiable` | 416 | The `Range` header asks for bytes past the end of the file. Carries `Content-Range: bytes */<size>` and `Accept-Ranges: bytes`. |
| `precondition_failed` | 412 | A conditional request header (`If-*`) could not be satisfied. |
| `forbidden` | 403 | The client address is not private LAN, Tailscale or localhost. |
| `method_not_allowed` | 405 | Unsupported HTTP method for a known endpoint. |
| `storage_error` | 500 | Settings or pairing could not be saved. |
| `internal_error`, `serve_error` | 500 | Unexpected server or file-serving failure. |

### Authentication

`GET /status` and `POST /pair` are the only endpoints that do not need a key.
Every other endpoint requires:

```
Authorization: Bearer <key>
```

The key is returned once by `POST /pair`: 64 hex characters (32 random bytes,
256 bits). The server stores only its SHA-256 hash for each paired phone.
Losing a key or removing that phone means pairing it again.

The media endpoints (`GET /api/v1/songs/{id}/stream` and
`GET /api/v1/songs/{id}/cover`) also accept the same key as `?key=<key>`.
Phone `<audio>` and `<img>` elements cannot attach request headers, so MyMusic
uses this form to stream and seek directly instead of downloading whole files
first. Those two routes answer CORS preflight (`OPTIONS`) and send
`Access-Control-Allow-Origin: *` plus exposed range headers. The query key is
accepted only on those two routes; `/songs`, `/search` and `/pair` still
require the `Authorization` header. Unpairing revokes a query key immediately,
exactly like a header key.

### Endpoints

| Method and path | Auth | Result |
| --- | --- | --- |
| `GET /api/v1/status` | none | `200 {"name":"MyMusicServer","version":"0.6.0","paired":false}` |
| `POST /api/v1/pair` | none | Body `{"code":"123456","device_name":"Pixel 9"}`. `200 {"key":"<64 hex>"}` on success. Errors: `401 invalid_code`, `409 already_paired`, `429 too_many_attempts`, `400 bad_request`, `500 storage_error`. |
| `DELETE /api/v1/pair` | key | Client self-unpair. `200 {"ok":true}`. Only the calling phone's key is invalidated at once; any other paired phone stays connected, and a new pairing code is generated. |
| `GET /api/v1/songs?offset=0&limit=100` | key | `200 {"total":4,"library_version":1,"songs":[ … ]}` |
| `GET /api/v1/search?q=…&offset=0&limit=100` | key | Same shape as `/songs`. Without `q` (or with an empty `q`) it lists the library in normal order. |
| `GET /api/v1/songs/{id}/stream` | key or `?key=` | The audio file. Supports `HEAD`, `Range`, conditional requests, and CORS for direct media playback. |
| `GET /api/v1/songs/{id}/cover?size=N` | key or `?key=` | Embedded cover art (`200`, `Content-Type: image/jpeg` or `image/png`), or `404 cover_not_found`. Optional `size=N` (clamped to 64–1024) returns a smaller JPEG for large covers; small or undecodable covers are sent unchanged. Supports CORS. |

**Pairing rules.** `code` is trimmed; `device_name` is trimmed, control
characters are stripped, and it must be 1–80 characters. Up to two phones can
be paired at once; each successful pairing gets its own key and rotates the
pairing code. Once both slots are full, every `POST /pair` returns
`409 already_paired`. The 5th consecutive wrong code returns `401
invalid_code` and starts a 60-second lockout with a newly generated code; while
a slot is free, any attempt during the lockout returns `429 too_many_attempts`
with `Retry-After`, even with the correct code. After the lockout ends, the
phone must use the new code shown in the window. A successful pairing,
`DELETE /pair`, removing one phone, or removing all phones resets the attempt
counter and rotates the code.

**Paging.** `offset` defaults to `0`, `limit` defaults to `100` and is clamped
to `1000`. Non-numeric values return `400 bad_request`. `total` is the number
of matching songs before paging. `library_version` increases whenever a scan
or rescan changes the library, so clients can cache songs and refetch when it
changes.

**Search.** Matches the title, artist, album artist and album fields:
case-insensitive, accent-insensitive (`cafe` finds `Café del Mar`), partial
words, and Unicode-aware (`ночная` finds `Ночная прогулка`, `夜の` finds
`夜の散歩`). The query is split into words and **every** word must match
somewhere in at least one of those fields. Results are ordered: contiguous
phrase in the title, then all words in the title, then title/artist/album
artist matches, then matches that need the album name; ties keep library order
(title, artist, album, album artist). 10,000 songs are searched in well under
100 ms.

### Song object

```json
{
  "id": "5d595ab315c5e866abd28bd9a8dae5e378b6e0e601e4b3dd55aca2539729a57a",
  "title": "Midnight City",
  "artist": "M83",
  "album": "Hurry Up, We're Dreaming",
  "album_artist": "M83",
  "track": 1,
  "disc": 1,
  "year": 2011,
  "genre": "Synthwave",
  "duration_ms": 627,
  "mime": "audio/mpeg",
  "size": 5754,
  "has_cover": true
}
```

`title`, `artist`, `album`, `album_artist`, `genre` and `mime` are always
strings (`mime` is `audio/mpeg` or `audio/mp4`); `track`, `disc` and `year` are
numbers or `null`; `duration_ms` and `size` are numbers; `has_cover` is a
boolean. `album_artist` may be `""` when the file has no album-artist tag. The
server intentionally supplies only what both the library and player need –
favourites, playlists and album screens are client-side features built on
these stable IDs and album fields.

### Streaming

`GET /api/v1/songs/{id}/stream` serves the real file with:

- `200 OK` for a full request, `206 Partial Content` for a byte range,
  `416 range_not_satisfiable` for an unsatisfiable range, and `304` for a
  matching conditional request.
- `Content-Type: audio/mpeg` or `audio/mp4` (taken from the song, not guessed
  from the request), accurate `Content-Length`, and `Accept-Ranges: bytes`.
- `206` / `416` responses carry `Content-Range`.
- Files are read in chunks, so playback starts before the whole file has been
  sent, and several streams can download at the same time (for prefetching the
  next track).
- Direct media requests may authenticate with `?key=<key>` instead of an
  `Authorization` header. The stream and cover routes send
  `Access-Control-Allow-Origin: *`, expose `Content-Length`, `Content-Range`,
  `Accept-Ranges` and `Content-Type`, and answer `OPTIONS` with `204` so an
  Android WebView can stream and seek without a CORS failure.
- Removing a phone (or `DELETE /pair` for the calling phone) revokes only that
  phone's key and stream epoch; any stream it still has in progress is ended
  at the next chunk while the other paired phone's streams continue.

Example response headers for a range request:

```
HTTP/1.1 206 Partial Content
accept-ranges: bytes
content-range: bytes 0-99/5754
content-length: 100
content-type: audio/mpeg
```

### curl examples

These examples are written for **Command Prompt (`cmd.exe`)**. Replace the
address `10.82.3.21:8080` with the one shown in the window (`100.x.y.z` for
Anywhere/Tailscale, or your own Wi-Fi address). Save the key returned by
pairing first:

```bat
set KEY=<the 64-character key from POST /pair>
set SONG_ID=<an id from GET /songs>
```

**PowerShell notes:** `curl` is an alias for `Invoke-WebRequest` there, so call
`curl.exe` explicitly and use `$KEY = "..."`. For GET requests simply swap
`%KEY%` for `$KEY`. For POST bodies with JSON, PowerShell 7.3+ accepts the
single-quoted form `-d '{"code":"123456","device_name":"Pixel 9"}'`; in
Windows PowerShell 5.1 save the body to a file and use `--data-binary
"@pair.json"` instead.

#### 1. Status (no key)

```bat
curl.exe -s http://10.82.3.21:8080/api/v1/status
```

```json
{"name":"MyMusicServer","version":"0.6.0","paired":false}
```

#### 2. Pair (no key)

Use the code shown in the window (spaces are optional, `123 456` and `123456`
are the same code):

```bat
curl.exe -s -X POST http://10.82.3.21:8080/api/v1/pair -H "Content-Type: application/json" -d "{\"code\":\"123456\",\"device_name\":\"Pixel 9\"}"
```

```json
{"key":"3f1c…64 hex characters…9a"}
```

Wrong code:

```
HTTP/1.1 401 Unauthorized
{"error":"invalid_code","message":"The pairing code is incorrect."}
```

Already paired:

```
HTTP/1.1 409 Conflict
{"error":"already_paired","message":"This server is already paired with 2 phones. Remove a phone before pairing another."}
```

Locked out after 5 wrong codes:

```
HTTP/1.1 429 Too Many Requests
Retry-After: 59
{"error":"too_many_attempts","message":"Too many wrong codes. A new code was generated; try again in 59 seconds."}
```

#### 3. Access without a key

```bat
curl.exe -s -i http://10.82.3.21:8080/api/v1/songs
```

```
HTTP/1.1 401 Unauthorized
www-authenticate: Bearer
content-type: application/json; charset=utf-8

{"error":"unauthorized","message":"Missing API key. Send an Authorization: Bearer <key> header."}
```

The same `401 unauthorized` comes back for a wrong or removed key.

#### 4. Self-unpair (DELETE /pair)

```bat
curl.exe -s -X DELETE http://10.82.3.21:8080/api/v1/pair -H "Authorization: Bearer %KEY%"
```

```json
{"ok":true}
```

#### 5. List songs

```bat
curl.exe -s "http://10.82.3.21:8080/api/v1/songs?offset=0&limit=50" -H "Authorization: Bearer %KEY%"
```

```json
{"total":4,"library_version":1,"songs":[{"id":"8318…","title":"Café del Mar","artist":"Energy 52", …}]}
```

#### 6. Search

`-G` with `--data-urlencode` makes curl URL-encode the query for you (this also
works for Cyrillic, Japanese and other non-ASCII text):

```bat
curl.exe -s -G "http://10.82.3.21:8080/api/v1/search" --data-urlencode "q=midnight city" --data-urlencode "offset=0" --data-urlencode "limit=25" -H "Authorization: Bearer %KEY%"
```

```bat
curl.exe -s -G "http://10.82.3.21:8080/api/v1/search" --data-urlencode "q=cafe" -H "Authorization: Bearer %KEY%"
```

#### 7. Stream a song (full file)

`-D -` prints the response headers. Without `-o`, curl writes the audio to the
console, so save it to a file:

```bat
curl.exe -s -D - -o song.mp3 "http://10.82.3.21:8080/api/v1/songs/%SONG_ID%/stream" -H "Authorization: Bearer %KEY%"
```

```
HTTP/1.1 200 OK
accept-ranges: bytes
content-length: 5754
content-type: audio/mpeg

```

#### 8. Stream a byte range

```bat
curl.exe -s -D - -o part.bin "http://10.82.3.21:8080/api/v1/songs/%SONG_ID%/stream" -H "Authorization: Bearer %KEY%" -H "Range: bytes=0-99"
```

```
HTTP/1.1 206 Partial Content
accept-ranges: bytes
content-range: bytes 0-99/5754
content-length: 100
content-type: audio/mpeg

```

Open-ended ranges (`Range: bytes=100-`) and suffix ranges (`Range: bytes=-500`)
work as usual. A range past the end of the file gives:

```
HTTP/1.1 416 Range Not Satisfiable
accept-ranges: bytes
content-range: bytes */5754
{"error":"range_not_satisfiable","message":"The requested byte range cannot be satisfied for this file."}
```

#### 9. Stream headers only (HEAD)

```bat
curl.exe -s -I "http://10.82.3.21:8080/api/v1/songs/%SONG_ID%/stream" -H "Authorization: Bearer %KEY%"
```

#### 10. Cover art

```bat
curl.exe -s -o cover.jpg -w "%{http_code} %{content_type}\n" "http://10.82.3.21:8080/api/v1/songs/%SONG_ID%/cover" -H "Authorization: Bearer %KEY%"
```

`200 image/png` or `200 image/jpeg` for a song with `"has_cover": true`; for a
song without cover art:

```
HTTP/1.1 404 Not Found
{"error":"cover_not_found","message":"This song has no embedded cover image."}
```

#### 11. Unknown song ID or endpoint

```bat
curl.exe -s "http://10.82.3.21:8080/api/v1/songs/not-a-real-id/stream" -H "Authorization: Bearer %KEY%"
curl.exe -s http://10.82.3.21:8080/api/v1/nope
```

Both return `404` with `{"error":"not_found","message":"…"}`.

---

## 7. Network behaviour and safety

- **Listening addresses.** The server binds only to the laptop's RFC 1918
  private LAN address (10/8, 172.16/12, 192.168/16) and, when present, its
  Tailscale address (100.64.0.0/10). With built-in Tailscale on, the node's
  `100.x` address is served inside the bundled userspace Tailscale helper, and
  the helper forwards tailnet connections to a random `127.0.0.1` loopback
  port owned by the same Rust HTTP server (the same router, auth and peer
  allowlist apply). That loopback port is created only while the server is
  running with built-in Tailscale on and is closed on Stop. Virtual adapters
  (Hyper-V, WSL, Docker, VMware, VirtualBox, Cloudflare WARP,
  WireGuard/OpenVPN/TAP, …) and link-local 169.254.x.x addresses are ignored
  when choosing the Wi-Fi address.
- **Mode switch.** Both addresses are bound whenever both exist, so switching
  between **Home Wi-Fi** and **Anywhere (Tailscale)** in the window only changes
  the address shown and encoded in the QR code – it works while the server is
  running.
- **Peer allowlist.** In addition to binding only those addresses, every
  request is checked: only loopback, private LAN, Tailscale CGNAT and IPv6
  private/link-local peers are served. Everything else receives `403
  forbidden`. Private LAN, Tailscale and localhost are the only accepted
  sources. (Loopback is allowed so local tools on the laptop can call the API
  through the laptop's own LAN or Tailscale address and so the built-in
  Tailscale helper can forward tailnet connections to the loopback upstream.)
- **No public exposure.** MyMusicServer never binds to a public address, never
  uses UPnP or NAT-PMP, and there is nothing to configure on your router. **Do
  not forward ports** or put the machine in a DMZ for MyMusicServer.
- **No path access.** Songs and covers can only be requested by the stable ID
  of a file that was found inside the chosen music folder during a scan. No
  endpoint accepts a path, and directory traversal, symlinks and junctions
  that leave the folder are rejected.
- **Secrets.** The 256-bit key is returned only in the `POST /pair` response;
  only each phone's SHA-256 key hash is stored. The pairing code is kept in
  memory and rotated whenever a phone pairs, a phone is removed or unpaired,
  or pairing locks out. Neither codes nor keys are written to logs or to the
  settings file.
- **Media key in URL.** When the phone streams audio or loads cover art, the
  same key travels as `?key=<key>` on the stream/cover URL. The server never
  writes request URLs to logs or disk, and the key is only reachable on the
  private LAN/Tailscale connection, but treat a copied stream URL like the key
  itself.

---

## 8. Remote access with Tailscale

With [Tailscale](https://tailscale.com) on the laptop and the phone, they join
the same private encrypted network (a *tailnet*) and can reach each other from
anywhere – no router port forwarding, no public IP, no certificates to manage.
The Windows server has **Built-in Tailscale** (a userspace node bundled inside
`MyMusicServer.exe`, the same approach as the phone app) and also still works with
the separately installed Tailscale for Windows app.

### On the laptop — built-in Tailscale (recommended, nothing to install)

1. Open MyMusicServer and go to the **Tailscale** page.
2. Turn the switch on (or press **Turn on**). The bundled helper starts and
   Tailscale's sign-in page opens in your default browser (if it did not open,
   press **Sign in** or copy the `https://login.tailscale.com/a/…` link shown in
   the sign-in box).
3. Sign in with the same account you use on the phone and approve the computer
   if Tailscale asks. Keep the window open while you finish.
4. The status changes to **Connected · 100.x.y.z**. The node is named
   `mymusic-windows` in the Tailscale admin console. The `100.x.y.z` address
   becomes the **Anywhere (Tailscale)** address automatically, and the **Server
   address** and QR code use `http://100.x.y.z:<port>`.
5. Start the server (or leave it running — turning built-in Tailscale on or off
   takes effect live). The window shows both addresses when both exist, for
   example `Listening on 10.82.3.21:8080 and 100.114.69.62:8080`.
6. The node stays signed in across restarts of MyMusicServer until you press
   **Sign out** on the Tailscale page. Signing out removes the node identity from
   `%APPDATA%\MyMusicServer\tailscale` and turns the built-in switch off.

Built-in Tailscale needs no admin rights, no Windows service, no VPN adapter
and no inbound firewall rule (the helper makes outbound connections to the
tailnet). If a separately installed Tailscale adapter is also present, turning
built-in Tailscale off falls back to it automatically.

### On the laptop — with the Tailscale for Windows app (optional alternative)

1. Install **Tailscale for Windows** from <https://tailscale.com/download/windows>
   and sign in (Google, Microsoft, GitHub, e-mail, …). Use the same account
   on the phone. Leave **Built-in Tailscale** switched off.
2. Keep Tailscale connected (tray icon → **Connected**). Confirm the address
   from a terminal:

   ```bat
   "C:\Program Files\Tailscale\tailscale.exe" ip -4
   ```

   A Tailscale IPv4 address looks like `100.64.0.0` – `100.127.255.255`
   (for example `100.114.69.62`). `tailscale status` shows the laptop and,
   later, the phone in the same tailnet.
3. Back in MyMusicServer, if the server was already running press **Stop server**,
   then **Refresh network**. As soon as a `100.64–100.127` address is found,
   **Anywhere (Tailscale)** becomes available and is selected by default, the
   amber "Tailscale not detected" note disappears, and the **Server address**
   and QR code switch to `http://100.x.y.z:<port>`.
4. Press **Start server**. The window shows both addresses, for example
   `Listening on 10.82.3.21:8080 and 100.114.69.62:8080`.
5. Make sure the Windows Firewall allows MyMusicServer on the profile of the
   Tailscale adapter (see [Windows Firewall](#4-windows-firewall)).

### On the phone

1. Turn on Tailscale on the phone — either the **Tailscale** app from the Play
   Store / App Store, or the MyMusicServer phone app's own built-in Tailscale in
   its Settings — and sign in with the **same account** as the laptop.
2. Confirm the phone says *Connected* (the Tailscale app shows a VPN key icon).
3. In the MyMusicServer phone app, connect using the address or pairing QR code
   shown in **Anywhere (Tailscale)** mode:
   - Pairing QR / URI host: `100.x.y.z` (the laptop's Tailscale address)
   - URL: `http://100.x.y.z:<port>/api/v1/...`
4. Test it while away from home (for example on mobile data, with Wi-Fi off).
   At home, the phone can use either the Tailscale address or the Home Wi-Fi
   address; switching the mode in the window changes the address and QR code
   without restarting the server.

### If it does not connect

- Open `http://100.x.y.z:<port>/api/v1/status` in the phone's browser while
  Tailscale is connected. A JSON reply means the network path works and the
  problem is in the phone app; a timeout means the network path is blocked.
- Check that both devices are signed in to the same tailnet (visible in the
  [Tailscale admin console](https://login.tailscale.com/admin/machines)). With
  built-in Tailscale the computer appears as `mymusic-windows`.
- In MyMusicServer, check the **Tailscale** page: it should say
  **Connected · 100.x.y.z**. **Sign in required** means the browser sign-in was
  not finished; **Waiting for approval in Tailscale** means an admin or device
  approval is still pending. Press **Sign in** to open a fresh login link.
- Check that MyMusicServer is running on the laptop and the laptop is awake; with
  the Tailscale for Windows app also check the firewall rule covers the
  Tailscale adapter's network profile.
- Device-to-device blocking ("AP isolation", "client isolation") on guest or
  public Wi-Fi can block Home Wi-Fi mode even on the same network; Tailscale
  does not depend on it.

---

## 9. Security notes

- **Plain HTTP.** MyMusicServer serves plain, unencrypted HTTP. Use it only on a
  **home Wi-Fi network you trust**, or over **Tailscale**, whose tailnet
  traffic is encrypted end to end (WireGuard) between your devices – that is
  why no HTTPS certificate is needed in Anywhere mode. Do not use Home Wi-Fi
  mode on open or untrusted Wi-Fi.
- **Up to two phones.** Pairing is limited to two phones; a third is refused
  with `409 already_paired` until you remove one from its phone card. Removing
  a phone immediately revokes only that phone's key and aborts its in-flight
  streams, leaving any other paired phone connected.
- **Pairing code.** The 6-digit code is shown only in the window. Five wrong
  attempts trigger a 60-second lockout and a new code, so the code cannot be
  brute-forced at speed. Only share the QR code or code with your own phone.
- **No router configuration.** Do not forward any port to this PC. Away from
  home, Tailscale alone provides access; without Tailscale the server is
  reachable only from the local network.
- **Built-in Tailscale.** The bundled helper is a userspace Tailscale node: it
  is started with an empty auth key and no inherited `TS_AUTHKEY`/`TS_AUTH_KEY`,
  so it always uses Tailscale's browser login. Its node state lives in
  `%APPDATA%\MyMusicServer\tailscale` and is removed by **Sign out**. Its only
  listener is on the tailnet port you chose, forwarding bytes to a random
  `127.0.0.1` loopback port that runs the same authenticated HTTP router; the
  browser is only opened for `https://login.tailscale.com/a/…` URLs reported by
  the helper. Third-party licenses for the helper are in
  `sidecar\THIRD_PARTY_NOTICES.md`.
- **Least exposure.** The server binds only to the detected private LAN and
  Tailscale addresses plus, only while built-in Tailscale is on and the server
  is running, a random `127.0.0.1` loopback port used by the bundled helper –
  it never binds `0.0.0.0` or a public address – and rejects any peer outside
  the private LAN, Tailscale and localhost ranges with `403 forbidden`.

---

## 10. Project layout

| Path | Contents |
| --- | --- |
| `src/main.rs` | The wry/tao WebView2 desktop window (release builds are `windows_subsystem = "windows"`), with a runtime-drawn window icon. |
| `build.rs` | Compiles `assets/MyMusicServer.ico` into the exe with `rc.exe` (when present in the Windows SDK). |
| `assets/MyMusicServer.ico` | App icon (multi-size, 16–256 px) used by the exe, installer and uninstaller. |
| `installer.nsi` | MyPlayer-style assisted NSIS installer/uninstaller script (uses `installer/include/UAC.nsh` and `installer/plugins/x86-unicode/UAC.dll`). |
| `src/desktop.rs` | Loopback-only (`127.0.0.1`) control API with a per-launch token, plus the embedded UI assets and pairing QR SVG endpoint. |
| `ui/` | The interface: `index.html`, `styles.css`, `app.js`, `favicon.svg` (compiled into the exe via `include_str!`). |
| `src/backend.rs` | Background actor that owns the server runtime: start/stop, scanning, rescan, listener tasks, status for the window. |
| `src/api.rs` | axum router, auth, pairing/listing/search/cover handlers, streaming body with revocation. |
| `src/core.rs` | Shared state: settings + pairing persistence, library, active-stream counter, cover cache. |
| `src/covers.rs` | Bounded LRU cache of recently served covers and thumbnails, with a limit on concurrent decodes. |
| `src/library.rs` | Recursive parallel scanner with an unchanged-file index, tag reading with lofty, stable IDs, search index and ranking, cover reading. |
| `src/metrics.rs` | Live process CPU/memory and server active-stream/running sampler for the Home graph. |
| `src/pairing.rs` | Pairing state machine: codes, 5-attempt lockout, key generation and hashing, epoch for revocation. |
| `src/net.rs` | LAN/Tailscale address discovery, access modes, peer allowlist, pairing URI, built-in/system address overlay. |
| `src/tailscale.rs` | Built-in Tailscale controller: embeds and unpacks the helper, line-delimited JSON IPC, status snapshots, login URL validation/browser opening. |
| `src/updater.rs` | In-app updater: fetches `update.json`, compares versions, downloads and SHA-256-verifies the portable exe, and launches the restart/swap helper. |
| `src/settings.rs` | `%APPDATA%\MyMusicServer\settings.json` load/save (atomic, BOM-tolerant), local data paths, one-time migration from legacy `MyMusicServer` folders. |
| `src/model.rs` | JSON types shared by the API and the library. |
| `sidecar/main.go` | Go helper embedding a userspace Tailscale node with `tsnet`; tailnet listener forwards raw TCP to the random loopback upstream port. |
| `sidecar/build.ps1` | Rebuilds `sidecar/bin/hometunes-tailscale.exe` (Go 1.27.5); `THIRD_PARTY_NOTICES.md` lists bundled licenses. |
| `tests/` | Integration tests (`api.rs`, `library.rs`, `backend.rs`, `performance.rs`, `tailscale_backend.rs`) and the fixture library (`tests/fixtures`). |
| `.github/workflows/release.yml` | Windows CI: tests, release build, NSIS installer, `update.json`/checksums, artifact upload and GitHub Release publishing. |

---

## 11. Troubleshooting

| Message / symptom | What to do |
| --- | --- |
| *Port … is already in use* | Another program (or a second MyMusicServer) uses that port. Stop the other program or choose another port while the server is stopped. |
| *Music folder not found* | The saved folder was moved, renamed or unplugged. Press **Choose folder** and pick it again. |
| *No network connection found* | Not connected to Wi-Fi/Ethernet and neither built-in Tailscale nor the Tailscale app is connected. Connect, sign in to built-in Tailscale (or start Tailscale), press **Refresh network**, then **Start server**. |
| *Tailscale not detected* / built-in Tailscale off or not signed in | Turn on **Built-in Tailscale** and sign in with the same account as the phone (or install/sign in Tailscale on the laptop), then refresh/start. Until then use Home Wi-Fi. |
| *Sign in required* in the Built-in Tailscale card | The browser sign-in was not finished. Press **Sign in** or open the `https://login.tailscale.com/a/…` link, approve the computer if asked, and wait for **Connected · 100.x.y.z**. |
| Built-in Tailscale says the helper could not start or exited | Check `%LOCALAPPDATA%\MyMusicServer\bin\` is writable and that security software is not blocking `hometunes-tailscale-*.exe`. Press **Sign out**, then **Turn on** / **Sign in** again to restart the helper. |
| Phone cannot reach the server at home | Same Wi-Fi network? Guest networks and AP isolation block device-to-device traffic. Allow MyMusicServer through Windows Firewall on Private networks. Check the address matches the mode shown in the window. |
| Phone cannot reach the server away from home | Tailscale connected on both devices with the same account? Mode set to Anywhere and the QR/address uses `100.x.y.z`? Laptop awake? Firewall allows the app on the Tailscale adapter's profile? |
| Phone was replaced or key lost | Press the trash button on that phone's card in **Home**, then pair again with the new code. Delete `%APPDATA%\MyMusicServer\settings.json` to remove every paired phone. |
| App does not start after a crash or odd settings | Delete `%APPDATA%\MyMusicServer\settings.json` and start again. |
