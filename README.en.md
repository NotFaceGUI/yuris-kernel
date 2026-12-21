<div align="center">

<h1>yuris-kernel</h1>

<p><b>A YU-RIS compatible runtime</b><br>
The official engine's observable behavior is the single source of truth</p>

<p>
<a href="https://github.com/NotFaceGUI/yuris-kernel/actions/workflows/ci.yml"><img src="https://github.com/NotFaceGUI/yuris-kernel/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
<a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="License: GPL-3.0-or-later"></a>
<a href="https://github.com/NotFaceGUI/yuris-kernel/releases"><img src="https://img.shields.io/github/v/release/NotFaceGUI/yuris-kernel?label=release&color=blue" alt="Release"></a>
<img src="https://img.shields.io/badge/YU--RIS%20BETA%204-0.450--0.495-2ea44f" alt="YU-RIS BETA 4">
<img src="https://img.shields.io/badge/YU--RIS%20BETA%203-0.276--0.292-2ea44f" alt="YU-RIS BETA 3">
<img src="https://img.shields.io/badge/YU--RIS%20BETA%202-0.255-dfb317" alt="YU-RIS BETA 2">
<img src="https://img.shields.io/badge/YU--RIS%205xx-official--commercial-2ea44f" alt="YU-RIS 5xx (official commercial)">
<img src="https://img.shields.io/badge/platform-Windows%20%7C%20Android%20%7C%20headless-8250df" alt="Platforms">
<img src="https://img.shields.io/badge/rust-2021%20edition-orange?logo=rust" alt="Rust">
</p>

<p><a href="README.md">简体中文</a> · <b>English</b></p>

<p>
<a href="#overview">Overview</a> ·
<a href="#support">Support</a> ·
<a href="#download">Download</a> ·
<a href="#quick-start">Quick start</a> ·
<a href="#android">Android</a> ·
<a href="#architecture">Architecture</a> ·
<a href="#documentation">Documentation</a> ·
<a href="#license">License</a>
</p>

</div>

