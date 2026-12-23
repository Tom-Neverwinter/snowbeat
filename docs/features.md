# Feature checklist

Every feature of **Poweramp** (build-1035) and **BlackPlayer EX** (20.66), plus the plan's own, from the setting and screen names in their APKs (`reference_apks/`, 2026-12-07). Store, ads, licensing and translation entries are left out.

**How to use:** tick `[x]` to keep a feature and untick it to drop it. Add a note after a line if you want it changed.
Pre-ticked items are already built (✅) or already decided in `media-player-plan.md` (📋). Untick those too if you've changed your mind.

Source: **PA** Poweramp · **BP** BlackPlayer EX · **Plan** media-player-plan.md · **New** neither app · **Google** Android/Android Auto changes (`docs/research/google-platform-changes.md`) · **Research** other players (`docs/research/modern-players.md`).
**UI** = needs the phone screen (section 0) to be usable. Without one, it works only through Android Auto, the notification and settings.

---

## 0. Phone screen (a prerequisite for most of BlackPlayer)
- [x] **Phone UI in Rust (egui)**: library tabs, now playing, queue, settings. **Decided 2026-12-07:** car first, but it must also be a good player for walking. *(Plan)*
- [x] ✅ **Swipeable library tabs (pages)**, with the order and visibility editable ("Manage Pages") *(BP)* · UI: Settings → Display & Scale → Library pages
- [x] ✅ **Sliding left menu** *(BP)* · UI: ☰ in the header (an edge swipe would fight Android's back gesture); Back or a tap outside closes it
- [x] ✅ **Bottom navigation bar** (choose the number of items, show titles) *(BP)* · UI
- [x] ✅ **Start page**: the page shown when the app opens *(BP)* · UI
- [x] ✅ **XMB-style "big mode"** (PSP: one axis for categories, one for items) *(Plan)* · UI: ☰ → Big mode; categories across (swipe or tap), big rows down; Back steps out
- [x] ✅ **Landscape layout** and a screen-rotation lock *(PA, BP)* · UI
- [x] ✅ **Multi-select** in lists (play, queue, add to playlist, delete) *(BP)* · UI
- [x] ✅ **Fast A–Z scroller**, localized *(PA, BP)* · UI
- [x] ✅ **Search** across tracks, albums and artists, with category filters *(PA, BP)* · UI
- [x] ✅ **Swipe left/right** on now playing to change track; swipe to open the queue *(BP)* · UI
- [x] ✅ **Long-press menus** you can customize *(BP)* · UI: Settings → Library & Tools picks the entries (play next, queue, playlist, lyrics, select several, delete)
- [x] ✅ **Screen always on** while open *(BP)* · UI
- [x] ✅ **Floating remote** (a bubble over other apps) *(BP)*: a bar with previous / play-pause / next / close, dragged by the Snowbeat icon (Settings → Audio & Playback)

## 1. Playback engine
- [x] **Gapless playback** (same sample rate) ✅ *(PA, BP)*
- [x] **MP3/AAC gapless trimming** (encoder delay/padding) ✅ *(PA)*
- [x] **Accurate seek** ✅
- [x] **Low-power output** (AAudio deep-buffer) ✅ *(Plan)*
- [x] **Audio focus**: pause for calls and navigation, resume afterwards ✅ *(PA, BP)*
- [x] **Pause when headphones or Bluetooth disconnect** ✅ *(PA)*
- [x] ✅ **Gapless across a sample-rate change** (one 44.1 kHz and one 48 kHz track) *(PA "Prefer No Gap")*
- [ ] **Format & output line** (codec, kbps, kHz, channels; where the sound goes and the Bluetooth codec) *(#234)* — 🟡 Settings → Display & Scale → "Format & output"; file and speaker lines checked on the phone, the Bluetooth codec still to see with headphones
- [x] ✅ **Crossfade**: length, style, and a separate short crossfade for manual skips *(PA, BP)*
- [x] ✅ **Fade on play/pause/stop** and on seek, with lengths *(PA, BP)*
- [x] ✅ **Silence between tracks** (adjustable) *(PA)*
- [x] ✅ **Resume position**: remember the queue and position after a restart *(PA, BP)*
- [x] ✅ **Per-track resume** for long tracks (audiobooks, mixes) *(PA "Store/Restore Per Track Progress")*
- [x] ✅ **Bookmarks** inside a track *(BP)*
- [x] ✅ **A–B loop / start and end markers** *(BP)*: a song on repeat keeps both markers
- [x] ✅ **Playback speed and pitch control** *(BP)*
- [x] ✅ **Repeat**: off / all / one *(PA, BP)*
- [x] ✅ **Shuffle modes**: songs, albums, songs within a category, no-reshuffle *(PA, BP)*
- [ ] **"Previous" restarts the track first** (✅ built at 3 s; make it a setting?) *(PA, BP)*
- [x] ✅ **Ignore audio focus / no ducking** options *(PA)*
- [x] **Hi-res output**: 24-bit/float to USB DACs, bit-perfect *(PA)*: float at the song's rate ✅, bit-perfect USB ✅ (#182), 5.1/7.1 surround output ✅ on desktop (opt-in; Android to do) — #27
- [x] ✅ **High-quality resampler** (SoX-class) instead of Android's *(PA)*
- [x] ✅ **Dither / noise shaping** when reducing bit depth *(PA)*
- [x] **MP3/AAC hardware offload** (lowest battery; bypasses EQ) *(Plan phase 2)*: opt-in "Battery saver output", our own PCM through Android 16's offloaded AAudio path, so EQ and effects keep working — #30
- [x] ✅ **Surround downmix** (5.1 → stereo; today only front L/R plays) *(New)*

## 2. Sound (DSP)
- [x] ✅ **10-band graphic EQ** *(PA, BP)*
- [x] ✅ **Parametric EQ with AutoEQ headphone presets** 📋 *(PA)*
- [x] ✅ **ReplayGain**: track/album, preamp, preamp for untagged files, clipping prevention *(PA)*
- [x] ✅ **Limiter** *(PA)*: only acts on what is over full scale; anything else plays sample for sample
- [x] ✅ **Car profile**: EQ and compression for road noise, switched on when Android Auto connects 📋 *(Plan)*
- [x] ✅ **Custom number of EQ bands** and frequency range *(PA)*
- [x] ✅ **Bass and treble tone controls** *(PA)*
- [x] ✅ **Bass boost** *(BP)*
- [x] ✅ **Virtualizer / stereo widening** *(BP)*
- [x] ✅ **Reverb** with presets *(PA, BP)*
- [x] ✅ **Balance (left/right)** *(BP "Sound balance")*
- [x] ✅ **Amplifier / preamp** *(BP)*
- [x] ✅ **EQ presets**: save, rename, import/export *(PA, BP)*
- [x] ✅ **Per-folder / per-album / per-device presets** (e.g. one for the car, one for headphones) *(PA "Folder Presets")*
- [x] ✅ **EQ spectrum display** *(PA)*
- [x] **Room/vehicle sound correction** *(Research)*: a correction kept per output device (each Bluetooth device by name) ✅, loaded from REW (Room EQ Wizard) or AutoEQ Equalizer APO files ✅; measured in the app with the phone mic (log sweep, deconvolution, 1/6-octave smoothing, filters fitted to a house curve, saved as REW/APO files) ✅, measured on the Pixel in a room with a fan running (two runs matched) — #256
- [x] ✅ **Loudness scan** (EBU R128) to make ReplayGain values for untagged files *(Plan)*
- [x] ✅ **Mono downmix** (one earbud) *(New)*

## 3. Formats
- [x] **MP3, AAC/M4A, FLAC, Ogg Vorbis, ALAC, WAV, AIFF, CAF** ✅
- [x] ✅ **Opus**: 59 files in your library are skipped today
- [x] ✅ **APE (Monkey's Audio), WavPack** 📋 (APE not yet tried on a real file)
- [x] ✅ **DSD (DSF/DFF)** *(PA)*
- [x] ✅ **TTA**
- [x] ✅ **Tracker: MOD/XM/S3M/IT** 📋
- [x] **Game music: NSF, SPC, GBS, VGM** 📋: SPC ✅, NSF/NSFe ✅ (2A03; expansion chips to do), GBS ✅, VGM/VGZ ✅ (SN76489 PSG; FM chips to do) — own emulators, #54
- [x] ✅ **HE-AAC (SBR/PS)**: AAC (raw .aac and M4A) decodes with aac-decoder, which does SBR and parametric stereo
- [x] **WMA, PSF** (last) 📋: WMA v1/v2 ✅ (own decoder, #56); PSF/MiniPSF ✅ (own PS1 emulator: R3000A, kernel, timers, DMA, SPU with reverb)
- [x] ✅ **MIDI with a SoundFont** *(Plan table)*
- [x] ✅ **CUE sheets** (one big file shown as tracks) *(PA)*
- [x] ✅ **Playlists as files**: M3U/M3U8, PLS, XSPF *(PA, Plan)*
- [x] ✅ **Ignore video files** (your Music folder has 70 .mp4s) *(PA, BP)*
- [x] ✅ **Network streams / internet radio URLs** *(PA)*

## 4. Library and scanning
- [x] ✅ **Library database** with tags (fixes the 15 s scan at every start)
- [x] ✅ **Choose music folders** to scan *(PA, BP)*
- [x] ✅ **Folder blacklist** and **track blacklist** *(BP)*
- [x] ✅ **Skip hidden, `.nomedia`, ringtone and WhatsApp folders** *(BP)*
- [x] ✅ **Hide short tracks** (under N seconds) *(BP)*
- [x] ✅ **Auto-rescan** when files change, when charging, on SD card mount *(PA, BP, Plan)*
- [x] ✅ **Full rescan / reload tags** by hand *(PA, BP)*
- [x] ✅ **Remove deleted files automatically** *(BP)*
- [x] ✅ **Split multiple artists/genres/composers** ("A; B", "A feat. B") *(PA, BP "Multi Artist Support")*
- [x] ✅ **Album artist** used for grouping *(PA, BP)*
- [x] ✅ **Merge albums with the same title** *(BP)*
- [x] ✅ **Hide "Unknown" artist/album** *(PA, BP)*
- [x] ✅ **Hide small albums/artists/genres** *(BP)*
- [x] ✅ **Sort ignoring "The"** *(PA)*
- [ ] **Filename as title** when there's no tag (✅ built as a fallback) *(PA, BP)*
- [x] ✅ **Tag text encoding** option for old non-UTF-8 files *(PA)*

## 5. Browsing (categories and views)
- [x] ✅ **Artists → Albums → Tracks** *(PA, BP)*
- [x] ✅ **Album artists** *(BP)*
- [x] ✅ **Albums** *(PA, BP)*
- [x] ✅ **Genres** *(PA, BP)*
- [x] ✅ **Composers** *(PA, BP)*
- [x] ✅ **Years** *(PA, BP)*
- [x] ✅ **Folders**, flat and as a hierarchy *(PA, BP)*
- [x] ✅ **All tracks** *(PA, BP)*
- [x] ✅ **Recently added** (tracks and albums) *(PA, BP)*
- [x] ✅ **Recently played** *(BP)*
- [x] ✅ **Most played** (all time / this month) *(PA, BP)*
- [x] ✅ **Never played** *(BP)*
- [x] ✅ **Top rated** *(PA, BP)*
- [x] ✅ **Favorites** *(BP)*
- [x] ✅ **Sort options**: A–Z, date added, duration, year, path, most played, rating *(BP)*
- [x] ✅ **Grid or list views** per category, with grid sizes *(PA, BP)* · UI. Albums and Folders (the pages with covers)
- [x] ✅ **Track numbers and disc numbers** shown *(PA, BP)*
- [x] ✅ **Instant mix** (similar tracks to the current one) *(BP)*

## 6. Queue and playlists
- [x] ✅ **Queue view**: reorder, remove, clear, show total duration *(PA, BP)* · UI
- [x] ✅ **Play next / add to queue** *(PA, BP)*
- [x] ✅ **Restore the previous queue** *(BP)*
- [x] ✅ **What happens at the end of the queue** (stop, return to the category, repeat) *(PA)*
- [x] ✅ **Playlists**: create, rename, delete, reorder, add/remove tracks *(PA, BP)*
- [x] ✅ **No duplicates when adding** *(PA)*
- [x] ✅ **Import/export playlists** (M3U), import Android's system playlists *(PA, BP)*
- [x] ✅ **Synchronized playlists** (kept in step with an .m3u file) *(BP)*
- [x] ✅ **Auto-backup of playlists** *(BP)*
- [x] ✅ **Smart playlists** (`score ≥ 3 AND not played in 30 days AND in season…`) 📋 *(Plan)*

## 7. Ratings, stats and smart lists (yours)
- [x] **👍/👎 in Android Auto and the notification** ✅ buttons (they write a log only) 📋 full model *(Plan)*
- [x] ✅ **Skip ≠ dislike cooldowns** (2 days / 30 / 90 / review) *(Plan)*
- [x] ✅ **Car Keepers, Quiet Favorites, Review list** *(Plan)*
- [x] ✅ **Seasonal/holiday rules** on every queue 📋 *(Plan)*
- [x] ✅ **Ratings written to file tags** (POPM, FMPS, APE, MP4) when idle 📋 *(Plan)*
- [x] ✅ **Import ratings already in tags** (from BlackPlayer/Poweramp/MusicBee) 📋 *(PA, Plan)*
- [x] ✅ **5-star ratings** as well as 👍/👎 *(PA, BP)*
- [x] ✅ **Play counts and listening statistics** (time played, tracks per month, top artists) *(BP)*
- [ ] **"Count as played" threshold** (✅ decided: 50% or 4 min) *(PA)*
- [x] ✅ **Export/import statistics** *(BP)*

## 8. Tags, album art and lyrics
- [x] ✅ **Album art on the now-playing screen, Android Auto and the lock screen** (embedded, or `cover.jpg`/`folder.jpg`) *(PA, BP)*
- [x] ✅ **Prefer embedded art over folder art** (or the reverse) *(BP)*
- [x] ✅ **Set an album cover by hand** from the gallery *(BP)* · UI
- [x] ✅ **Embed a cover into the files** *(BP)*
- [x] ✅ **Download missing covers** from the internet *(PA, BP)*: needs an outside service (MusicBrainz Cover Art Archive is free). Done through Last.fm (an allowed integration), not MusicBrainz
- [x] **Artist images and biographies** *(BP)*: ✅ an "About" on each artist's page with the photo (else one of their song covers) and first paragraph from Wikipedia (no key; Last.fm bio as fallback), fetched once and kept for offline
- [x] ✅ **Tag editor** 📋 *(BP)* · UI
- [x] ✅ **Lyrics**: embedded tags and `.lrc` files, synced scrolling, offset *(PA, BP)* · UI
- [x] ✅ **Edit and save lyrics** *(BP)* · UI
- [x] ✅ **Search the web for lyrics** *(BP)*: lyrics editor → Find on the web (LRCLIB)

## 9. Car, buttons and voice
- [x] **Android Auto media app** with a browse tree ✅ (DHU test still to do) *(Plan)*
- [x] **Steering-wheel next/prev/play** (via the media session) ✅
- [x] **Voice: "play music on Car Player"** ✅ (shuffles all for now)
- [x] **Voice search for a song, artist or album** ("play Skyfall on Car Player") ✅ *(BP "Voice Play")*
- [x] ✅ **Bluetooth gesture fallback** (double-tap = 👍, next twice = 👎, prev→next = undo) 📋 *(Plan)*
- [x] ✅ **Headset button presses**: double/triple for next/previous, long press *(PA, BP)*
- [x] ✅ **Long-press volume keys to change track** *(PA)*: setting, while the app is on screen (Android gives apps no volume keys with the screen off)
- [x] ✅ **Auto-play when Android Auto or Bluetooth connects** *(BP "Bluetooth Connected Start", Plan)*
- [x] ✅ **Auto-play when a wired headset is plugged in** *(BP "Analog Connected Start")*: until Android stops the paused player, about a minute after a pause
- [x] ✅ **Spoken confirmation** of 👍/👎 ("liked", "resting for a month") 📋 *(Plan)*
- [x] ✅ **Driving mode** (only score ≥ 0, not cooling down, in season) 📋 *(Plan)*

## 10. Notification, lock screen and widgets
- [x] **Media notification** with controls ✅ *(PA, BP)*
- [x] ✅ **Choose the notification buttons** (up to 6) *(PA)*
- [x] ✅ **Colorized notification** from the album art *(PA)*
- [x] ✅ **Remove the notification when paused** for a while, or keep it *(PA, BP)*
- [x] ✅ **Own lock-screen player** (instead of Android's) *(PA, BP)*: "Show over the lock screen", plus "Pop up over the lock screen" (the screen going off while playing brings Snowbeat up from any app; uses Display over other apps)
- [x] ✅ **Home-screen widgets** (4×1, 4×2, 2×2) *(PA, BP)*
- [x] ✅ **Quick Settings tile** *(New)*
- [x] ✅ **App shortcuts** (long-press the icon: shuffle, Car Keepers) *(BP "Create Shortcut")*

## 11. Look and feel
- [x] ✅ **Skins/themes** *(PA, Plan)*
- [x] ✅ **Dark / black / light themes**, follow day/night *(PA, BP)*
- [x] ✅ **Accent color**, colors taken from the album art *(PA, BP)*
- [x] ✅ **Blurred album-art background** *(PA, BP)*
- [x] ✅ **Custom font** and font sizes *(BP)*
- [x] ✅ **Animations and page transitions** *(BP)*
- [x] ✅ **Third-party skin packs** *(PA)*: Settings → Display & Scale → Skin → Load skin file (key = #RRGGBB lines; example in docs/skins/aurora.txt)

## 12. Visualizer
- [x] ✅ **Milkdrop-style visualizer** 📋 *(PA, Plan)*: our own in Rust/GLSL, not projectM (no .milk presets). Tap the level strip on Now Playing; tap for the next of 7 presets (Ribbons, Keys, Halo, Tunnel, Plasma, Starfield, Kaleidoscope), Back to leave
- [x] ✅ **Spectrum bars** (simple, cheap) *(PA, BP)*
- [x] ✅ **Visualizer in the library / now-playing screen** *(PA)*

## 13. Integrations (your allowed set: Last.fm, Kodi, Home Assistant)
- [x] ✅ **Last.fm scrobbling**, queued offline 📋 *(PA, BP, Plan)*
- [x] ✅ **Last.fm love on 👍** 📋 *(Plan)*
- [x] ✅ **Last.fm tags for holiday/genre detection** 📋 *(Plan)*
- [x] ✅ **Import Last.fm history** (`tools/lastfm_export.py` data) *(Plan)*
- [x] ✅ **Kodi**: continue on Kodi, remote, rating sync *(Plan)*: Settings → Kodi (JSON-RPC over HTTP); ⋮ → Continue on Kodi; remote buttons; 👍/👎 → Kodi user rating
- [x] ✅ **Home Assistant**: `media_player` entity, automations, holiday switch *(Plan)*: Settings → Home Assistant (REST + token); media_player.snowbeat state for automations; an input_boolean drives holiday music. HA can't control the app (that needs an HA-side integration)
- [x] ✅ **"Now playing" broadcast** for other apps (e.g. Tasker) *(PA, BP)*

## 14. Tools and housekeeping
- [x] ✅ **Sleep timer**: minutes, "finish the current track", +5 min *(BP)*
- [x] **Backup/restore settings, playlists and stats** (automatic) *(PA, BP)*
- [x] **Delete a track or folder** from the app *(PA, BP)*
- [x] ✅ **Share a track** *(BP)*
- [x] ✅ **Set a track as ringtone/notification sound** *(BP)*
- [x] ✅ **Open the file location** / show file path *(BP)*
- [x] ✅ **Split the encoders into their own crate** (`encode.rs`), so the SDR/trunking project can reuse them *(New)*
- [x] ✅ **Convert to AAC (M4A 256 kbps)** *(New)*: gapless and tagged; the phone's own encoder (MediaCodec) on Android, checked on the Pixel, and a pure-Rust one (chelys-aac) elsewhere
- [x] ✅ **Convert to MP3 in pure Rust** (chelys-mp3, was LAME in C) *(New)*: about 2.6 times faster on the Pixel, level with LAME on music by a masking measure, and no more 26 ms of silence at the start

## 15. Left out by default (tick to bring back)
- [ ] **Chromecast / casting**: outside your allowed integrations *(PA, BP)*
- [ ] **Podcasts and mixes** *(BP)* — out of scope for now (your call, #163)
- [x] ❌ **Video search / web video** *(BP)* — not planned: not audio (#164)
- [x] ✅ **Scrobbling through other apps** (Simple Last.fm Scrobbler): we scrobble directly *(PA, BP)*; option: Settings → Last.fm → "Tell scrobbler apps what's playing" (Simple Last.fm Scrobbler and Scrobble Droid broadcasts)
- [x] **Choice of decoder backend** (ExoPlayer/MediaPlayer): we have one engine *(BP)*: our own decoders first (now with AC-3), Android's MediaCodec as a fallback on the phone (E-AC-3 in MP4/M4A) — #166
- [ ] **Shizuku / root tweaks, direct volume control hacks** *(PA)*: Bluetooth codec (SBC/AAC/aptX/aptX HD/LDAC and its bitrate) set from Settings through Shizuku ✅ built, not yet tried with headphones; turning off Bluetooth absolute volume isn't possible (the shell can't set it, only root) — #167
- [x] **Loading custom native libraries** *(PA)*: decoder plug-ins (.so/.dll) for more formats, added by hand in Settings › Audio & Playback › Plug-ins, kept in the app's private folder; a 5-function C interface, with a complete example in crates/plugin-example — #168

## 16. Android platform (Google changes, 2024–2026)
- [x] ✅ **Predictive back breaks Back on Android 16+** (`onBackPressed` is never called at targetSdk 36): use `OnBackInvokedCallback` and forward Back to egui *(Google)*
- [x] ✅ **Android 17 background-audio hardening**: start playback only from a user action or with the foreground service running; test with `cmd audio set-enable-hardening throw` *(Google)*
- [x] ✅ **Start the foreground service before requesting audio focus** on every path (Android Auto starting playback in the background) *(Google)*
- [x] ✅ **16 KB page size: check the GNU_RELRO alignment** in `build-apk.sh` and smoke-test the Pixel in 16 KB mode *(Google)*
- [x] ✅ **targetSdk 37 prep**: `ACCESS_LOCAL_NETWORK` permission for Kodi/Home Assistant; no `System.load` from writable paths *(Google)*
- [x] ✅ **Sideloading under developer verification (2027)**: keep ADB installs or register a free limited-distribution package *(Google)* — decided: keep ADB installs for now (#175)
- [x] ✅ **Gemini/Assistant voice (Android Auto VC-1)**: `MEDIA_PLAY_FROM_SEARCH` intent filter, `onPrepareFromSearch`, artist/album/title extras, connecting/error states *(Google)*
- [x] ✅ **Thumbs rating by voice**: `setRatingType(RATING_THUMB_UP_DOWN)` and `onSetRating` *(Google)*
- [x] **Android Auto quality checks on the DHU**: no autoplay on connect (MA-1), response-time limits (DR-1/2/3), Gemini as the assistant *(Google)*
- [x] ✅ **Playback resumption after reboot**: `EXTRA_RECENT` in `onGetRoot` so the player shows in the media carousel *(Google)*
- [x] ✅ **Bluetooth "play" after the app's process died** (media-button receiver) *(Google)*
- [x] ✅ **Output switcher button** (`showSystemOutputSwitcher`) *(Google)* · UI (off by default: it also offers Chromecast; Settings → Audio & Playback)
- [x] **Bit-perfect USB DAC output** via `AudioMixerAttributes` *(Google)*: opt-in, at each song's rate; checked with a UGREEN CM720 DAC — #182
- [x] ✅ **Android 18 soft memory limits**: free egui/GL caches when in the background *(Google)* — onTrimMemory drops cover textures and thumbnails; on the Pixel, going home took the app from 133 to 83 MB

## 17. From other players (research)
- [x] ✅ **Smart fades**: crossfade shaped by how tracks end and begin, none between tracks of the same album *(Research)*
- [x] ✅ **Beat-matched transitions** (AutoMix style; needs BPM) *(Research)* · UI (Settings → Audio & Playback, under crossfade): when the two songs' tempos are within 4 %, the next song starts so its beats land on the old one's. Not done: fading over whole bars, tempo nudging
- [x] ✅ **Skip silence** at the start/end of tracks *(Research)*
- [x] ✅ **Automatic track/album ReplayGain** (album gain when a whole album plays in order) *(Research)*
- [x] ✅ **ReplayGain 2.0 and R128 tags** (`R128_TRACK_GAIN` in Opus, -18 LUFS reference) *(Research)*
- [x] ✅ **On-device sonic analysis** (BPM, key, energy, similarity), check model licenses first *(Research)*: plain DSP, no model (so no model licence): Settings → Library & Tools → Measure songs
- [x] ✅ **Sonically similar radio** *(Research)*: "Songs like this" (tap the BPM on Now Playing, or long-press); Guest DJ dropped (#190)
- [x] ✅ **Sonic Adventure**: a playlist that travels from one track to another *(Research)*: long-press a song → Sonic Adventure to this song
- [x] ✅ **Time-of-day and weekday mixes** (daylist style, from our play log) *(Research)*
- [x] ✅ **"On this day" and co-listening mixes** from the play log and Last.fm history *(Research)*
- [x] ✅ **Endless Auto-DJ queue** refilled by rule *(Research)*
- [x] ✅ **Multiple saved queues**, each resuming where it left off *(Research)*
- [x] ✅ **Ordered "play next"** (keeps the order you tapped) *(Research)*
- [x] **Android Auto custom browse actions** (Play next, Add to Car Keepers on list items) *(Research)*: not possible yet, Android Auto 18.1 ignores browse actions (tried twice; the patch is kept in targets/patches) — #197
- [x] ✅ **Android Auto configurable tabs/rows and A–Z splits** for long lists *(Research)*: tabs setting (Home + first 3 Manage Pages pages); lists over 150 split into A–Z folders. Grid rows not done (items have no artwork)
- [x] ✅ **Spoken track announcements** on track change *(Research)*
- [x] ✅ **Word-synced lyrics** (enhanced LRC, TTML, SYLT) and a sync editor *(Research)* · UI: song.ttml beside the song, ID3 SYLT, and Stamp next line / Undo stamp in the lyrics editor
- [x] ✅ **Waveform seekbar** *(Research)* · UI
- [x] ✅ **Crossfeed** for headphones *(Research)*
- [x] ✅ **Per-track volume/speed/EQ offsets** *(Research)*
- [x] ✅ **Repeat a track N times**, sleep timer by track count *(Research)*
- [x] ✅ **Pause at zero volume** *(Research)*
- [x] ✅ **Duplicate track detection** *(Research)*
- [x] ✅ **Inbox for newly added files** (MusicBee style) *(Research)*
- [x] ✅ **Typo-tolerant search and search inside lyrics** *(Research)*
- [x] ✅ **Embedded chapters** (M4B/MP3 CHAP) *(Research)*
- [x] ✅ **Yearly listening recap** *(Research)* · UI: worked out in the background
- [x] ✅ **Vocal reduction** *(Research)*
- [x] ✅ **Check that Gemini doesn't take over Bluetooth media buttons** (fixed in Poweramp build-1020) *(Research)* — checked on the Pixel: Snowbeat keeps the media buttons after Gemini opens

## 18. Needs your approval (outside services or beyond "local files")
- [x] ✅ **ListenBrainz scrobbling** *(Research)* · UI (Settings → ListenBrainz: user token; plays queued offline, same rules as Last.fm). Not done: likes as ListenBrainz feedback (needs MusicBrainz IDs)
- [x] ✅ **AcoustID fingerprinting and MusicBrainz auto-tagging** *(Research)* · UI (Edit tags: Look up on MusicBrainz, and Identify by sound). Chromaprint's algorithm in our own Rust; the app key comes from the untracked .env at build time
- [x] ✅ **LRCLIB synced-lyrics download** *(Research)*: synced first, plain if that is all there is; only when you ask
- [x] **Wear OS companion** (controls and a tile) *(Research)* — the watch's own media controls drive Snowbeat; the Snowbeat tile shows the song and its previous / play-pause / next work through the watch's copy of the session (granted once over adb, see `android/build-wear.sh`); its 👍 needs a watch whose Play services passes phone messages
- [x] **OpenSubsonic / Navidrome / Jellyfin client** *(Research)*: OpenSubsonic/Navidrome ✅ and Jellyfin ✅ (opt-in; browse artists and albums, copy them into the music folder as the original files) — #217
- [x] **DLNA/UPnP and SMB/WebDAV network shares** *(Research)*: sharing the music folder ✅ (WebDAV r/w with a password, DLNA server), copying from other WebDAV/DLNA/SMB shares ✅ (SMB opt-in; 2.x, no SMB 3 encryption) — #218
- [x] **LLM for free-form voice requests** ("play something upbeat") *(Research)*: mood requests ✅ without an LLM (upbeat, chill, sad, happy, from measured tempo/loudness/key/brightness, or genre before measuring); an LLM not built — #219
