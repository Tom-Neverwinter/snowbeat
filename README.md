# Snowbeat

[![tests](https://github.com/Tom-Neverwinter/snowbeat/actions/workflows/tests.yml/badge.svg)](https://github.com/Tom-Neverwinter/snowbeat/actions/workflows/tests.yml)
[![latest release](https://img.shields.io/github/v/release/Tom-Neverwinter/snowbeat?include_prereleases&label=release)](https://github.com/Tom-Neverwinter/snowbeat/releases)
[![downloads](https://img.shields.io/github/downloads/Tom-Neverwinter/snowbeat/total)](https://github.com/Tom-Neverwinter/snowbeat/releases)
[![open issues](https://img.shields.io/github/issues/Tom-Neverwinter/snowbeat)](https://github.com/Tom-Neverwinter/snowbeat/issues)
[![closed issues](https://img.shields.io/github/issues-closed/Tom-Neverwinter/snowbeat)](https://github.com/Tom-Neverwinter/snowbeat/issues?q=is%3Aissue+is%3Aclosed)
[![last commit](https://img.shields.io/github/last-commit/Tom-Neverwinter/snowbeat)](https://github.com/Tom-Neverwinter/snowbeat/commits/main)
[![commit activity](https://img.shields.io/github/commit-activity/m/Tom-Neverwinter/snowbeat)](https://github.com/Tom-Neverwinter/snowbeat/commits/main)
[![top language](https://img.shields.io/github/languages/top/Tom-Neverwinter/snowbeat)](https://github.com/Tom-Neverwinter/snowbeat)

A music player for Android that plays the files on your phone. It's built for the car first (Android Auto, big buttons, steering-wheel controls) and works as an everyday player too. It's written in Rust: the audio engine, the library and the phone screen (egui) are all Rust, with a small Java layer for the Android parts.

There are no ads, accounts or cloud library. Nothing leaves the phone unless you turn on one of the optional integrations, such as Last.fm scrobbling.

## What it does

- **Plays:**
  - MP3, AAC/M4A (HE-AAC too), Ogg Vorbis, Opus, WMA, and M4B audiobooks with chapters
  - lossless: FLAC, ALAC, WAV/RF64/BWF, AIFF, CAF, APE, WavPack, TTA and DSD (DSF/DFF)
  - tracker modules (MOD, XM, S3M, IT), MIDI with a SoundFont, and game music (PSF, SPC, NSF, GBS, VGM)
  - CUE sheets, M3U/PLS/XSPF playlists and internet radio
- **Playback:**
  - gapless playback, with crossfades you can shape
  - ReplayGain
  - a speed you can set per song, and start and end markers that hold on repeat
  - a battery saver output (Android 16), where the audio chip plays several seconds at a time while the processor sleeps
  - its own high-quality resampler
- **Sound:**
  - 10-band EQ or your own band layout, with presets and per-song, per-folder or per-device EQ
  - AutoEQ headphone correction
  - a compressor for road noise
  - reverb, crossfeed and a limiter
  - bit-perfect output to USB DACs, and 5.1/7.1 output in the Windows build
- **Library:**
  - tags, folders, artists, albums, genres and years
  - smart playlists
  - 👍/👎 ratings that steer shuffle
  - a holiday-music filter outside the season, and a driving mode
- **Car:**
  - Android Auto browsing and playback
  - steering-wheel button gestures, including a double-press to like a song
  - a car EQ profile that switches on by itself
- **Phone:**
  - Now Playing with a waveform seekbar, synced lyrics and chapters
  - landscape layout
  - multi-select in lists
  - home-screen widgets and a quick-settings tile
- **Optional, off until you set them up:**
  - Last.fm and ListenBrainz scrobbling that queues while you're offline
  - Kodi and Home Assistant
  - sharing your music folder on the home network (WebDAV, DLNA), and copying from other shares

## Sound quality

With no effects on, a song reaches the output unchanged: the limiter only touches what is over full scale. `tools/spectrum_test.py` measures this through the app's own code on a PC:

| What | Result |
|---|---|
| Response, 20 Hz to 20 kHz | within 0.0001 dB, at 44.1 to 192 kHz |
| Noise and distortion of a full-scale tone | below -150 dB |
| Equalizer | within 0.0001 dB of its formulas |
| MP3, AAC, Vorbis, Opus, FLAC and ALAC test files | match FFmpeg to -118 dB or better |

These are the numbers inside the app; your phone, headphones and Bluetooth add their own.

The full checklist, with what's done and what's planned, is in [`docs/features.md`](docs/features.md). Each open line has a matching [issue](../../issues).

## Requirements

- Android 14 or newer (minSdk 34), on a 64-bit ARM phone. It's tested on a Pixel 9 Pro XL.
- Android Auto, if you want to use it in the car.

## Download

Ready-built APKs are on the [Releases](../../releases) page. They're debug-signed test builds: Android asks you to allow installs from unknown sources, and you can't update over a copy you built yourself without uninstalling it first.

Releases also carry a Windows build, `Snowbeat-…-windows-x64.exe`: the same screen in a window, playing your Music folder. It's a single unsigned program, so Windows SmartScreen may warn before the first start ("More info" → "Run anyway"). Its library and settings live in `%APPDATA%\Snowbeat`. Phone-only parts (Android Auto, the notification, widgets) aren't there.

## Building

The APK is built without Gradle, using only the Android SDK's own tools. The script runs in Git Bash on Windows; it uses the NDK's Windows toolchain paths.

```sh
sh android/build-apk.sh      # writes android/out/carplayer.apk (debug-signed, arm64)
sh android/build-wear.sh     # writes android/out/snowbeat-wear.apk, the Wear OS tile (same signing key)
```

You need:
- Rust with the `aarch64-linux-android` target
- the Android SDK with an NDK, build-tools and platform 36. Set `ANDROID_HOME` if your SDK isn't at the script's default path.
- a JDK

The same screen also runs as a desktop window, which is handy for working on the UI:

```sh
cargo run -p player-ui       # plays ~/Music, or test-fixtures/ if that's empty
sh desktop/build-windows.sh  # writes desktop/out/Snowbeat.exe, the release Windows build
```

Tests:

```sh
cargo test --workspace
cargo test -p player-core --test core -- --ignored --test-threads=1   # plays real audio through the output device
python tools/spectrum_test.py   # frequency response, distortion and codecs (needs ffmpeg and numpy)
python tools/phone_test.py      # power, wake-ups and memory on a connected phone
```

## Layout

| Path | What's there |
|---|---|
| `crates/core` | engine, library (SQLite), chapters, Last.fm and the other integrations |
| `crates/decode` | `player-decode`: the file decoders, CUE sheets, loudness, EQ/limiter and HTTPS (shared, see below) |
| `crates/encode` | the encoders used by the converter |
| `crates/ui` | the egui screen, shared by the phone and the desktop runner |
| `crates/android` | the JNI bridge |
| `android/` | the Java host (activity, playback service, widgets, tile), resources and the build script |
| `tools/` | the measuring scripts: sound on a PC, power and memory on a phone |
| `vendor/` | libraries with our own changes, marked "Snowbeat patch" |
| `docs/` | the feature checklist and research notes |

### Shared with dsd-rst

`crates/decode` (`player-decode`) is also used by dsd-rst (DSD RST), the owner's
digital-voice radio decoder, to read recorded calls in any of these formats. dsd-rst pins a commit of this
repo and builds it with `default-features = false` (no streaming, MIDI, tracker modules or game music). So:

- a decoder fix here reaches both programs once dsd-rst moves its pin;
- keep `player-decode` free of player state and of C code (dsd-rst builds pure Rust only);
- run `cargo build -p player-decode --no-default-features` before changing its public API.
