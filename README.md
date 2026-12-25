# VidyaClips

Instant-replay recorder for Windows. It continuously encodes the screen into a
ring buffer in RAM and writes the last N seconds to an MP4 the moment you press
a hotkey. No editor, no overlay, no injection: capture is passive Desktop
Duplication (or Windows Graphics Capture as a fallback), encoding is the GPU's
own H.264/HEVC encoder.

Built for a 1080p / 120 fps gaming box (AMD RX 6600): 1080p120 HEVC at 30 Mbps
costs a few percent of the GPU and about 170 MB of RAM for a 30 second buffer.

## Quick start

1. Download the standalone `VidyaClips.exe` from the latest GitHub Release, or
   build it with `cargo build --release --bin vidyaclips`.
2. Run `VidyaClips.exe`. It asks once where clips should go, then a tray icon
   appears and the buffer starts.
3. Play in **windowed** or **borderless/windowed fullscreen** mode.
4. Press the recording hotkey (`Ctrl+Alt+F10` by default) to save the last 30
   seconds, or the short hotkey (`Ctrl+Alt+F9`) for the last 15. Both are
   configurable in Settings. A toast shows the saved clip's name and length (it
   can be turned off, and its sound too, in Settings).

The first time it runs, VidyaClips asks where clips should go and remembers the
answer. Left- or right-click the tray icon for:

| Item | What it does |
| --- | --- |
| Save last 30 s | Same as the main hotkey |
| Save last 15 s | Same as the short hotkey |
| Take screenshot | Same as the screenshot hotkey (needs the buffer running) |
| Start/Stop buffer | Frees the GPU encoder without closing the app |
| Settings... | Native settings window |
| Open clips folder | Opens the output folder in Explorer |
| Exit | Stops the buffer and closes |

The hotkeys save clips directly; either tray-icon click opens the menu.

### Screenshots

The screenshot hotkey (`Ctrl+Alt+F8` by default) saves a PNG or JPEG of the
screen, in its own folder (Pictures by default) with its own filename template.
It can be turned off completely in the *Screenshots* tab of Settings, and it has
its own toast switch.

Screenshots reuse the replay buffer's newest frame rather than starting a second
capture, so taking one does not interrupt the buffer, and the buffer must be
running. PrtScrn can be the screenshot hotkey. While VidyaClips runs, a bare
PrtScrn press is taken for the screenshot and does not reach Windows, so the
Snipping Tool and other apps do not see that key. Combinations such as
Ctrl+PrtScrn still reach Windows. A bare PrtScrn screenshot is also copied to
the clipboard, as Windows' own PrtScn does, so it pastes straight into other
apps. The toast is kept out of screenshots by the same mechanism as clip toasts.

To set PrtScrn as the hotkey, click the hotkey field in the Screenshots tab and
press the key. The field takes PrtScrn while it has focus, so this works even
though Windows normally takes that key.

## Settings

Settings are stored in `%APPDATA%\vidyaclips\config.toml` and are edited from the
tray menu. Every value is clamped on load, so a hand-edited
typo cannot produce a zero-length buffer or a broken encoder configuration.
Changing anything that
affects capture or encoding restarts the worker; changing only the output folder,
hotkeys, or notification position applies immediately.

