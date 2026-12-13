# Kick Lite

A lightweight desktop client written in Rust for Linux, for watching Kick.com livestreams and replays. It does not embed a web browser; it uses GTK4, libadwaita and libmpv.

## Screenshots

Home — followed channels, live status and continue watching:

<a href="docs/home.png"><img src="docs/home.png" alt="Kick Lite home page" width="800"></a>

Channel — live status, follow button and replays:

<a href="docs/channel.png"><img src="docs/channel.png" alt="Kick Lite channel page" width="800"></a>

Player — video playback with quality, speed and silence controls:

<a href="docs/player.png"><img src="docs/player.png" alt="Kick Lite video player" width="800"></a>

## Features

- Open by Kick channel name, channel URL, or VOD URL
- Play livestreams and VODs
- Multi-view: open up to four additional livestreams in mini players while one
  stream plays in the main view; click a mini player to swap the two streams
  instantly, without reloading either one (the previous stream moves back into
  a mini player). Mini players start
  muted and can be unmuted individually; they can be closed one by one or all
  at once from the menu.
- HLS quality selection; the last chosen quality is remembered for the next
  video or livestream
- Download replays in the quality of your choice and watch them later offline
  (stored under `~/.local/share/kick-lite/downloads`, listed on the home page)
- Play/pause, seeking, volume and fullscreen controls
- Live rewind (DVR): on live streams, a timeline lets you rewind to the start
  of the stream and back; a LIVE button jumps back to the low-latency live
  edge. Works while the channel's ongoing recording is available; otherwise the
  live player is unchanged. (Mini players are unaffected.)
- Live catch-up: pause a stream and pick a speed above 1x (or tap the LIVE
  badge) to catch back up; playback automatically returns to 1x once the live
  edge is reached
- Skip silent parts in replays (VOD), can be toggled on/off
- Silence threshold (dB) and minimum silence duration adjustable from the menu
- Discord Rich Presence while watching a livestream or a replay (off by default,
  toggle from the app menu)
- Keeps the computer awake while a stream or video is playing; the inhibition is
  released when playback is paused, stopped or the app exits
- Store followed channels in `~/.config/kick-lite/config.json`
- Wayland and X11 support
- Does not load visual thumbnails or chat; keeps memory usage low

## Requirements

On Arch/CachyOS:

```bash
sudo pacman -S --needed rust gtk4 libadwaita mpv libepoxy
```

Package names may differ on your distribution. When building, the development files for GTK4, libadwaita, libmpv and OpenGL/EGL must be discoverable through `pkg-config`.

## Building and running

```bash
cargo build --release
./target/release/kick-lite
./target/release/kick-lite xqc
./target/release/kick-lite 'https://kick.com/xqc?video=VOD_ID'
```

The application uses Kick's public, unofficial API endpoints. If Kick's API or Cloudflare policy changes, channel/VOD information may no longer be retrievable. Since there is no public, stable API for the live channel list, channels must be opened by name.

## Shortcuts

| Shortcut | Action |
| --- | --- |
| `Space` | Play / pause |
| `M` | Mute / unmute |
| `F` | Fullscreen |
| `Esc` | Back from player / exit fullscreen |
| `←` / `→` | Seek 5 seconds backward / forward |

To add a stream to multi-view, use the **+** button on a live channel card on the
home page, or **Open in mini player** on a channel page. These controls appear
only while at least one stream is already playing. Clicking one opens the
player screen: the current stream stays in the main view and the new one
appears as a mini tile. Click a mini player to make it the focused stream.

## Sleep / suspend while watching

Kick Lite automatically prevents the system from going to sleep while any
stream is actively playing, in the main view or in a mini player. As soon as
you pause, stop or close the stream (or quit the app), the inhibition is
released and the machine can sleep normally again. No configuration is needed.

On Linux this is done through D-Bus: the freedesktop ScreenSaver inhibitor on
the session bus and, where permitted, logind's `sleep` inhibitor on the system
bus. Both are best-effort; if neither service is available, playback continues
as usual and only the desktop's own idle timeout applies.

## Discord Rich Presence

Open the app menu (three dots) and enable **Discord Rich Presence**. It starts
**disabled** and the choice is saved in `~/.config/kick-lite/config.json`.
While enabled, the stream title, channel, whether it is live or a replay and
the playback time are shown in Discord as long as something is playing (full
view or a mini player). The status is cleared when playback stops or the app
exits.

The desktop Discord client must be running; the feature talks to its local IPC
socket and needs no additional libraries. The registered Discord Application
ID is `CLIENT_ID` in `src/discord.rs`. To use your own Discord app, replace it
with the ID from https://discord.com/developers/applications. You may also
upload an image named `kicklite` to that app's Art Assets to give the presence
an icon (without it, only the text and time are shown).

## Installation

### Arch Linux / CachyOS (AUR)

```bash
yay -S kick-lite
# or
paru -S kick-lite
```

To build from the AUR source package without a helper:

```bash
git clone https://aur.archlinux.org/kick-lite.git
cd kick-lite
makepkg -si
```

### Local user install

To install for the local user:

```bash
./install.sh
```

This copies the binary to `~/.local/bin`, the desktop file to `~/.local/share/applications`, and the icon to `~/.local/share/icons/hicolor/scalable/apps`.

## License

MIT