> [!WARNING]
> **Compatibility notice**: YU-RIS has many versions (BETA 2/3/4, the 5xx commercial branch, and more), and version numbers alone do not fully determine ABI or save-file layout. Saves are largely interoperable with the official engine; if something won't run or a save misbehaves, please [open an issue](https://github.com/NotFaceGUI/yuris-kernel/issues) with a `yu-trace` recording to help us locate it. Back up important saves first.
>
> **Supported patch forms**: loose-file `ysbin/` data patches (`--patch original|gbk|big5|cp949|cp1252|utf8|tunnel`), runtime `translate.json`, `hook.ini` + ttf patch fonts, and v555 native multilingual (`config.sd`); exe/DLL injection and automatic repacking (writing back into YPF) are unsupported; see [Text encoding](#text-encoding).

## Overview

`yuris-kernel` is a compatible runtime for the YU-RIS engine. The repository contains no official engine code, game data, saves, or game assets. It is written from scratch in Rust, uses the official engine's observable behavior as the single source of truth, and aims to run original game data directly while interoperating with official saves and patches.

### What it does

| Capability | Details |
| --- | --- |
| **Run games** | Covers official BETA 2 / BETA 3 / BETA 4 (0.255–0.495) and the official commercial 5xx branch (0.500–0.555); v500 packs and v555 seven tables plus the scenario chain are readable and executable, and 0.554 `ysc`/`yse` are byte-identical to v555 except the version field; commercial samples including 0.263 / 0.289 / 0.290 / 0.454 / 0.466 / 0.474 / 0.481 / 0.494 / 0.500 / 0.555 have reached dialogue, title screens and video playback on real data |
| **Format parsing** | **Packs**: `.ypf` (0.255–0.495 LenEncNot index / byte-inverted names / zlib, 0.495 name key 0xFF + MurmurHash2; 0.500 Meta22 / plain zlib / xxh32 checksum), `pac/*.ypf` mounted by name + `update1..9.ypf` layered, loose `data/`. **Tables and scripts**: `ysc` (YSCM), `ysl` (YSLB), `ysv` (YSVR), `yst_list` (YSTL), `yse` (YSER), `yst` (YSTD), `yscfg` (YSCF, four header layouts), `yst%05d` (YSTB V5 execution), 5xx `scenario/*.txt` scenario DSL (`#labels`, `\commands`, macros). **Images**: PNG / BMP / JPG / GIF / WebP / JXL / QOI / AVIF, YCG (method 0/1), YDG (QOI/WebP tiles), PSB (0.495 image code 5; E-mote models parsed/rendered via `yu-emote`). **Audio**: WAV PCM / ACM WAVE, OGG Vorbis, OGG Opus. **Saves**: `.sd` (YSSD) read/write, `yssfs.dat` read |
| **Video playback** | **Built-in** pure-Rust backend: MPEG-1 program stream (`.mpg` / MPEG-PS disguised as `.ypf`, with MP2 audio) and **YMV** (YSMV two-plane per-frame JPEG with a separate alpha plane, played as a layer frame animation). **Desktop** `auto` additionally invokes system `ffmpeg`/`ffprobe` to play WMV/ASF (VC-1), AVI, FLV, MP4, MKV, WebM and any other container/audio track FFmpeg supports (`--movie-backend` takes `auto` / `builtin` / `external`). **Android** `auto` prefers the built-in full FFmpeg software decoder (~474 decoders / 353 demuxers, covering ASF/WMV, AVI, FLV, RM/RMVB, MPEG-PS/TS, MP4/MKV/WebM plus WMA/MP2/3/AAC/AC-3/DTS/FLAC/Vorbis/Opus audio), falls back to system MediaCodec hardware decoding, then to built-in MPEG-1 |
| **E-mote** | Built-in Serica-based `yu-emote` submodule: `.psb` model loading, `EMOTE` / `EMOTEINFO` driving and layer compositing (soft / wgpu); supports live layer binding and FMD tinting, official screen projection / mirrored canvas and per-frame clock alignment; the model body key is supplied by `--emote-key` or `YURIS_EMOTE_KEY` (never hard-coded) |
| **Save interoperability** | `.sd` read/write covers 0.263 legacy record container (0x107), 0.466 (0xC0), 0.47x (0x138), 0.48x–0.495 and v555 (0x1E0), 0.481 commercial builds (0x1E1) and other layouts; supports zlib / Snappy writing (`--save-codec`), DNO=1024, 500-slot memory packs and official thumbnails; official saves parse → rebuild byte-identically; saves largely interoperate with the official engine (back up important saves first), and desktop / Android `.sd` output is byte-identical |
| **Localization patches** | **Seven text routes**: `gbk` (Simplified Chinese), `big5` (Traditional Chinese), `cp949` (Korean), `cp1252` (Western European), `utf8` (UTF-8 localized builds), `tunnel` (SJIS tunnel, needs `sjis_ext.bin`), `original` (CP932), with `auto` detection; supports loose `ysbin/` data patches (loose overrides packs), `translate.json` runtime translation (characters / choices / UI literals / body text, CP932 tunnel auto-extension, no data write-back), `hook.ini` + TTF patch fonts, the UIF data layer (`uif_config.json` / `uif_config.dat`), and v555 `config.sd` native multilingual (`scenario/` / `sc_cn_scenario/` / `sc_tw_scenario/`); **does not support** exe/DLL injection patches or automatic write-back into YPF packs |

## Support

<table>
<tr>
<td valign="top">
<h3>Supported platforms</h3>
<table>
<tr><th>Platform</th><th>Status</th></tr>
<tr><td>Windows desktop</td><td>Available</td></tr>
<tr><td>headless / local server</td><td>Available</td></tr>
<tr><td>Browser presentation</td><td>Debug only</td></tr>
<tr><td>Android</td><td>Available</td></tr>
<tr><td>Linux / macOS desktop</td><td>Unverified</td></tr>
</table>
</td>
<td valign="top">
<h3>Supported versions</h3>
<table>
<tr><th>Version range</th><th>Supported</th></tr>
<tr><td>BETA 4 (0.450–0.495)</td><td>Yes</td></tr>
<tr><td>BETA 3 (0.276–0.292)</td><td>Yes</td></tr>
<tr><td>BETA 2 (0.255)</td><td>Adapting</td></tr>
<tr><td>5xx (0.500–0.555)</td><td>Yes</td></tr>
</table>
</td>
</tr>
</table>

Gaps for Linux / macOS desktop and true wasm (in-memory data source + browser saves) are tracked in [Todo](#todo).

### File formats and packages

| Category | Form / extension | Status |
| --- | --- | --- |
| Packages | `.ypf` (0.255–0.495: LenEncNot index, byte-inverted names, zlib entries; 0.495 name key 0xFF + MurmurHash2 index) | Read (no write-back) |
| | `.ypf` (0.500 commercial: Meta22 layout, plain zlib, xxh32 payload hash) | Read (no write-back) |
| | Legacy NulXor dialect (NUL-terminated names + XOR names): no real samples, explicitly rejected | Not implemented (rejected) |
| | Loose `data/` directory (development form) | Read |
| | `pac/*.ypf` mounted by name + `update1..9.ypf` layered; MPEG-PS disguised as `.ypf` skipped by magic | Read |
| Tables / scripts | `ysbin/ysc.ybn` (YSCM command table, 0.255–0.555) | Read / execute |
| | `ysbin/ysl.ybn` (YSLB global labels), `ysbin/ysv.ybn` (YSVR variables), `ysbin/yst_list.ybn` (YSTL script list) | Read |
| | `ysbin/yse.ybn` (YSER error names), `ysbin/yst.ybn` (YSTD variable slots), `ysbin/yscfg.ybn` (YSCF resolution/extension order/title, four header layouts) | Read |
| | `ysbin/yst%05d.ybn` (YSTB compiled scripts; V5 executes, V2 awaits real samples) | Execute |
| | `scenario/*.txt` (5xx scenario DSL: `#labels`, `\commands`, macros; `sc_cn_/sc_tw_scenario/` native multilingual variants) | Lex / execute |
| Images | PNG / BMP / JPG / GIF / WebP / JXL / QOI / AVIF | Decode |
| | YCG container (`.ycg`, or `YCG\0` behind a `.png` name in 4.7x/4.8x packs): method 0 raw BGRA / method 1 two zlib segments, BGRA→RGBA | Decode |
| | `.ydg` (0.500 container; QOI/WebP row tiles reassembled into a full image) | Decode |
| | `.psb` (0.495 image code 5) | E-mote models are loaded/rendered via `yu-emote` (`EMOTE` layers); the ordinary image path has no standalone decoder |
| Audio | WAV PCM / ACM WAVE (non-PCM tags go through system ACM) | Decode |
| | OGG Vorbis / OGG Opus (0.500) | Decode |
| Video | Built-in: MPEG-1 program stream (`.mpg` / MPEG-PS disguised as `.ypf`, with MP2 audio), YMV (YSMV two-plane frame sequence) | Play |
| | Desktop external: system `ffmpeg`/`ffprobe` (WMV/ASF, AVI, FLV, MP4, MKV, WebM and any other container/audio track FFmpeg supports) | Play (`auto` prefers it, falls back to built-in if missing) |
| | Android external: built-in full FFmpeg software decoder + system MediaCodec hardware decoder (`auto` prefers software; `--movie-backend` / settings can force a route) | Play |
| Saves / config | `.sd` (YSSD; legacy 0x107 record / 0xC0 / 0x138 / 0x1E0 / 0x1E1 layouts, zlib/Snappy, DNO=1024, 500-slot memory packs, thumbnails) | Read / write |
| | `yssfs.dat` (save-path settings, 128-byte fixed record, `_SAVE_PATH_TYPE` @ +0x54) | Read |

### Text and fonts

| Item | Implementation |
| --- | --- |
| Font source | 0.495 and earlier use system fonts: at boot, enumerated by the official fallback chain `ＭＳ ゴシック` → `標準ゴシック` → `ＭＳ Ｐゴシック` → `ＭＳ 明朝` → `標準明朝` (the reference `data.ypf` has no font files); v555 official Chinese and similar builds use prebuilt glyph pages, see the next row |
| TTF / OTF / TTC rasterization | sfnt parsing (including TTC face index) → independent `yu-font-freetype` crate (bundled FreeType 2, `NO_HINTING|NO_BITMAP`) rasterization into 8-bit coverage, matching the official GDI `CreateFontIndirectA` + `TextOutA` path; `SX/SY` 0–256 px, grayscale/binary antialiasing, synthetic bold, color/gradient; rotation/outline/shadow only under the `Reference` policy |
| Bitmap glyphs (v555 official Chinese / multilingual) | Body text uses prebuilt glyph pages: `cgsys_cn/font/font_c20/fnt_s20_nNN` → `CGACT[COPY2]` crops a 30 px cell (X/X2 and Y/Y2 inclusive, 31×31 texels) → `MEIDO` tint → `MERGE2` onto the body/name layer; the kernel re-crops every round and lowers the chain to a persistent text image, so cross-frame glyph chains are not lost (8b58feb, `<v555-4>` evidence) |
| Legacy bitmap fonts `.fnt/.fon` | Neither the reference project nor official artifacts contain such standalone bitmap font files; this kernel does not implement that file format and never falls back silently (explicitly unsupported) |
| Patch fonts | `hook.ini` + ttf CP932-carrier remap patches are detected at boot and force-injected into every `FONT` request |
| Missing-glyph fallback | Translation mode enables system-font missing-glyph fallback automatically; `--font` sets the default font and `--font-lock` forces a lock |


## Download

Prebuilt artifacts are on [Releases](https://github.com/NotFaceGUI/yuris-kernel/releases):

| Platform    | Artifact                                        | Contents                          |
| ----------- | ----------------------------------------------- | --------------------------------- |
| Windows x64 | `yuris-kernel-vX.Y.Z-windows-x64.zip`           | `yu-cli.exe` + `yu-serve.exe`     |
| Android     | `yuris-kernel-vX.Y.Z-android-universal.apk`     | Universal (arm64-v8a + x86_64)    |
| Android     | `...-android-arm64-v8a.apk` / `-x86_64.apk`     | Per-ABI packages                  |

The desktop build is unpack-and-run. On Android, install the APK and pick a game directory in the configuration screen. To build or debug the kernel yourself, continue to the next section.

## Quick start

### Requirements

- **Desktop**: Rust stable (2021 edition); Windows x64 verified, Linux / macOS unverified.
- **Android**: JDK 17+, Android SDK (`minSdk 24`, i.e. Android 7.0+);
  `tools/android/build.sh` automatically picks the highest version under `$ANDROID_HOME/ndk`.
- **Runtime data**: you must supply legally obtained game data; the repository ships none.

### Build

```bash
cargo build --release -p yu-cli
```

Windows x64 desktop is verified; Linux / macOS desktop is unverified. Android build commands are below and in the [Android](#android) section.

```bash
# Android: cross-compile .so + package APK
export ANDROID_HOME=/path/to/sdk ANDROID_NDK_HOME=/path/to/ndk JAVA_HOME=/path/to/jdk17
tools/android/build.sh                  # debug
BUILD_TYPE=release tools/android/build.sh
YURIS_SO_ONLY=1 tools/android/build.sh  # .so only
```

### Run

Data entry follows the official mount rules: if the project root has a `data/` directory, it is a development project layout (data root = `data/`); otherwise it is a release layout (data root = project root). All `*.ypf` files under the data root and its `pac/` are mounted by file name, later mounts overriding earlier ones; `update1..9.ypf` stack as incremental layers; loose-file content directories are layered on top of packs.

```bash
# Minimal run: game directory with data.ypf or data/
target/release/yu-cli run "<game-dir>" --mode desktop

# Windows desktop window
target/release/yu-cli run "<project>" --mode desktop --backend wgpu --debug-ui

# Local server + browser presentation; opens the browser by default, --no-open serves only
target/release/yu-cli serve "<project>" --backend wgpu --port 4173

# HMR
target/release/yu-cli dev "<project>" --backend wgpu --port 4173

# Cases
target/release/yu-cli case "<project>" --all

# Translation patches
target/release/yu-cli run "<project>" --mode desktop --patch gbk
target/release/yu-cli run "<project>" --mode desktop --patch big5
target/release/yu-cli run "<project>" --mode desktop --patch tunnel

# Rekeyed titles: specify the script key explicitly (8 hex digits; auto-detected by default); compress saves on write
target/release/yu-cli run "<project>" --mode desktop --backend wgpu \
  --script-key 0x1A2B3C4D --save-codec snappy

# E-mote model body key (decimal or 0x hex; defaults to YURIS_EMOTE_KEY)
target/release/yu-cli run "<project>" --mode desktop --emote-key 0x175058C9
```

## Text encoding

`--patch` selects the translation route; desktop, serve, and the Android configuration screen share the same values.

| Patch type        | Value (aliases)             | Notes                                                                                              |
| ----------------- | --------------------------- | -------------------------------------------------------------------------------------------------- |
| Original Japanese | `original` (`off` / `none` / `cp932` / `sjis` / `shift_jis`) | Untranslated original                                                              |
| Simplified Chinese| `gbk` (`cp936` / `gb2312`)  | Translation patch; the translated text lives in loose `ysbin/`, taking effect via "loose before pack" |
| Traditional Chinese | `big5` (`cp950` / `big-5`) | Same as above, for Hong Kong / Taiwan releases and traditional patches                             |
| Korean            | `cp949` (`uhc` / `euc-kr` / `kr`) | Korean patches and localized builds; shares GBK's lead table, so `auto` never guesses — select explicitly |
| Western European  | `cp1252` (`windows-1252` / `es`) | Spanish and other Western European single-byte localizations; `auto` never guesses — select explicitly |
| UTF-8 localized   | `utf8` (`utf-8`)            | Localized releases (e.g. Kagura) whose whole text is UTF-8; Auto usually detects it                |
| SJIS tunnel       | `tunnel` (`sjis_ext`)       | Patch that keeps the original encoding and appends a codepoint table; requires `sjis_ext.bin` in the game root |
| Auto              | `auto` (default)            | Detected via `codecs.json` → `sjis_ext.bin` → tool signatures; patch names are not recognized      |
| Runtime translation | `--translate` + `translate.json` (CP932 tunnel auto-extended, UTF-8 written directly) | Replaces in-file entries only, never writes back data; target codec follows the active `--patch` |
| Patch font        | `hook.ini` + ttf (auto-detected) | CP932-carrier glyph remap; force-injected into every `FONT` request at boot                     |
| v555 native multilingual | `config.sd` language number → `scenario/` / `sc_cn_scenario/` / `sc_tw_scenario/` | CP932 / GBK / Big5; not the `--patch` translation route |
| Unsupported       | —                           | exe / DLL injection patches (e.g. `setdll` loading `MyDll.dll` to swap fonts); automatic repacking (writing back into YPF) — the kernel only reads packs, so patches go through loose `ysbin/` or runtime `translate.json` |

> v555 native multilingual support is not the `--patch` translation route:
> `scenario/`, `sc_cn_scenario/` and `sc_tw_scenario/` variants are selected by
> the language number in `config.sd`, with CP932 / GBK / Big5 codecs respectively;
> `--patch gbk` is only for translation patches / legacy projects.

## Android

.so + lightweight Java shell

- Build: `tools/android/build.sh`, producing `app-debug.apk` / `app-release.apk` (arm64-v8a + x86_64).
- After installation, pick a game directory to run; saves go to `<game-dir>/save/`, and `.sd` files are byte-identical with desktop.
- Input: touch = left mouse button, two-finger vertical swipe = wheel, bottom-right corner toggles the virtual cursor.
- Exit: after the script `END`, return to the configuration screen.

## Architecture

`yu-engine` owns boot assembly and each frame's `Vm::tick_at` / render calls. The diagram shows data flow, not the crate dependency graph; `yu-trace` is a side attachment.

```mermaid
flowchart TD
    PROJ["Project root<br/>Release: *.ypf + pac/*.ypf<br/>Dev project: data/"]
    UPD["update1..9.ypf<br/>stacked mounts"]
    PATCH["Text encoding<br/>original / gbk / big5 / cp949 / cp1252 / utf8 / tunnel"]
    VFS["yu-vfs<br/>DirSource / YpfSource / Mount"]
    FMT["yu-format<br/>ysc · ysl · ysv · yst_list · yst%05d · yscfg"]
    RT["yu-rt<br/>TableSet → Vm::boot_with_aux<br/>tasks / commands / expressions / variable domains"]
    GFX["yu-gfx<br/>GfxHost → GfxState"]
    SND["yu-sound<br/>SoundHost"]
    SAV["yu-save<br/>SaveHost"]
    CF["CompositorFrame<br/>passes / layers / text"]
    CORE["yu-render-core<br/>TextureStore / TextComposer"]
    FONT["yu-font<br/>font rasterization"]
    SOFT["yu-backend-soft<br/>tests-only reference"]
    WGPU["yu-backend-wgpu<br/>GPU mode"]
    SURF["RGBA8 Surface"]
    HOST["Host<br/>headless / desktop / Android / browser presentation"]
    ENG["yu-engine<br/>boot / tick / render"]
    TRACE["yu-trace<br/>side-channel recording"]

    PROJ --> VFS
    UPD --> VFS
    PATCH -.-> FMT
    VFS --> FMT --> RT
    RT -->|"sync at command time"| GFX
    RT -->|"sync at command time"| SND
    RT -->|"sync at command time"| SAV
    GFX --> CF
    CF --> SOFT
    CF --> WGPU
    FONT -.-> CORE
    CORE -.-> SOFT
    CORE -.-> WGPU
    SOFT --> SURF
    WGPU --> SURF
    SURF --> HOST
    ENG -.->|"boot assembly"| RT
    ENG -.->|"tick / render"| CF
    TRACE -.-> VFS
    TRACE -.-> RT
    TRACE -.-> CF
```

Boot sequence: `Project` discovers the data entry → `Vm::boot_with_aux` loads tables and entry → `GfxState::from_tables` → `GfxHost` / `SoundHost` / `SaveHost` are installed into the VM. Each frame, `Vm::tick_at` runs tasks and domain hosts update synchronously at command time; `GfxState::frame()` produces a `CompositorFrame`, and the backend composites RGBA8.

## Project structure

| Path                                              | Contents                                   |
| ------------------------------------------------- | ------------------------------------------ |
| `crates/yu-log`                                   | Diagnostics and logging; error exit for all crates |
| `crates/yu-vfs`                                   | Data sources, YPF, mounts                  |
| `crates/yu-format`                                | ybn, YSSD, YMV, CP932/GBK/Big5             |
| `crates/yu-rt`                                    | VM, tasks, command dispatch, variable domains, ABI tables |
| `crates/yu-gfx`                                   | Render semantics and `CompositorFrame`     |
| `crates/yu-sound` / `crates/yu-save`              | Sound / save hosts                         |
| `crates/yu-font`                                  | Font discovery and glyph rasterization     |
| `crates/yu-render/core`                           | Shared contract for both backends          |
| `crates/yu-render/soft` / `crates/yu-render/wgpu` | CPU reference / primary GPU backend        |
| `crates/yu-engine`                                | boot / tick / render assembly              |
| `crates/yu-cli`                                   | CLI, server, HMR, cases                    |
| `crates/yu-platform/*`                            | Desktop, Android, browser presentation, input |
| `crates/yu-trace`                                 | Record / replay / diff                     |
| `android/`                                        | Android shell (Java)                       |
| `tools/android/build.sh`                          | .so cross-compilation + APK packaging      |

## Testing

```bash
cargo test --workspace
```

The repository ships no game data. Tests that need missing samples explicitly `SKIP` and count it; `YURIS_REQUIRE_SAMPLES=1` turns that into a failure. CI runs only sample-independent lib tests (`.github/workflows/ci.yml`); a full `--workspace` run also covers corpus and GPU cases, which need local samples and a usable GPU.

## Todo

- Rendering: multi-part layer geometry semantics; `CGINFO[SX/SY]` already covers injected assets and `COPY/COPY2` slices, but non-injected assets are still missing; fields such as `COLOR` and non-EXIST fields for missing targets are not closed out; half-pixel / quad phase and transition coverage await final verdicts from official screenshots.
- Text: the official two-layer model (pending display buffer + committed surface), `C/R/P/E`, width wrapping / kinsoku, and per-character styling are landed per REA; `TEXTINFO[CX/CY]` too. Remaining: GDI glyph ink/baseline not yet settled against official screenshots (DIV-GFX-056), and command ordering between text and image processing (DIV-GFX-076).
- Fonts: the game's own "Settings → Font" screen is wired to the full catalogue (host default font first + local system fonts), and switching in-game takes effect immediately; `--font` now means the default font, `--font-lock` keeps the old forced behavior. Remaining: per-glyph missing-glyph fallback and the game's hardcoded default label (DIV-FONT-012); bitmap fonts (`.fnt/.fon`) have no reference sample and stay explicitly unsupported.
- Formats: YSTB V2 lacks samples; the legacy YPF NUL-XOR dialect has no samples and is explicitly rejected.
- Runtime: `CSVINFO` not yet evidenced; `VAR` and `SAVEINFO` aligned with the official no-op behavior.
- Saves: `FILEACT` layer export not closed out; `FILEACT[EXEC]` refuses to execute (host security policy).
- Hosts: `REGINFO` is wired on desktop (Windows registry); Linux / macOS desktop and true wasm (in-memory data source + browser saves) are unverified.
- Movies: the built-in backend plays MPEG-1 program streams (video + MP2 audio) and YMV; desktop via system `ffmpeg` and Android via built-in full FFmpeg + MediaCodec cover more containers such as WMV/ASF, AVI, FLV, MP4/MKV/WebM (available under `auto`); FLASH and similar still need a new Flash host; `MOVIE[PLAY=0]` and A/V clock drift are not aligned.
- E-mote: the Serica-based `yu-emote` submodule is integrated; `.psb` model loading, `EMOTE` / `EMOTEINFO` driving, and soft / wgpu compositing are in place (see `docs/emote-parity.md` and `PROGRESS.md`). Remaining: `PLAY=2` / `RATIO` provisional mapping awaits official comparison, `EMOTEINFO[DATA]` round-trips only directly writable variables, and the official `_DXMODE=1` DXBUF copy layer is not modeled yet.

## Documentation

- `PROGRESS.md` — progress, errata, verification results
- `docs/architecture.md` — architecture
- `docs/cross-platform.md` — cross-platform capability matrix
- `docs/architecture/backends.md` — soft / wgpu boundary
- `docs/render-parity.md` — render semantics and evidence
- `docs/todo-inventory.md` — historical gap snapshot (2026-10-22; current status is tracked in `PROGRESS.md` and the individual ledgers)
- `docs/references/open-source-tools.md` — tool references
- `docs/release.md` — tag releases and artifacts
- `android/README.md` — Android shell build and on-device verification
- Each crate's `README.md` — responsibility boundary, ports, and verification commands; `crates/yu-platform` and `crates/yu-render` are directory indexes

## Acknowledgements

- [YU-RIS_Guide](https://github.com/TheVNConnoisseur/YU-RIS_Guide) —
  archive of official tools and SDKs (no license declared); the 27 system-variable ABI tables were extracted from its `YSCom.ycd`, and the repository ships no SDK / ycd originals; each table header records the source sha256 and covered version range (`crates/yu-rt/data/sysvar-abi-*.tsv`).
- [Yuris-Tyn](https://github.com/Weiss-UltimateSavior/Yuris-Tyn) —
  boot chain, task / driver shape, format facts, and golden regression reference; read-only.
- [RxYuris](https://github.com/ZQF-ReVN/RxYuris) — YSTB / YSCM / YSTL parsing flow, YSCOM loader.
- [YU-RIS-Script-Editor](https://github.com/Aionfatedio/YU-RIS-Script-Editor) —
  YSTB V5 segment order, V2 version-band detection, encoding auto-detection; no license declared, used as facts only, no code copied.
- [yuris_decompiler](https://github.com/shimamura-sakura/yuris_decompiler) —
  V2 expression type-qualifier mapping (`$@` / `&$` / `&@`) and V2/V5 structural facts;
  MIT, algorithm-level adoption with attribution (no source copied verbatim).
- [YURIS_TOOLS](https://github.com/jyxjyx1234/YURIS_TOOLS) — translation text workflow and tunnel codepoint allocation algorithm.

## Related repositories

- [yu-emote](https://github.com/NotFaceGUI/yu-emote) — E-mote (PSB/EMT) data layer and
  runtime (Serica); mounted as a submodule at `yu-emote/` and integrated into the kernel.

## Disclaimer

### Purpose

This project is a general-purpose YU-RIS compatible runtime, provided solely for technical study, research, interoperability testing, and lawful game development. It is an independent clean-room implementation and is not affiliated with, authorized by, sponsored by, or endorsed by the developers or publishers of the YU-RIS engine or related works; product names and trademarks such as YU-RIS and E-mote belong to their respective owners.

### Prohibited uses

You must not use this software to create, distribute, or disseminate any content that violates the laws or regulations of your jurisdiction, including but not limited to obscene or pornographic material, violence, fraud, infringing material, or other unlawful information. You must not use this software to circumvent any content moderation, age verification, copyright protection, or other safety or security mechanism, nor for piracy, unauthorized data distribution, or other infringing purposes.

### Content and data

This repository contains no official engine code, game data, saves, game assets, or original SDK files, and provides no game content. Documentation no longer includes game screenshots. Some YU-RIS games may be subject to age ratings or regional legal restrictions; you are responsible for confirming that you meet applicable age and content requirements and for obtaining the game, patches, and related assets lawfully. You must not use this software to distribute game data or assets you are not entitled to distribute.

### User responsibility

You bear sole and full responsibility for all content you create, distribute, or operate using this software and for your conduct. You must ensure your use complies with applicable laws and regulations, platform policies, age-rating requirements, and third-party rights (including copyright, trademark, personality, and other rights). The authors and contributors are not responsible for the acts of any user or third party.

### No warranty and limitation of liability

The software is provided "as is", without any express or implied warranty of any kind, including but not limited to merchantability, fitness for a particular purpose, compatibility, stability, save/data integrity, or non-infringement. To the maximum extent permitted by applicable law, the authors and contributors shall not be liable for any direct, indirect, incidental, special, or consequential damages (including but not limited to loss of data or saves, device damage, or third-party claims) arising from the use or misuse of this software.

### Response to known misuse

The authors reserve the right to refuse technical support, terminate collaboration, remove related content, or take other reasonable measures upon becoming aware that this software is being used for unlawful or prohibited purposes.

### License relationship

This disclaimer does not modify the terms of the project's open-source license (GPL-3.0-or-later) and does not replace any statement in [`LICENSE`](LICENSE), [`NOTICE`](NOTICE), or [`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md). By using this software you acknowledge that you have read and agree to this disclaimer.

## License

<a href="LICENSE"><img src="https://www.gnu.org/graphics/gplv3-127x51.png" alt="GPLv3 Logo" width="127" height="51"></a>

Open-source projects referenced by this project are listed in [Acknowledgements](#acknowledgements); third-party Rust crate dependencies use permissive licenses (MIT / Apache-2.0 / BSD / Zlib), while FFmpeg (LGPL-2.1-or-later) and the `yu-emote` submodule with its vendored Serica runtime (GPL-3.0-or-later) are also shipped in the repository/release artifacts. See [`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md) and [`third_party/licenses/`](third_party/licenses/) for the full inventory and license texts.

Unless otherwise stated, all source code is released under **[GPL-3.0-or-later](LICENSE)**. See
[NOTICE](NOTICE) for the full licensing statement; third-party components, dependency lists, and license texts are in
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) and
[`third_party/licenses/`](third_party/licenses/).

To distribute a modified version while keeping added code non-GPL-3.0, contact the author via [@NotFaceGUI](https://github.com/NotFaceGUI) for a separate license.