| Key | Default | Notes |
| --- | --- | --- |
| `clip_secs` | `30` | Length saved by the main hotkey (3–180 s) |
| `short_clip_secs` | `15` | Length saved by the short hotkey |
| `codec` | `"hevc"` | `hevc` or `h264` |
| `fps` | `120` | Nominal frame rate; capture follows the display's updates |
| `bitrate_mbps` | `30` | Peak bitrate (5–120 Mbps) |
| `rate_control` | `"vbr"` | `vbr`, `quality` or `cbr` |
| `quality` | `70` | 0–100, used by the quality-based modes |
| `width`, `height` | `1920`, `1080` | Encode size; source is scaled if needed |
| `monitor` | `"primary"` | `primary` or a zero-based display index |
| `capture` | `"auto"` | `auto`, `desktop_dup` or `wgc` (see below) |
| `audio_game` | `true` | WASAPI loopback (system audio) |
| `audio_mic` | `false` | Default microphone |
| `game_gain`, `mic_gain` | `1.0` | Linear gain, 0–8 |
| `audio_kbps` | `192` | AAC-LC bitrate, 64–320 |
| `out_dir` | Your Videos folder | Asked on first launch; created on the first save |
| `filename` | `%windowname%_%fulldate%_%time%` | Name template for new clips (see below) |
| `hotkey_save` | `Ctrl+Alt+F10` | Bare keys like `F8` work too; keys reserved by Windows need a modifier |
| `hotkey_short` | `Ctrl+Alt+F9` | Must differ from the main hotkey |
| `screenshot_enabled` | `true` | Turns screenshots and their hotkey on or off |
| `hotkey_screenshot` | `Ctrl+Alt+F8` | PrtScrn is allowed here; must differ from the clip hotkeys |
| `screenshot_format` | `"png"` | `png` or `jpg` |
| `screenshot_jpeg_quality` | `90` | JPEG quality, 60–100; ignored for PNG |
| `screenshot_dir` | Your Pictures folder | Separate from the clips folder |
| `screenshot_filename` | `screenshot_%fulldate%_%time%` | Same tokens as `filename` |
| `screenshot_toast` | `true` | Show a toast after a screenshot is saved |
| `toast_position` | `"top_right"` | `top_left`, `top_right`, `bottom_left`, `bottom_right`, or `custom` |
| `toast_x`, `toast_y` | `24`, `24` | Custom toast position in pixels from the screen's upper-left |
| `toast_enabled` | `true` | Show the notification toast |
| `toast_sound` | `true` | Play the click when a clip is saved |
| `autostart` | `true` | Start the buffer when the app launches |

### Notifications

The toast is excluded from screen capture, so saving a clip a second after
another one no longer burns the first toast into the new clip — the notification
is on your screen but not in the file. Windows only grants that to a window that
is not layered, so the toast is a plain opaque window shaped by a window region
instead of a translucent, fading one: it appears and disappears rather than
fading in and out. Where Windows cannot hide a window from captures without
leaving a mark (before 10 version 2004), VidyaClips skips the toast and still
plays the click, because a clean clip matters more than the notification.
`vidyaclips.log` says which of the two happened, once per run, next to the
version it started as.

The click is played through the default audio device, so it does end up in the
buffer's audio track; turn off `toast_sound` (or the toast itself) if that
matters.

### Filenames

`filename` is a plain-text template, not a pattern language: each token below is
replaced with its value when the clip is written, and everything else is kept as
typed. The default, `%windowname%_%fulldate%_%time%`, produces names like
`Sons of the Forest_2026-12-13_20-01-44.mp4`; with no window in front it falls
back to `2026-12-13_20-01-44.mp4`. Anything that is not a token is ordinary
text, so it can be deleted or changed like anything else. The Settings window
has a *Default* button that restores it, a `?` button next to the field opens a
small popup listing every token, and *Test toast* shows a sample with the
template you typed.

| Token | Becomes |
| --- | --- |
| `%fulldate%` | `2026-12-13` |
| `%time%` | `20-01-44` |
| `%year%`, `%month%`, `%day%` | `2026`, `12`, `13` |
| `%hour%`, `%minute%`, `%second%` | `20`, `01`, `44` |
| `%windowname%` | Title of the window in front when you saved, e.g. `Sons of the Forest` |
| `%process%` | Program behind it, e.g. `SonsOfTheForest` |

Characters Windows does not allow in file names are replaced with `-`, repeated
spaces are collapsed, and a very long name is cut at 120 characters. Names that
would repeat (a template without a time token) get `_1`, `_2`, ... appended
instead of overwriting. Unknown tokens are left as they are, so a typo is easy
to spot. A config still holding one of the older default names is moved to the
current default on load; a name you typed yourself is never touched.

The log lives in `%APPDATA%\vidyaclips\vidyaclips.log`. It is capped at 200 kB:
once it fills up, the oldest lines are dropped so the most recent entries — the
ones that explain a problem — are always there.

To start VidyaClips at login, put a shortcut to `vidyaclips.exe` in
`shell:startup`.

## Command-line harness

The tray app is a Windows-subsystem binary, so it cannot be used from a shell.
`vidyaclips-cli.exe` is a separate console binary that drives the same pipeline
without the GUI. It is a test harness, not a second product.

