# O-SEARCH (v0.2.3)

Cross-device portable Windows x64 global file & app launcher powered by the [`arke-core`](https://github.com/Koimsurai/Arke) indexing & search engine.

## Download

Download the latest standalone portable `o-search.exe` (no installer or runtime required) from [Releases](https://github.com/KARNACA/o-search/releases/latest), place it in any writable folder, and run it directly. Verify checksums against `SHA256SUMS.txt`.

## What's Fixed in v0.2.x (Portable Cross-Device Architecture)

- **Zero hardcoded PC paths**: Automatically discovers all ready local fixed drives (`C:\`, `D:\`, ...) AND mapped network drives (`N:\`, `Z:\`, ...) on whichever PC it runs on, safely skipping unready card readers (`SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX`).
- **Isolated non-blocking network drive tier**: Mapped SMB/network drives are **indexed by default** (`include_network_drives: true`) in separate `IndexService` instances with UNC-aware cache files (`index-net-<hash>.bin`), fast 1.5s TCP:445 reachability probes (offline/off-VPN serves cached index passively without stalling!), `incremental: true` daily refresh, and a configurable safety cap (`network_max_items_per_drive: 2_000_000`). Local `C:\` never stalls or loses threads/memory budget.
- **Per-device isolated index storage**: Stores caches, volume serial state, frecency history, and logs under `data/devices/<COMPUTERNAME>-<hash>/`, so syncing or copying the folder across multiple PCs never collides or poisons another device's index.
- **Volume serial change detection**: Detects swapped/reformatted drives via `GetVolumeInformationW` and invalidates only that drive's `index-drive-<letter>.*` cache.
- **Read-only fallback**: If `<exe_dir>/data` is unwritable (e.g. write-protected USB or read-only share), automatically falls back to `%LOCALAPPDATA%\o-search\data`.
- **Dual-tier indexing**: Separate tiny `apps` index (`Start Menu\Programs` + `%LOCALAPPDATA%\Programs`) avoids conflicting with `AppData` exclusions on the system drive.
- **Schema v2 config & auto-migration**: Automatically migrates legacy `v0.1.2` `config.json` (preserving preferences and custom roots, backing up to `config.v1.bak.json`, cleaning up orphan `index.arke` / `index.walked`).
- **Accurate local crawling**: `incremental: false` on local fixed drives guarantees offline changes are never missed.
- **Live drive hot-plug**: Detects newly mounted/unmounted drives automatically.
- **Self-watch loop prevention**: Excludes both `data/` and `data/devices/<id>/` via Arke's `KnownFolders`.
- **Frecency ranking + Pinyin/fuzzy matching + Start Menu `.lnk` boost**.
- **Original minimalist UI & global hotkeys restored**: Exact `v0.1.2` Obsidian-Emerald palette (`#080D0B` / `#CAD3C9` / `#69BD93` / `#D6B273`), embedded `Instrument Sans` typography, `780×576` frameless window, zero tray clutter, dual-thread `WH_KEYBOARD_LL` double-tap Ctrl (fires immediately on 2nd Ctrl key-down), and **anywhere-Esc** hide with previous-window focus restoration.
- **Compact advanced query syntax hint (`v0.2.3`)**: Persistent low-contrast quick-reference hint on the right side of the footer (responsive to available width) with a dark-locked, high-contrast hover cheat sheet card covering `ext:`, `type:`, `file:`/`folder:`, `size:`, `dm:`, `dir\name`, wildcards, `'`/`^`/`$`/`!`, and pinyin matching.

## Portable Layout

```
o-search/
  o-search.exe
  data/
    config.json                   # Portable cross-device config (schema v2)
    devices/
      <COMPUTERNAME>-<hash>/      # Device-isolated state
        device_state.json         # Drive letter -> volume serial map
        index-drive-c.bin         # Per-drive Arke index
        index-apps.bin            # Start Menu & Local\Programs index
        frecency.json             # Per-device usage frequency/recency
        o-search.log              # Rotating diagnostic log
```

## CLI Flags

- *(no args)*: Start and show search window (or wake running instance)
- `--hidden`: Start hidden in background
- `--data-dir PATH`: Override data directory
- `--rebuild`: Clear current device's index cache and rebuild (preserves `config.json`)
- `--diagnose`: Print device ID, drives (SSD/HDD, serial, included/skipped), effective roots, exclusions, and exit
- `--index-once`: Run full index build headlessly until ready, save caches, print summary, and exit
- `--verify-query QUERY`: Load/build index headlessly and print top 10 search hits with scores & paths
- `--wait-network-secs N`: Seconds to wait for online network drives in headless CLI mode (default `15` for `--index-once`)
- `--help` / `--version`

## Shortcuts

- **Double-tap Ctrl**: Show / hide search box (ignores `Ctrl+C`, long holds, injected events)
- **Esc**: Hide search box (works globally even when unfocused)
- **Ctrl+Alt+Q**: Quit O-SEARCH
- **↑ / ↓ / PgUp / PgDn**: Navigate results
- **Enter** / **Left click**: Open selected item
- **Ctrl+Enter**: Reveal in Explorer (`explorer.exe /select,"..."`)
- **Right click**: Context menu (Open, Reveal, Open parent folder, Copy path, Copy filename)
- **F5**: Rebuild index

## Build

Clone with the pinned `Arke` submodule:

```powershell
git clone --recursive <repo-url>
cd o-search
```

MSVC static-CRT build (default in CI):

```powershell
cargo build --release --target x86_64-pc-windows-msvc --locked
```

Portable `llvm-mingw` static-CRT build:

```powershell
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:USERPROFILE\.local\llvm-mingw\bin;$env:PATH"
cargo build --release --target x86_64-pc-windows-gnullvm --locked
```

## License & Credits

- Licensed under **AGPL-3.0-only** — see [LICENSE](LICENSE).
- Indexing and query engine powered by [`Koimsurai/Arke`](https://github.com/Koimsurai/Arke) (`arke-core`, AGPL-3.0-only).
- Embedded UI typeface: **Instrument Sans** (SIL Open Font License 1.1).
