# EON Music

Standalone music player for **EON OS / EON-DE** (custom Rust + GTK4 + Libadwaita fork of Amberol 2026.1).

## Features
- **Cinema Full-Bleed Artist Backdrop**: wide `820×510` layout with crisp white-outlined circular transport controls (**Shuffle · Prev · Play/Pause · Next · Repeat**), bottom-right cover art, and bottom readability scrim.
- **Dynamic 6–8 Artist Photo Gallery**: automatically resolves up to 8 high-resolution artist photos (local folder → persistent disk cache `~/.cache/eon-music/artists/` → Wikipedia / Wikimedia Commons / Deezer / MusicBrainz) with full offline support.
- **Ken Burns Living Motion**: GPU-accelerated smooth slow zoom-in / zoom-out (`1.00× ↔ 1.11×`) + 1.5s cubic crossfade between photos while playing, pausing cleanly with zero CPU wakeups when paused.
- **EON Control Center Integration**: full MPRIS2 D-Bus playback, shuffle, repeat, and cover sync.
- **Custom EON Music Icon**: bundled in `data/icons/hicolor/scalable/apps/eon-music.svg` (`io.bassi.Amberol.svg`).

## Build
```bash
./scripts/build.sh
```
When sibling `../EON-DE` is present, this automatically builds inside the Alpine 3.25 `musl` container and installs `eon-music` + `amberol.gresource` into `../EON-DE/build/`.

## License
GPL-3.0-or-later (inherited from Amberol by Emmanuele Bassi).