```text
vidyaclips-cli monitors
vidyaclips-cli audio [--seconds N] [--mic]
vidyaclips-cli synth [--seconds N] [--clip S] [--codec hevc|h264] [--tone] [--out PATH]
vidyaclips-cli capture [--seconds N] [--clip S] [--monitor primary|INDEX] [--capture auto|dup|wgc] [--out PATH]
```

`synth` generates a moving pattern and runs capture→convert→encode→mux end to
end, so it proves the pipeline without a display or a game. `capture` records a
real monitor. `audio` only measures levels and writes nothing.

## How it works

```text
DXGI Desktop Duplication or Windows Graphics Capture (GPU texture)
        │  AcquireNextFrame / free-threaded frame pool
        ▼
D3D11 BGRA → NV12 pixel shader (BT.709 limited range)
        ▼
Media Foundation hardware MFT (AMDh265Encoder / AMDh264Encoder, async)
        ▼
keyframe-anchored packet ring in RAM ──► snapshot on hotkey
                                              │
WASAPI loopback + mic → PCM ring ─────────────┤  (saver thread)
                                              ▼
                                    AAC-LC encode + MP4 mux
                                              ▼
                                    write .mp4.part, rename to .mp4
```

- Packets are kept in an encoded ring bounded by both time and bytes. The ring
  always retains at least one full GOP, so a clip always starts on a keyframe.
- A save on the hotkey path is a memcpy of the encoded packets and PCM window.
  Audio encode and muxing happen on a short-lived saver thread, so pressing the
  hotkey never stalls capture.
- The MP4 is hand-muxed (`ftyp` → `mdat` → `moov`), with one chunk per track and
  patchable `stco` offsets. Audio uses `mp4a`/`esds` with an AAC-LC
  AudioSpecificConfig.
- Two capture backends share one interface. **Desktop Duplication** is the
  default: it reads the composed desktop directly, with no capture border, and
  re-creates itself when a display change or lock screen invalidates it.
  **Windows Graphics Capture** is the fallback (and the only option if the
  display is driven by a different GPU than the encoder). On Windows 10 WGC
  always draws its yellow border because the API that hides it only exists from
  build 20348; that border is the reason Desktop Duplication is preferred.
- When nothing on screen changes, neither API delivers new pixels. VidyaClips
  duplicates the newest frame about ten times a second so a clip taken after a
  pause still covers the requested wall-clock span.
- Sample durations come from timestamp deltas, so variable frame delivery and
  duplicated frames stay in sync with real time.
- If the encoder ever wedges (no encoded frames while capture is healthy), the
  buffer would otherwise freeze on an old segment while looking full.
  VidyaClips detects the missing packets, refuses saves, and rebuilds the
  encoder — escalating to a fresh GPU device and capture source if needed.
  A `heartbeat:` line every 30 s in the log records frame/packet counters and
  ages for diagnosing stalls.

## Limitations and design choices

- **Windowed/borderless only.** Exclusive fullscreen bypasses the desktop
  compositor and would require hooking the game; that is out of scope and would
  be anti-cheat hostile. If a game does take the display exclusively, capture
  stalls: VidyaClips pauses the buffer, warns once ("capture stalled"), and
  refuses saves instead of writing the last frame over and over — switch the
  game to borderless/windowed, or exit fullscreen, and capture recovers.
- **Passive capture only.** No DLL injection, no API hooks, no overlay. Both
  capture paths are documented OS APIs and never touch the game process.
- No AV1: the RX 6600 has no AV1 encoder. H.264 and HEVC are hardware encoded.
- The cursor is not captured; clips are clean gameplay frames.
- One monitor at a time, chosen in Settings.
- Clip length is a lower bound: a clip starts on the keyframe at or before the
  cut, so it can run up to one GOP (about a second) longer than requested.
- Audio and video are independent clocks (QPC / SystemRelativeTime). The PCM
  window is trimmed to the video window at save time.

## AI disclosure

This is a personal project, built for my own use; it is not intended or
promised to be a supported tool for other people. It was built
100% using AI.

If you find it useful, feel free to use, modify, share, or redistribute it.
Third-party components may have their own license terms; check those terms
before using or redistributing them.
