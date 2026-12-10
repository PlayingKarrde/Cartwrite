# Cartwrite

Cartwrite packs a Nintendo Switch game, its update and its DLC into a single XCI file. It is a
desktop app for Windows, Linux and macOS, written in Rust.

The usual use is keeping a library of XCIs up to date. When a new update or DLC comes out, drop
it into Cartwrite along with the XCI you already have, and it builds a new XCI with everything in
it.

![Start screen](docs/screenshots/start.png)

## Features

- Reads NSP, NSZ, XCI, XCZ and NUP files, including XCIs that Cartwrite or NSC_Builder made earlier.
- Groups everything by game automatically and keeps only the newest update and the newest
  version of each DLC. Older and duplicate copies are listed but left out.
- Shows each game's name, icon, publisher and version before you build, so you can check what
  will go into the XCI and untick anything you don't want.
- Converts content that relies on a ticket to the standard encryption that game cards use,
  since an XCI has no place for tickets.
- Can lower the required system version so the game doesn't ask for a system update it doesn't
  need (see [Options](#options)).
- Can split output into 4 GB parts for FAT32 SD cards.
- Can also pack a game, its update and its DLC into a NUP file for emulators, read NUPs back,
  extract them and add DLC to them (experimental, see [Build a NUP](#build-a-nup)).
- Can also extract a game to a folder with its update applied (exefs, romfs and control), and
  optionally each DLC's data to a folder next to it, for example to look inside a game you own
  or to mod it.
- Optional check for newer updates and missing DLC against a title database you choose. Off by
  default.
- Optional region badges (US, EU, JP, Asia, KR) showing which eShop each release comes from.
  Off by default.
- Spots DLC that belong to a different release than the game they're packed with, which a
  game won't load.
- Dark and light themes.

## Getting started

### 1. Get the app

Download the package for your system from the [Releases](../../releases) page:

- **Windows:** `Cartwrite-<version>-windows-x64.zip`. Extract it anywhere and run `cartwrite.exe`.
- **Linux:** `Cartwrite-<version>-linux-x64.tar.gz`. Extract it and run `./cartwrite`. It needs an
  X11 or Wayland desktop, and its file dialogs use the XDG desktop portal. On Wayland it runs
  through XWayland so you can drag games in from your file manager; set `CARTWRITE_WAYLAND=1`
  to run it as a native Wayland app instead (drag and drop won't work then).
- **macOS:** `Cartwrite-<version>-macos-universal.tar.gz`, for Apple silicon and Intel Macs.
  Extract it and open `Cartwrite.app`. The app isn't signed by Apple, so the first time,
  right-click it and choose **Open**.

You can also build it yourself (see [Building from source](#building-from-source)).

### 2. Add your keys

Cartwrite needs a `prod.keys` file dumped from your own console. No keys are included with the
app.

Put `prod.keys` in any of these places and Cartwrite will find it:

- `%USERPROFILE%\.switch\prod.keys` (Windows) or `~/.switch/prod.keys` (Linux, macOS)
- next to the Cartwrite executable
- a `Keys` folder next to the executable
- on Android, the `switch` or `Download` folder of internal storage

You can also pick the file in Settings. The badge in the top right turns green once the keys
are loaded and shows the newest master key they contain.

## Using Cartwrite

### Build an XCI from a game and its update

1. Drag the base game and its update (and any DLC) onto the window, or use **Add files** or
   **Add folder**.
2. Check the game card. It shows which parts were found: Base, Update and the number of DLC.
3. Click **Build** on the card, or the red button at the bottom (for example **Build 2 XCIs**)
   to build every selected game. Use the round check on each card to choose which games that
   button builds.

### Choose what to make

Each game card and the bottom bar have a dropdown that picks what to make: **XCI**, **NUP**,
**Separate NSPs** or **Folder**. The button next to it changes to match.

- The dropdown at the bottom sets what the red button makes for every selected game, for
  example **Build 3 NUPs** or **Extract 2 games**. It also sets the default for every card.
  The options next to the output folder change with it (for example **Compress** for NUP and
  **Include DLC** for Folder).
- A card's own dropdown changes only that card. Choosing a new format at the bottom resets the
  cards to it.
- From a card, **Separate NSPs** and **Folder** first ask where to write. From the bottom button
  they go to the output folder.

The XCI is written next to the source files unless you choose an output folder at the bottom
of the window.

### Update an XCI you already have

Drop the existing XCI together with the new update or DLC. Cartwrite takes the content from the
old XCI, replaces the old update with the new one and adds any new DLC. The old copies show up
as "left out" in the card's contents list.

If you turn on **Delete the old XCI after rebuilding it** in Settings, the old file is removed
once the new one has been written. Cartwrite only does this when everything in the old XCI
made it into the new one. If you untick a DLC that only exists in the old XCI, the old file is
kept.

### Check what will be included

Open **Contents** on a game card to see every title that was found, with its version, size,
required firmware and source file. Untick a row to leave it out of the build.

### Extract a game to a folder

1. Choose **Folder** in the game card's dropdown and click **Extract…**.
2. Choose **Game only** or **Game + DLC**. The choice is only offered when the game has DLC.
3. Pick the destination and click **Extract**.

The game is written to its own folder inside the destination, named like the XCI would be. DLC
goes to a second folder next to it, so the game folder only ever holds the game itself:

```
<name>/exefs/              main, main.npdm, rtld, sdk, subsdk*
<name>/romfs/              game data
<name>/logo/               boot logo (when present)
<name>/control/            control.nacp and icons
<name>/program<N>/...      the same for each further program of a multi-program title
<name> DLC/<id>/romfs/     each DLC's data, with its DLC update applied (Game + DLC only)
```

Tools that read an extracted game usually want `<name>`, the folder that holds `exefs` and
`romfs`.

- The update's RomFS patch is applied to the base game, so `romfs/` is the game as the console
  sees it.
- A base game is required. Without one, the **Extract…** button is greyed out.
  From the bottom button, every selected game is extracted to the output folder, with DLC when
  **Include DLC** is on.
- NSZ and XCZ input is decompressed to a temporary folder first, so you need some extra disk
  space while it runs. The temporary folder is removed afterwards.
- A cancelled or failed extraction leaves nothing behind. Files go into `<name>.partial` until
  everything is written.
- If the folders already exist, the button reads **Replace**. Cartwrite only replaces folders
  that are an earlier extraction.

### Build a NUP

NUP is a container for a game's decrypted files, from a draft specification
([a55uka/nup](https://github.com/a55uka/nup)). It is meant for emulators and is experimental:
few programs read it yet.

Choose **NUP** in a card's dropdown and click **Build**, or choose it at the bottom to build every
selected game. The NUP is written next to the source files (or to the output folder), named like
the XCI would be but ending in `.nup`. It holds:

- the base game's `exefs` and `romfs`, as they are;
- the update applied to the game, as a complete copy (the update's `exefs` and the patched
  `romfs`). A file the update doesn't change is stored only once, so this costs little space;
- each DLC's `romfs`, with its DLC update applied;
- for each program, its `main.npdm` and build id, and for the game its control data, icon, name,
  publisher and version.

Notes:

- A base game is required.
- **Compress** (on by default) stores each file with zstd. With it off, every file is stored as it
  is: the NUP is bigger, but a program can read any part of a file without unpacking it first.
  Files over 256 MB are always stored as they are.
- The files are read straight from the NSPs and XCIs; no unpacked copy is written to disk. NSZ
  and XCZ input is decompressed to a temporary folder first, as for extracting.
- The NUP has no tickets or signatures and is not for a real console.
- Command line: `cartwrite-cli nup [-o DIR] [--no-compress] <files...>`.

### Open a NUP

NUP files can be added like any other file. Each one shows up as a game card with its base game,
update and DLC, read from the NUP's own records. From there:

- **Folder** extracts it, in the same layout as extracting an NSP or XCI. The update in a NUP
  already holds the whole game, so that is what goes into the folder. The control data and icon
  come from the NUP; the boot logo isn't in a NUP, so there is no `logo` folder. Every file is
  checked against the checksum stored in the NUP as it is written.
- **NUP** builds a new NUP. Drop the NUP together with a DLC's NSP or XCI to get a NUP with the
  DLC added: the files already in the NUP are copied exactly as they are stored, and only the DLC
  is packed. DLC in the NUP with the same ID as a newer one you add is replaced.
- **XCI** and **Separate NSPs** aren't offered: a NUP holds the game's decrypted files, not the
  NCAs those are made of.

A few combinations can't work and are refused with a reason:

- An update from an NSP or XCI can't be applied to a game in a NUP, because an update patches
  the game's NCAs. Make the NUP from the game's NSP or XCI instead.
- A game in a NUP can't be extracted together with DLC from NSPs. Build a NUP with both first,
  then extract that.
- If the same title is in both a NUP and an NSP or XCI, the NSP or XCI copy is used.

### Save as separate NSPs

Choose **Separate NSPs** on a game card and click **Save…**, pick a folder and click **Save**. The base game, the update and
each DLC are written to an NSP of their own, named like `Name (DLC) [titleid][v1.0].nsp`. This
works from any input, including an XCI that holds a game with its update and DLC.

- The NSPs have their title rights removed, so they need no ticket or certificate and install on
  a console running custom firmware.
- Untick a row under **Contents** to leave that title out.
- Command line: `cartwrite-cli nsp [-o DIR] <files...>`.

### Check for newer updates and missing DLC

This is off by default. Turn on **Check for newer updates and missing DLC** in Settings and
each game card shows how your files compare with a community title database:

- **Up to date**: you have the newest update and every DLC the database lists.
- **Newer update available**: the database lists a later update than the one you have.
- **N DLC missing**: DLC the database lists that none of your files contain. Hover to see
  their title IDs.
- **N DLC outdated**: you have the DLC, but an older version of it.
- **Not in title database**: the database doesn't list this game.

How it works:

- The database is a single text file listing the newest version of every title. By default it
  comes from [blawar/titledb](https://github.com/blawar/titledb) (`versions.txt`, about 3 MB).
- It's downloaded in the background and cached, so it never holds up the app. The cached copy
  is used straight away and refreshed once it is more than a day old, or when you click
  **Refresh now**.
- If a download fails, Cartwrite says why (for example, that you're offline) and keeps using
  the last copy it had.
- You can change the source to any URL or to a local file, for example a copy you keep
  yourself or a different mirror. The file needs to be in titledb's `versions.txt` format: one
  `id|rightsId|version` line per title. titledb's `versions.json` also works, but it only
  covers updates, not DLC.
- Nothing about your games is sent anywhere. The database is downloaded and compared on your
  computer.

![Update check settings](docs/screenshots/update-check-settings.png)

The check only tells you something newer exists. Cartwrite doesn't download game content.

### See which region each release is from

Switch title IDs don't say which region a release is from, and some games have separate
releases per region, each with its own title ID, update and DLC. Turn on **Show which region
each release is from** in Settings and each game card shows a small flag for every eShop
that lists it: US, EU, JP, Asia (Hong Kong eShop) and KR. Most games are sold worldwide under
one title ID and show several flags.

- The data comes from titledb's per-country eShop lists (`US.en.json`, `GB.en.json`,
  `JP.ja.json`, `HK.zh.json` and `KR.ko.json`). Together they're about 100 MB to download,
  so this is off by default.
- Only a small summary (under 1 MB) is kept. It's refreshed once a month, or when you click
  **Refresh now**, and the download runs in the background.
- The source can be any URL or a local folder that holds those five files.

### DLC from a different release

Each DLC records which game it belongs to, and a game only loads DLC made for its own title
ID. If a file mixes releases, for example a Japanese base game with European DLC, Cartwrite
lists the DLC as a separate entry and explains why:

- the DLC's card says they belong to a different release than the game in the same file, so
  that game won't load them;
- the game's card says the file also holds DLC for another release.

That DLC entry starts unticked, since building it on its own is rarely useful. To get DLC that
works, use the DLC from the same release as your base game. With region badges turned on it's
easy to see which release is which.

### Output file names

Files are named like this:

```
Example Game [0100000000010000][v1.2.1] (1G+1U+3D).xci
```

- the game's name
- the base title ID
- the version players see in the game's menus (the internal patch number is used only if a
  title has none)
- what's inside: G for the base game, U for updates, D for DLC

## Options

Settings are in the gear menu. The most used ones are also at the bottom of the main window.

![Settings](docs/screenshots/settings.png)

| Option | Default | What it does |
| --- | --- | --- |
| Lower required firmware | On | Each game records a minimum system version. Cartwrite lowers it to the first firmware that has the game's encryption key, so consoles on slightly older firmware aren't asked to update. It never lowers it below what the game can actually run on. |
| Split for FAT32 | Off | FAT32 SD cards can't hold files over 4 GB. With this on, large XCIs are written as `.xc0`, `.xc1` and so on. |
| Keep update delta fragments | Off | Delta fragments are only used by the eShop to patch an installed game. They are useless in an XCI, so they're left out by default. |
| Delete the old XCI after rebuilding it | Off | See [Update an XCI you already have](#update-an-xci-you-already-have). |
| Check for newer updates and missing DLC | Off | See [Check for newer updates and missing DLC](#check-for-newer-updates-and-missing-dlc). |
| Title database source | blawar/titledb `versions.txt` | Where the update check gets its data. Any URL or a local file. |
| Show which region each release is from | Off | See [See which region each release is from](#see-which-region-each-release-is-from). |
| Region lists source | blawar/titledb | Where the region lists come from. Any URL or a local folder. |
| Theme | Dark, NX style | Dark, light or follow the system. There is also a violet colour style. |

## Command line

`cartwrite-cli` does the same job from a terminal, which is handy for scripts.

```
cartwrite-cli info  [--regions | --regions-from URL|DIR] <files or folders...>
cartwrite-cli check [--titledb URL|FILE] [--refresh] <files or folders...>
cartwrite-cli build [-o DIR] [--no-rsv] [--fat32] [--deltas] [--keys FILE] <files or folders...>
cartwrite-cli extract [-o DIR] [--with-dlc] [--overwrite] [--keys FILE] <files or folders...>
cartwrite-cli nsp [-o DIR] [--no-rsv] [--deltas] [--keys FILE] <files or folders...>
cartwrite-cli nup [-o DIR] [--no-compress] [--keys FILE] <files or folders...>
```

- `info` lists every game found, with each title's version, size, required firmware and source.
  `--regions` adds the regions each release is listed in, using titledb's region lists;
  `--regions-from` uses a different URL or folder for them.
- `check` does the same and also reports newer updates and missing DLC. `--titledb` sets the
  database source (default: blawar/titledb `versions.txt`) and `--refresh` downloads it again
  even if the cached copy is recent.
- `build` writes one XCI per game into `DIR` (default `output`).
- `--no-rsv` turns off lowering the required firmware.
- `--fat32` splits large files into 4 GB parts.
- `--deltas` keeps update delta fragments.
- `extract` writes one folder per game into `DIR` (default `output`). `--with-dlc` also
  extracts DLC, into a `<name> DLC` folder next to the game's. `--overwrite` replaces an
  earlier extraction.
- `nsp` writes each title to an NSP of its own, in a folder per game inside `DIR`.
- `nup` writes one NUP per game into `DIR` (default `output`). `--no-compress` stores every file
  as it is. NUP files can be inputs too, for example a NUP and a DLC's NSP to add the DLC.
- `info` and `extract` also read NUP files.
- `--keys` points at a specific `prod.keys`.

The exit code is non-zero if any game failed.

## Running as a server (Docker, Unraid)

`cartwrite-server` runs Cartwrite in a container with a web UI. It keeps a library folder up to
date on its own: put a game, an update or DLC in the ingest folder and it's merged into the
library.

- **Library format**, set in Settings:
  - **XCI** (default): one XCI per game with its update and DLC.
  - **NUP**: one NUP per game, for emulators (experimental, see [Build a NUP](#build-a-nup)). New
    DLC is added to it as it comes. A new update can't be applied to a game in a NUP, so the
    Ingest page asks for the base game's NSP or XCI to be put in the ingest folder with it.
  - **Folder of NSPs**: a folder per game, with the base game, the update and each DLC in an
    NSP of its own. A newer update only replaces the update's NSP.

  A game is stored in the current format the next time it's updated, or when you click
  **Rebuild** on it.
- **Watching.** The ingest folder is checked every 30 seconds. A file is only picked up once it
  has stopped changing, so downloads and copies still in progress are left alone.
- **What happens to each game.** The **Ingest** page lists every game found there: an update for
  a game in the library, a new game, something the library already has (cleared from the ingest
  folder), or an update or DLC whose base game isn't in the library yet (kept until the base game
  turns up). With **Apply automatically** off, updates and new games wait there until you apply
  them.
- **Safe replacing.** A new file is written as `.part` and renamed once complete. A library file
  is only replaced when everything in it made it into the new one. Replaced files go to
  `.cartwrite-trash/<date>/` in the library and are deleted after 14 days (configurable). Files
  from the ingest folder go to `_processed`.
- **Convert page.** Browse the folders the container can see, read any NSP, NSZ, XCI, XCZ or NUP, and
  build an XCI, a NUP or separate NSPs, or extract the game, as in the desktop app.
- **Keys.** Put `prod.keys` in the config folder, or upload it in Settings.

The image is published as `ghcr.io/playingkarrde/cartwrite-server`: `latest` is the newest
release, `edge` the newest commit on `main`. Run it:

```
docker run -d --name cartwrite -p 8080:8080 \
  -v /mnt/user/appdata/cartwrite:/config \
  -v /mnt/user/games/switch:/library \
  -v /mnt/user/downloads/switch:/ingest \
  ghcr.io/playingkarrde/cartwrite-server:latest
```

To build the image yourself instead, run `docker build -t cartwrite-server .` in the repository.

Then open `http://<server>:8080`.

| Variable | Default | |
| --- | --- | --- |
| `PUID`, `PGID` | `99`, `100` | User and group the files are written as (`nobody:users` on Unraid) |
| `UMASK` | `002` | Permissions mask for new files |
| `CARTWRITE_ROOTS` | `/data` if mounted | More folders the Convert page may use, separated by `:` |

On Unraid, copy `packaging/unraid/cartwrite-server.xml` to
`/boot/config/plugins/dockerMan/templates-user/` on the flash drive. Then add the container
from **Docker → Add Container** and pick the template. Keep the library and ingest folders on
the same share if you can, so files are moved rather than copied. Every rebuild needs free space
for a second copy of the game while it's written.

The web UI has no login. Keep it on your local network or put it behind your reverse proxy.

## Building from source

You need a recent stable Rust toolchain (https://rustup.rs).

```
cargo build --release
```

This produces two programs in `target/release`:

- `cartwrite` (`cartwrite.exe` on Windows): the desktop app
- `cartwrite-cli`: the command-line version
- `cartwrite-server`: the server with a web UI (see
  [Running as a server](#running-as-a-server-docker-unraid))

On Windows the app icon is embedded in the executable. That step uses the Windows SDK's
resource compiler, which comes with the Visual Studio C++ build tools. Without it the build
still works but the `.exe` has no icon.

Run the tests with:

```
cargo test --workspace
```

### Android (experimental)

Cartwrite also builds for Android, for handhelds and phones. You need the Android NDK (any
recent version; r21 works too) and Python 3.10 or later.

The app is a work in progress. It needs Android 11 or later, and it picks files with a browser
of its own, which asks for Android's "All files access" permission the first time it opens. To
build it as an APK, which also needs the SDK's build-tools and a platform, plus Java for
signing:

```
python packaging/build-android.py --app --push
```

This writes a debug-signed `target/android/Cartwrite-<version>-arm64-v8a.apk`, and `--push`
installs and starts it on the connected device. Its log goes to `adb logcat -s cartwrite`.

The command-line version works fully:

```
python packaging/build-android.py
```

This finds the NDK under your Android SDK, adds Rust's `aarch64-linux-android` target and builds
`target/aarch64-linux-android/release/cartwrite-cli`. Use `--ndk DIR` to pick an NDK, `--api` to
change the minimum Android version (default 29, Android 10) and `--push [SERIAL]` to copy it to a
device connected over adb, as `/data/local/tmp/cartwrite-cli`.

Then run it from `adb shell`, reading and writing shared storage under `/sdcard`. Put
`prod.keys` next to the binary or pass `--keys`:

```
adb push prod.keys /data/local/tmp/
adb shell /data/local/tmp/cartwrite-cli build -o /sdcard/Download /sdcard/Download/game.nsp
```

It runs in Termux too: copy it into Termux's home folder, run `termux-setup-storage` once so it
can reach `~/storage/shared`, and put `prod.keys` in `~/.switch`.

### Project layout

| Path | Contents |
| --- | --- |
| `crates/cartwrite-core` | Keys, crypto, the NSP/XCI/NCA/NCZ formats, scanning and the XCI writer |
| `crates/cartwrite` | The desktop app (egui) |
| `crates/cartwrite-cli` | The command-line version |
| `crates/cartwrite-server` | The server: library index, ingest watcher, job queue and web UI (`web/index.html`) |

## Limitations

- NCA2 and older content from the Switch's earliest firmware isn't supported.
- Content with a personalized (console-bound) ticket can't be converted.
- Output is an XCI, a NUP, separate NSPs or an extracted folder. NSZ compression, trimming and
  verification from NSC_Builder aren't ported yet.
- A NUP can't be turned back into an XCI or NSPs.
- Sparse storage (used by a few titles whose base data ships in the update) can't be extracted
  yet.

## Credits

Cartwrite is a rewrite inspired by [NSC_Builder](https://github.com/julesontheroad/NSC_BUILDER)
by julesontheroad. The XCI layout, title rights conversion, required system version patching
and file naming follow NSC_Builder. Format details were checked against
[LibHac](https://github.com/thealexbarney/libhac). NUP output follows the draft
[NUP specification](https://github.com/a55uka/nup) by a55uka, and its layout (the base game, the
update applied to it and each DLC as packages of their own) follows the NUP that
[Game Format Converter Enhanced](https://github.com/Xarishark/Game-Format-Converter-Enhanced)
by Xarishark makes.

Cartwrite is not affiliated with or endorsed by NSC_Builder's author or by Nintendo. It contains
no keys or copyrighted game content. You need to supply your own `prod.keys` from your own
console.

## License

GPL-3.0, the same license as NSC_Builder.
