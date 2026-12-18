# strync

Syncs a Guitar Pro score with a recording, automatically.

1. Start strync and drop in a `.gp` file and a recording (MP3, OGG, WAV or FLAC).
2. Press **Align** and wait a few seconds.
3. Check the red bars by ear. Turn up **Click** or **Notes** to hear whether the score matches.
4. **Save as…** writes a new `.gp` with the recording and sync points inside. Open it in Guitar Pro 8.

Older files (`.gp3`–`.gp5`, `.gpx`) can't store audio: open them in Guitar Pro and save them as `.gp` first.
The original file is never changed.

On Windows, the first start may show "Windows protected your PC", because the program isn't signed. Choose
*More info*, then *Run anyway*.

## Fixing a sync

| | |
|---|---|
| Drag a marker | move it; snaps to detected beats (blue ticks) unless Shift is held |
| Double-click | add a marker on the nearest beat of the score |
| Right-click or `L` | lock or unlock a marker |
| Arrow keys, `Delete` | nudge the selected marker by 5 ms, remove it |
| Drag along the bar numbers | loop those bars |
| `Space`, `N` | play or pause, jump to the next uncertain bar |
| Wheel, Ctrl+wheel | scroll, zoom |

Everything is off by a beat? Use **Move score**. Only one part is wrong? Put one or two markers there right
(yellow means locked) and press **Re-align**: the rest is computed again around them.

It works best when the tab follows the recording's structure. If the recording has an extra chorus or the tab
skips a solo, the bars around that place will be wrong.

## Development

    cargo run --release -p strync -- [score.gp] [recording]
    cargo test --release
    cargo run --release -p strync-cli -- align score.gp recording.mp3

`strync` also takes the files to open as arguments. Where Linux has no system file dialog (WSL, minimal desktops),
it shows its own.

Linux builds need the ALSA headers (`libasound2-dev`). `crates/strync-core/src/align.rs` explains the method.
`strync-cli eval` measures accuracy against hand-synced files; list their paths in a text file. Keep such
files in `private/`, which git ignores.

## Licence

strync is released under the [MIT licence](LICENSE). It includes the beat tracker
[Beat This!](https://github.com/CPJKU/beat_this) and other open-source software, listed with their licences in
[THIRD_PARTY.md](THIRD_PARTY.md). After changing dependencies, update that file with `python3 tools/third_party.py`.

strync is an independent project, not affiliated with or endorsed by Arobas Music. Guitar Pro is their trademark.
Please don't attach tabs or recordings you don't have the rights to when reporting problems.
