# HomeTunes

HomeTunes is a small music server for Windows with a desktop window. You pick a
folder of music on your laptop, it scans the songs, shows a 6-digit pairing code
and a QR code, and then streams your library to **one** paired phone over your
home Wi-Fi or, when Tailscale is running, from anywhere.

- Single windowed `HomeTunes.exe`, no console window, no installer, no services.
- This repository contains the **server only**. The phone app is a separate
  client that speaks the HTTP API described below.
- The server listens only on private LAN and Tailscale addresses, accepts only
  private LAN / Tailscale / localhost clients, and never touches your music
  files (they are only ever read).

---

## 1. Requirements

| What | Why |
| --- | --- |
| Windows 10 or 11 (x64) | The app is a Windows desktop binary. |
| Rust (stable) via [rustup](https://rustup.rs) | To build. Built and tested with Rust 1.100.1 (`x86_64-pc-windows-msvc`). |
| Visual Studio **Build Tools for Visual Studio** with the **Desktop development with C++** workload | The MSVC linker, Windows SDK and C++ headers that Rust needs on Windows. |
| Tailscale (optional) | Only if you want to listen from outside your home Wi-Fi. |

Nothing else is needed at runtime: the `.exe` is self-contained and statically
links the C runtime. `ffmpeg` is **not** required (it was only used once to
create the test fixtures in `tests\fixtures`).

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

3. **Tailscale (optional).** See [Remote access with Tailscale](#8-remote-access-with-tailscale).

---

## 2. Build and test

From the project folder (`C:\Users\rakes\Documents\server`):

```bat
cargo build --release
```

The result is one file:

```
target\release\HomeTunes.exe
```

Release builds use the Windows GUI subsystem, so double-clicking the `.exe`
opens the window without any console window behind it.

Run the automated tests:

```bat
cargo test
```

The suite has 52 tests (18 unit tests, 17 API tests, 4 backend/lifecycle tests,
13 library tests) and covers, among other things: pairing and key hashing,
the one-client limit (including simultaneous pairing attempts), the 5-attempt
lockout and code rotation, unauthenticated access, search (accents, case,
partial words, non-Latin scripts, ranking, 10,000-song performance), Range
requests (200 / 206 / 416), concurrent streams, stream cancellation when the
phone is removed, rescanning while running, peer allowlisting, Tailscale/LAN
address selection, and the start/stop/restore lifecycle. The integration tests
spin up real servers on loopback ports and use a small fixture library in
`tests\fixtures`.

---

## 3. Using the window

1. **Start `HomeTunes.exe`.**
2. **Music folder.** Press **Choose Folder…** and pick the top folder of your
   music. `.mp3` and `.m4a` files in every subfolder are included.
3. **Connection.**
   - **Port** – default `8080`. It can only be changed while the server is
     stopped.
   - **Home Wi-Fi / Anywhere (Tailscale)** – which address the phone should
     use. If Tailscale is detected, **Anywhere (Tailscale)** is selected by
     default. If Tailscale is not found, an amber note explains how to set it
     up and Home Wi-Fi stays selected.
   - **Server address** shows the exact URL for the selected mode. When the
     server is running, **Listening on** lists every address it is bound to
     (the Wi-Fi address and the Tailscale address are both served whenever
     both exist).
   - **Start server** scans the folder and starts listening. **Stop server**
     stops listening and cancels active streams.
   - **Refresh network** re-detects Wi-Fi and Tailscale addresses. It is
     available while the server is stopped.
4. **Status pill** (top right) is always one of:
   `Stopped`, `Scanning`, `Waiting for phone`, `Paired`, `Streaming`, `Error`.
   Problems (port already in use, folder missing, no network address, cannot
   write settings) appear in a red **NEEDS ATTENTION** banner above the cards.
   Scanning, rescanning and streaming all happen off the UI thread, so the
   window stays responsive.
5. **Phone pairing.**
   - While waiting for a phone you see the 6-digit pairing code, the QR code
     and the URI it encodes:
     `hometunes://pair?host=<ip>&port=<port>&code=<code>`.
   - Enter the code (or scan the QR code) in the HomeTunes phone app. The first
     phone that sends the right code pairs and receives a random 256-bit key.
     Every other phone is refused with `409 already_paired`, including
     simultaneous attempts.
   - After pairing, the card shows the phone's name and a **Remove Phone**
     button. Removing the phone invalidates its key immediately, cuts any
     stream that is still downloading, saves the change and creates a fresh
     pairing code.
   - After 5 wrong codes, pairing is paused for 60 seconds, the code is rotated,
     and the card shows a live countdown. During the pause every attempt is
     refused with `429 too_many_attempts`.
6. **Library.** Shows **Songs found** and **Files skipped** (unreadable or
   invalid audio files). **Rescan** picks up added or removed songs even while
   the server is running; `library_version` only increases when the library
   content actually changed.
7. **Closing the window** stops the server and exits. Nothing runs in the
   background.

### Saved settings

Settings live in:

```
%APPDATA%\HomeTunes\settings.json
```

They are written atomically (temp file + rename) and restored on the next
launch: the **music folder**, the **port**, and the **pairing** (phone name and
the SHA-256 hash of its key, never the key itself). The pairing code is never
written to disk, and neither codes nor keys are ever logged. The connection
mode is not saved; it is chosen again from the addresses found at launch.

A damaged or unreadable settings file never prevents startup – HomeTunes falls
back to defaults (no folder, port 8080, unpaired). Delete the file to reset
everything, including the paired phone.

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

---

## 4. Windows Firewall

The first time you press **Start server**, Windows may show a *Windows Security
Alert* for `HomeTunes.exe`. Tick **Private networks** and click **Allow
access**. If you use Tailscale and the Tailscale adapter is classified as a
Public network on your PC, tick **Public networks** as well – HomeTunes still
only listens on the private LAN and Tailscale addresses and rejects any peer
outside private LAN / Tailscale / localhost, so this does not expose it to the
internet.

If no prompt appeared (or you dismissed it), add a rule from an **administrator**
Command Prompt, using the full path to your built `.exe`:

```bat
netsh advfirewall firewall add rule name="HomeTunes" dir=in action=allow program="C:\Users\<you>\Documents\server\target\release\HomeTunes.exe" enable=yes profile=private
```

If Tailscale connections are blocked and your Tailscale adapter is on the
Public profile, either allow the app for that profile too:

```bat
netsh advfirewall firewall add rule name="HomeTunes (Tailscale)" dir=in action=allow program="C:\Users\<you>\Documents\server\target\release\HomeTunes.exe" enable=yes profile=public
```

Remove the rules later with:

```bat
netsh advfirewall firewall delete rule name="HomeTunes"
netsh advfirewall firewall delete rule name="HomeTunes (Tailscale)"
```

Because the rule is tied to the program, changing the port does not require a
new rule. If you move or rebuild the `.exe` somewhere else, point the rule at
the new path.

---

## 5. Keeping the laptop awake

If the laptop sleeps, the phone loses its connection. While you are using
HomeTunes as a server:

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
- Tailscale runs as a Windows service and reconnects on its own after network
  changes, but the laptop still has to be awake for the phone to reach it.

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
| `already_paired` | 409 | A phone is already paired. |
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
256 bits). The server stores only its SHA-256 hash. Losing the key or removing
the phone means pairing again.

### Endpoints

| Method and path | Auth | Result |
| --- | --- | --- |
| `GET /api/v1/status` | none | `200 {"name":"HomeTunes","version":"0.1.0","paired":false}` |
| `POST /api/v1/pair` | none | Body `{"code":"123456","device_name":"Pixel 9"}`. `200 {"key":"<64 hex>"}` on success. Errors: `401 invalid_code`, `409 already_paired`, `429 too_many_attempts`, `400 bad_request`, `500 storage_error`. |
| `DELETE /api/v1/pair` | key | Client self-unpair. `200 {"ok":true}`. The key is invalidated at once and a new pairing code is generated. |
| `GET /api/v1/songs?offset=0&limit=100` | key | `200 {"total":4,"library_version":1,"songs":[ … ]}` |
| `GET /api/v1/search?q=…&offset=0&limit=100` | key | Same shape as `/songs`. Without `q` (or with an empty `q`) it lists the library in normal order. |
| `GET /api/v1/songs/{id}/stream` | key | The audio file. Supports `HEAD`, `Range`, conditional requests. |
| `GET /api/v1/songs/{id}/cover` | key | Embedded cover art (`200`, `Content-Type: image/jpeg` or `image/png`), or `404 cover_not_found`. |

**Pairing rules.** `code` is trimmed; `device_name` is trimmed, control
characters are stripped, and it must be 1–80 characters. The first phone with
the right code pairs; while a phone is paired every `POST /pair` returns
`409 already_paired`. The 5th consecutive wrong code returns `401
invalid_code` and starts a 60-second lockout with a newly generated code; any
attempt during the lockout returns `429 too_many_attempts` with
`Retry-After`, even with the correct code. After the lockout ends, the phone
must use the new code shown in the window. A successful pairing or
`Remove Phone` resets the attempt counter.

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
- Removing the phone (or `DELETE /pair`) changes the pairing epoch; any stream
  still in progress is ended at the next chunk.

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
{"name":"HomeTunes","version":"0.1.0","paired":false}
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
{"error":"already_paired","message":"This server is already paired with a phone. Remove the phone before pairing another."}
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
  Tailscale address (100.64.0.0/10). Virtual adapters (Hyper-V, WSL, Docker,
  VMware, VirtualBox, Cloudflare WARP, WireGuard/OpenVPN/TAP, …) and link-local
  169.254.x.x addresses are ignored when choosing the Wi-Fi address.
- **Mode switch.** Both addresses are bound whenever both exist, so switching
  between **Home Wi-Fi** and **Anywhere (Tailscale)** in the window only changes
  the address shown and encoded in the QR code – it works while the server is
  running.
- **Peer allowlist.** In addition to binding only those addresses, every
  request is checked: only loopback, private LAN, Tailscale CGNAT and IPv6
  private/link-local peers are served. Everything else receives `403
  forbidden`. Private LAN, Tailscale and localhost are the only accepted
  sources. (Loopback is allowed so local tools on the laptop can call the API
  through the laptop's own LAN or Tailscale address.)
- **No public exposure.** HomeTunes never binds to a public address, never
  uses UPnP or NAT-PMP, and there is nothing to configure on your router. **Do
  not forward ports** or put the machine in a DMZ for HomeTunes.
- **No path access.** Songs and covers can only be requested by the stable ID
  of a file that was found inside the chosen music folder during a scan. No
  endpoint accepts a path, and directory traversal, symlinks and junctions
  that leave the folder are rejected.
- **Secrets.** The 256-bit key is returned only in the `POST /pair` response;
  only its SHA-256 hash is stored. The pairing code is kept in memory and
  rotated on Remove Phone, on lockout, and on unpair. Neither codes nor keys
  are written to logs or to the settings file.

---

## 8. Remote access with Tailscale

With [Tailscale](https://tailscale.com) on the laptop and the phone, they join
the same private encrypted network (a *tailnet*) and can reach each other from
anywhere – no router port forwarding, no public IP, no certificates to manage.
HomeTunes detects the Tailscale address automatically.

### On the laptop

1. Install **Tailscale for Windows** from <https://tailscale.com/download/windows>
   and sign in (Google, Microsoft, GitHub, e-mail, …). Use the same account
   on the phone.
2. Keep Tailscale connected (tray icon → **Connected**). Confirm the address
   from a terminal:

   ```bat
   "C:\Program Files\Tailscale\tailscale.exe" ip -4
   ```

   A Tailscale IPv4 address looks like `100.64.0.0` – `100.127.255.255`
   (for example `100.114.69.62`). `tailscale status` shows the laptop and,
   later, the phone in the same tailnet.
3. Back in HomeTunes, if the server was already running press **Stop server**,
   then **Refresh network**. As soon as a `100.64–100.127` address is found,
   **Anywhere (Tailscale)** becomes available and is selected by default, the
   amber "Tailscale not detected" note disappears, and the **Server address**
   and QR code switch to `http://100.x.y.z:<port>`.
4. Press **Start server**. The window shows both addresses, for example
   `Listening on 10.82.3.21:8080 and 100.114.69.62:8080`.
5. Make sure the Windows Firewall allows HomeTunes on the profile of the
   Tailscale adapter (see [Windows Firewall](#4-windows-firewall)).

### On the phone

1. Install **Tailscale** from the Play Store or App Store and sign in with the
   **same account** as the laptop.
2. Turn the Tailscale switch **on** and confirm the phone says *Connected* (the
   phone shows a VPN key icon).
3. In the HomeTunes phone app, connect using the address or pairing QR code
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
  [Tailscale admin console](https://login.tailscale.com/admin/machines)).
- Check that HomeTunes is running on the laptop, the laptop is awake, and the
  firewall rule covers the Tailscale adapter's network profile.
- Device-to-device blocking ("AP isolation", "client isolation") on guest or
  public Wi-Fi can block Home Wi-Fi mode even on the same network; Tailscale
  does not depend on it.

---

## 9. Security notes

- **Plain HTTP.** HomeTunes serves plain, unencrypted HTTP. Use it only on a
  **home Wi-Fi network you trust**, or over **Tailscale**, whose tailnet
  traffic is encrypted end to end (WireGuard) between your devices – that is
  why no HTTPS certificate is needed in Anywhere mode. Do not use Home Wi-Fi
  mode on open or untrusted Wi-Fi.
- **One phone only.** Pairing is limited to a single phone; every other phone
  is refused until you press **Remove Phone**, which immediately revokes the
  key and aborts in-flight streams.
- **Pairing code.** The 6-digit code is shown only in the window. Five wrong
  attempts trigger a 60-second lockout and a new code, so the code cannot be
  brute-forced at speed. Only share the QR code or code with your own phone.
- **No router configuration.** Do not forward any port to this PC. Away from
  home, Tailscale alone provides access; without Tailscale the server is
  reachable only from the local network.
- **Least exposure.** The server binds only to the detected private LAN and
  Tailscale addresses – it never binds `0.0.0.0`, a public address or the
  loopback interface – and rejects any peer outside the private LAN, Tailscale
  and localhost ranges with `403 forbidden`.

---

## 10. Project layout

| Path | Contents |
| --- | --- |
| `src/main.rs` | The egui/eframe desktop window (release builds are `windows_subsystem = "windows"`). |
| `src/backend.rs` | Background actor that owns the server runtime: start/stop, scanning, rescan, listener tasks, status for the window. |
| `src/api.rs` | axum router, auth, pairing/listing/search/cover handlers, streaming body with revocation. |
| `src/core.rs` | Shared state: settings + pairing persistence, library, active-stream counter. |
| `src/library.rs` | Recursive scanner, tag reading with lofty, stable IDs, search index and ranking, cover reading. |
| `src/pairing.rs` | Pairing state machine: codes, 5-attempt lockout, key generation and hashing, epoch for revocation. |
| `src/net.rs` | LAN/Tailscale address discovery, access modes, peer allowlist, pairing URI. |
| `src/settings.rs` | `%APPDATA%\HomeTunes\settings.json` load/save (atomic, BOM-tolerant). |
| `src/model.rs` | JSON types shared by the API and the library. |
| `tests/` | Integration tests (`api.rs`, `library.rs`, `backend.rs`) and the fixture library (`tests/fixtures`). |

---

## 11. Troubleshooting

| Message / symptom | What to do |
| --- | --- |
| *Port … is already in use* | Another program (or a second HomeTunes) uses that port. Stop the other program or choose another port while the server is stopped. |
| *Music folder not found* | The saved folder was moved, renamed or unplugged. Press **Choose Folder…** and pick it again. |
| *No network connection found* | Not connected to Wi-Fi/Ethernet and Tailscale is not running. Connect, press **Refresh network**, then **Start server**. |
| *Tailscale not detected* | Install/sign in on laptop and phone and turn Tailscale on. Stop the server if it is running, press **Refresh network**, then **Start server** again. Until then use Home Wi-Fi. |
| Phone cannot reach the server at home | Same Wi-Fi network? Guest networks and AP isolation block device-to-device traffic. Allow HomeTunes through Windows Firewall on Private networks. Check the address matches the mode shown in the window. |
| Phone cannot reach the server away from home | Tailscale connected on both devices with the same account? Mode set to Anywhere and the QR/address uses `100.x.y.z`? Laptop awake? Firewall allows the app on the Tailscale adapter's profile? |
| Phone was replaced or key lost | Press **Remove Phone** in the window, then pair again with the new code. |
| App does not start after a crash or odd settings | Delete `%APPDATA%\HomeTunes\settings.json` and start again. |
