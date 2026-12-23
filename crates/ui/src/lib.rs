//! Minimalist phone & desktop UI for Snowbeat (`egui` / `eframe`), modeled after BlackPlayer EX, Poweramp,
//! and the Sony PSP XMB, with soft atmospheric snowfall and `dsd-rst`-inspired hardware themes.

mod fonts;
pub mod icons;
pub mod snow;
pub mod theme;
mod viz;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// A tag-write batch is running or waiting for Android's permission (see `CoreContext::write_tags`).
static TAG_WRITE_BUSY: AtomicBool = AtomicBool::new(false);
/// Songs that didn't fit in this batch of tag writes (see `STAGE_MOST`): they go next, once it's done.
static TAG_WRITE_REST: Mutex<Vec<(PathBuf, player_core::tagwrite::TagEdit)>> = Mutex::new(Vec::new());
/// How much one batch may stage, in bytes and in files: every song staged is a whole second copy on the phone.
const STAGE_MOST: (usize, usize) = (500 << 20, 500);
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{
    Align, CentralPanel, Color32, ColorImage, Context, FontFamily, FontId, Frame, Id, Layout,
    Margin, Panel, Popup, Pos2, Rect, RichText, ScrollArea, Sense, Shape, Stroke, StrokeKind,
    TextEdit, TextureHandle, TextureOptions, Ui, Vec2,
};
use icons::{Icon, icon_button, paint_crystal_emblem, paint_icon};
use player_core::decode;
use player_core::encode::{ALL_PRESETS, EncodeFormat, output_path_for, transcode_file};
use player_core::engine::{Cmd, Engine, Repeat, ReplayGainMode, State, Status};
use player_core::library::{
    Item, Library, SEP, SeasonMode, TRACK, TrackLinks, TrackStats, is_holiday_window, now_unix,
};
use snow::{SnowDensity, SnowField, SnowMode, SnowSpeed};
use theme::{ALL_THEMES, AppTheme, Palette, UiStyle};

pub const APP_NAME: &str = "Snowbeat";
const BOOT_SPLASH_SECS: f32 = 0.65;

/// Shared process-wide state owned jointly by the UI and (on Android) `PlaybackService`.
/// Settings › Share on the network › Copy from another share.
#[derive(Default)]
struct NetBrowse {
    servers: Vec<player_core::netshare::Server>,
    server: Option<player_core::netshare::Server>,
    /// The folders opened so far: (id, name).
    path: Vec<(String, String)>,
    entries: Vec<player_core::netshare::Entry>,
    busy: bool,
    copying: bool,
    stop: Arc<AtomicBool>,
    status: String,
}

pub struct CoreContext {
    pub engine: Engine,
    pub db_path: PathBuf,
    pub music_dir: Mutex<PathBuf>,
    pub lastfm_dir: Option<PathBuf>,
    pub scanning: AtomicBool,
    /// The scan asked for and not begun yet: 0 none, 1 a rescan, 2 a full rebuild.
    scan_wanted: std::sync::atomic::AtomicU8,
    pub scan_msg: Mutex<String>,
    pub converting: AtomicBool,
    pub convert_permille: AtomicU32,
    pub convert_msg: Mutex<String>,
    pub pause_on_noisy: AtomicBool,
    pub auto_hide_nav: AtomicBool,
    pub sys_top_px: AtomicU32,
    pub sys_bottom_px: AtomicU32,
    pub initial_settings: Mutex<std::collections::HashMap<String, String>>,
    pub db_rev: AtomicU64,
    /// Android Back (predictive back gives no key event): the UI can step back itself; one is waiting.
    pub ui_can_back: AtomicBool,
    pub back_pending: AtomicBool,
    /// The system is short of memory: drop cover textures and thumbnails (they reload when shown).
    pub trim_pending: AtomicBool,
    ui_ctx: Mutex<Option<egui::Context>>,
    /// Sleep timer: when to pause; a newer timer bumps the generation so older ones do nothing.
    sleep_at: Mutex<Option<Instant>>,
    sleep_gen: AtomicU64,
    on_play_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Turns the platform's keep-screen-on window flag on or off (Android).
    screen_on_hook: Mutex<Option<Arc<dyn Fn(bool) + Send + Sync>>>,
    /// Asks the platform to delete these files (Android: the system's delete confirmation). None: delete directly.
    delete_hook: Mutex<Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>>,
    /// Opens the platform's file picker to save ("backup") or load ("restore") a library backup.
    file_hook: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    /// Calls a method of the platform's activity by name with one string (Android: share, output switcher).
    platform_hook: Mutex<Option<Arc<dyn Fn(&'static str, String) -> bool + Send + Sync>>>,
    /// The platform's dark mode: -1 unknown, 0 light, 1 dark.
    system_night: std::sync::atomic::AtomicI8,
    /// The last 👍/👎 and the song's rating before it, for undo.
    last_rating: Mutex<Option<(String, [i64; 6])>>,
    /// The car profile is in use (car mode on and the setting enabled).
    pub car_profile_active: AtomicBool,
    /// Where the sound goes, for the format line: device, and for Bluetooth the codec (from Android).
    pub output_desc: Mutex<String>,
    /// Decoder plug-ins the user added (the app's own folder, never shared storage).
    pub plugin_dir: PathBuf,
    /// The last room/car measurement and the correction fitted to it, for the graph.
    /// (the output it was measured on, as [`Self::peq_key`], the measurement, the fit)
    pub room: Mutex<Option<(String, player_core::roomeq::Response, player_core::dsp::ParametricEq)>>,
    /// The output a measurement started on: a correction is only saved for the device it was measured on
    room_for: Mutex<String>,
    /// Bumped when a cover changes by hand, so the UI reloads the one it shows.
    art_epoch: AtomicU64,
    /// A message for the UI's toast from another thread (e.g. the result of a delete).
    pub notice: Mutex<Option<String>>,
    /// The music folder shared on the network (WebDAV + DLNA), and where to reach it or why it isn't running.
    share: Mutex<Option<player_core::share::Share>>,
    pub share_status: Mutex<String>,
}

impl CoreContext {
    pub fn new(data_dir: PathBuf, default_music_dir: PathBuf, lastfm_dir: Option<PathBuf>) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&data_dir);
        // plug-ins first, so the first scan already finds the formats they play
        for (f, r) in player_core::plugin::load_dir(&data_dir.join("plugins")) {
            if let Err(e) = r {
                eprintln!("plug-in {}: {e}", f.display());
            }
        }
        let db_path = data_dir.join("library.sqlite");
        // an update downloaded last time has been installed by now (or abandoned): don't keep 20 MB around
        let _ = std::fs::remove_file(db_path.with_file_name("update.apk"));
        // a restore staged last run replaces the library before anything opens it
        let pending = data_dir.join("restore-pending.sqlite");
        if pending.exists() && Library::check_backup(&pending).is_ok() {
            if db_path.exists()
                && let Err(e) = Library::keep_logins(&db_path, &pending)
            {
                eprintln!("restore: logins not kept: {e}");
            }
            // the library it replaces is kept beside it (one), should the backup turn out to be the wrong one
            let _ = std::fs::rename(&db_path, data_dir.join("library-before-restore.sqlite"));
            for ext in ["sqlite-wal", "sqlite-shm"] {
                let _ = std::fs::remove_file(db_path.with_extension(ext));
            }
            let _ = std::fs::rename(&pending, &db_path);
        }

        // Open SQLite ONCE and load all settings in a single <0.5 ms query so cold boot is instantaneous.
        let settings = Library::open(&db_path)
            .ok()
            .map(|lib| {
                player_core::decode::GAIN_NOTES.lock().unwrap().extend(lib.gain_notes());
                player_core::decode::ART_OVERRIDES.lock().unwrap().extend(lib.art_overrides());
                *player_core::decode::TAG_CHARSET.lock().unwrap() = lib.get_setting("tag_charset").unwrap_or_default();
                lib.all_settings()
            })
            .unwrap_or_default();

        let saved_music = settings
            .get("music_dir")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or(default_music_dir);

        let engine = Engine::new();
        let pause_noisy = settings.get("pause_on_noisy").is_none_or(|v| v != "0");
        let auto_hide_nav = settings.get("auto_hide_nav").is_none_or(|v| v != "0");

        if let Some(rg_m) = settings.get("rg_mode") {
            engine.send(Cmd::SetReplayGainMode(ReplayGainMode::parse(rg_m)));
        } else if let Some(rg) = settings.get("replay_gain") {
            engine.send(Cmd::SetReplayGain(rg != "0"));
        }
        if let Some(clip) = settings.get("prevent_clipping") {
            engine.send(Cmd::SetPreventClipping(clip != "0"));
        }
        if let Some(pre) = settings.get("preamp_db").and_then(|s| s.parse::<f32>().ok()) {
            engine.send(Cmd::SetPreampDb(pre));
        }
        if let Some(ms) = settings.get("gap_ms").and_then(|s| s.parse::<u32>().ok()) {
            engine.send(Cmd::SetGapMs(ms));
        }
        if let Some(db) = settings.get("untagged_db").and_then(|s| s.parse::<f32>().ok()) {
            engine.send(Cmd::SetUntaggedDb(db));
        }
        engine.send(Cmd::SetOwnResampler(settings.get("own_resampler").is_some_and(|v| v == "1")));
        if let Some(gap) = settings.get("gapless") {
            engine.send(Cmd::SetGapless(gap != "0"));
        }
        if settings.get("skip_silence").is_some_and(|v| v == "1") {
            engine.send(Cmd::SetSkipSilence(true));
        }
        engine.set_balance(settings.get("balance").and_then(|v| v.parse().ok()).unwrap_or(0.0));
        engine.set_mono(settings.get("mono").is_some_and(|v| v == "1"));
        engine.set_offload(settings.get("offload").is_some_and(|v| v == "1"));
        engine.set_surround(settings.get("surround").is_some_and(|v| v == "1"));
        engine.set_stereo(player_core::dsp::Stereo::parse(settings.get("stereo").map_or("", |v| v.as_str())));
        engine.set_eq(player_core::dsp::EqSettings::parse(settings.get("eq").map_or("", |v| v.as_str())));
        engine.set_compress(settings.get("compress").is_some_and(|v| v == "1"));
        engine.set_reverb(player_core::dsp::ReverbPreset::parse(settings.get("reverb").map_or("", |v| v.as_str())));
        player_core::midi::set_soundfont(settings.get("soundfont").filter(|s| !s.is_empty()).map(PathBuf::from));
        engine.set_custom_bands(settings.get("eq_bands").and_then(|v| player_core::dsp::EqBands::parse(v)));
        if let Some((name, text)) = settings.get("peq").and_then(|v| v.split_once('\n')) {
            engine.set_parametric(player_core::dsp::ParametricEq::parse(name, text));
        }
        if let Some(fade) = settings.get("smooth_fade") {
            engine.send(Cmd::SetSmoothFade(fade != "0"));
        }
        let tempo = settings.get("tempo").and_then(|v| v.parse::<f32>().ok()).unwrap_or(1.0);
        let pitch = settings.get("pitch").and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
        if tempo != 1.0 || pitch != 0.0 {
            engine.send(Cmd::SetSpeed { tempo, pitch });
        }
        if let Some(ms) = settings.get("pause_fade_ms").and_then(|s| s.parse::<u32>().ok()) {
            engine.send(Cmd::SetPauseFadeMs(ms));
        }
        if let Some(style) = settings.get("crossfade_style").and_then(|s| s.parse::<u8>().ok()) {
            player_core::engine::CROSSFADE_STYLE.store(style.min(2), Ordering::Relaxed);
        }
        player_core::engine::BEAT_MATCH.store(settings.get("beat_match").is_some_and(|v| v == "1"), Ordering::Relaxed);
        if let Some(xfade) = settings.get("crossfade_ms").and_then(|s| s.parse::<u32>().ok()) {
            engine.send(Cmd::SetCrossfadeMs(xfade));
        }
        if let Some(rep) = settings.get("repeat") {
            let r = match rep.as_str() {
                "all" => Repeat::All,
                "one" => Repeat::One,
                _ => Repeat::Off,
            };
            engine.send(Cmd::SetRepeat(r));
        }

        let ctx = Arc::new(Self {
            engine,
            db_path,
            music_dir: Mutex::new(saved_music),
            lastfm_dir,
            scanning: AtomicBool::new(false),
            scan_wanted: std::sync::atomic::AtomicU8::new(0),
            scan_msg: Mutex::new(String::from("Ready")),
            converting: AtomicBool::new(false),
            convert_permille: AtomicU32::new(0),
            convert_msg: Mutex::new(String::new()),
            pause_on_noisy: AtomicBool::new(pause_noisy),
            auto_hide_nav: AtomicBool::new(auto_hide_nav),
            sys_top_px: AtomicU32::new(0),
            sys_bottom_px: AtomicU32::new(0),
            initial_settings: Mutex::new(settings),
            db_rev: AtomicU64::new(1),
            ui_can_back: AtomicBool::new(false),
            back_pending: AtomicBool::new(false),
            trim_pending: AtomicBool::new(false),
            ui_ctx: Mutex::new(None),
            sleep_at: Mutex::new(None),
            sleep_gen: AtomicU64::new(0),
            on_play_hook: Mutex::new(None),
            screen_on_hook: Mutex::new(None),
            delete_hook: Mutex::new(None),
            file_hook: Mutex::new(None),
            platform_hook: Mutex::new(None),
            system_night: std::sync::atomic::AtomicI8::new(-1),
            art_epoch: AtomicU64::new(0),
            car_profile_active: AtomicBool::new(false),
            output_desc: Mutex::new(String::new()),
            room: Mutex::new(None),
            room_for: Mutex::new(String::new()),
            plugin_dir: data_dir.join("plugins"),
            last_rating: Mutex::new(None),
            notice: Mutex::new(None),
            share: Mutex::new(None),
            share_status: Mutex::new(String::new()),
        });

        let saver_ctx = Arc::clone(&ctx);
        std::thread::Builder::new().name("session-save".into()).spawn(move || saver_ctx.save_session_loop()).ok();
        ctx.lastfm_flush(); // anything left over from last time

        // Restore last session & trigger incremental scan asynchronously off the startup UI thread!
        let startup_ctx = Arc::clone(&ctx);
        std::thread::Builder::new()
            .name("startup-init".into())
            .spawn(move || {
                startup_ctx.restore_session();
                startup_ctx.apply_share();
                // Let the first UI frames render smoothly before starting background FUSE folder diffing.
                std::thread::sleep(Duration::from_millis(900));
                startup_ctx.trigger_scan();
            })
            .ok();

        ctx
    }

    /// Saves the queue, track and position whenever they change and every 30 s while playing, from the core rather
    /// than the UI, so a session played only through Android Auto or the notification resumes too.
    fn save_session_loop(&self) {
        const SAVE_EVERY: Duration = Duration::from_secs(30);
        let queue_file = self.queue_file();
        let (mut seq, mut queue_seq, mut path, mut state) = (0, u64::MAX, String::new(), State::Stopped);
        let mut queue_ended = self.engine.status().queue_ended;
        let mut saved_at = Instant::now();
        // kept open: SQLite tidies up the whole journal each time the last connection closes
        let mut kept: Option<Library> = None;
        loop {
            let st = self.engine.wait(seq, SAVE_EVERY);
            seq = st.seq;
            if st.queue_ended != queue_ended {
                queue_ended = st.queue_ended;
                // what to do when the queue runs out: stop (default), keep going with a shuffle, or an endless mix
                let next = self.open_lib().ok().and_then(|l| l.get_setting("queue_end"));
                match next.as_deref() {
                    Some(id @ ("shuffle" | "shuffle_albums")) => {
                        let _ = self.play_item(id);
                    }
                    Some("mix") if !path.is_empty() => {
                        if !self.play_item(&format!("mixnext{SEP}{path}")).unwrap_or(false) {
                            let _ = self.play_item("shuffle");
                        }
                    }
                    _ => {}
                }
            }
            let due = st.path != path || st.state != state || (st.state == State::Playing && saved_at.elapsed() >= SAVE_EVERY);
            if st.state != state {
                self.repaint(); // e.g. keep-screen-on "while playing" follows a pause from the notification
            }
            if st.path.is_empty() || !due {
                continue;
            }
            let new_track = st.path != path;
            let state_changed = st.state != state;
            (path, state, saved_at) = (st.path.clone(), st.state, Instant::now());
            if kept.is_none() {
                kept = self.open_lib().ok();
            }
            let Some(lib) = &kept else { continue };
            if new_track || state_changed {
                self.ha_sync(lib, &st, new_track);
            }
            if new_track && !self.car_profile_active.load(Ordering::Relaxed) {
                self.apply_eq_for(lib, &st.path);
            }
            // saved start and end markers: begin past the intro, hand the outro point to the engine
            if new_track {
                let (start, end) = lib.markers(&st.path);
                if start > 0 && st.pos_ms < 3_000 {
                    self.engine.send(Cmd::Seek(start));
                }
                if start > 0 || end > 0 {
                    self.engine.send(Cmd::SetMarks { path: st.path.clone(), start, end });
                }
            }
            // per-track resume for long tracks: pick up where it was left, forget it once (nearly) finished.
            // shortcut: saved every 30 s while playing, so a skip away loses up to 30 s; save on skip if that matters
            const LONG_MS: u64 = 20 * 60_000;
            if st.dur_ms >= LONG_MS && lib.get_setting("resume_long").as_deref() != Some("0") {
                if new_track {
                    if let Some(at) = lib.resume_pos(&st.path).filter(|&at| at > 5_000 && st.pos_ms < 3_000) {
                        self.engine.send(Cmd::Seek(at));
                    }
                } else if st.pos_ms + 30_000 >= st.dur_ms {
                    let _ = lib.set_resume_pos(&st.path, None);
                } else if st.pos_ms > 5_000 {
                    let _ = lib.set_resume_pos(&st.path, Some(st.pos_ms));
                }
            }
            if lib.get_setting("resume_session").as_deref() == Some("0") {
                continue;
            }
            if st.queue_seq != queue_seq {
                let q: Vec<String> = self.engine.queue().iter().map(|p| p.to_string_lossy().into_owned()).collect();
                if std::fs::write(&queue_file, q.join("\n")).is_ok() {
                    queue_seq = st.queue_seq;
                }
            }
            let _ = lib.set_settings(&[("last_track_path", &st.path), ("last_pos_ms", &st.pos_ms.to_string())]);
        }
    }

    /// Pauses playback after `d` (None cancels). Replaces any running timer.
    pub fn set_sleep_timer(self: &Arc<Self>, d: Option<Duration>) {
        let generation = self.sleep_gen.fetch_add(1, Ordering::SeqCst) + 1;
        *self.sleep_at.lock().unwrap() = d.map(|d| Instant::now() + d);
        if let Some(d) = d {
            let me = Arc::clone(self);
            std::thread::Builder::new()
                .name("sleep-timer".into())
                .spawn(move || {
                    std::thread::sleep(d);
                    if me.sleep_gen.load(Ordering::SeqCst) == generation {
                        *me.sleep_at.lock().unwrap() = None;
                        me.engine.send(Cmd::Pause);
                    }
                })
                .ok();
        }
    }

    pub fn sleep_remaining(&self) -> Option<Duration> {
        self.sleep_at.lock().unwrap().map(|t| t.saturating_duration_since(Instant::now()))
    }

    fn queue_file(&self) -> PathBuf {
        self.db_path.with_file_name("session_queue.txt")
    }

    /// Loads the saved queue, track and position, paused, unless resuming is off or nothing was saved.
    /// The engine ignores it if something is already queued.
    fn restore_session(&self) -> bool {
        let Ok(lib) = self.open_lib() else { return false };
        if lib.get_setting("resume_session").as_deref() == Some("0") {
            return false;
        }
        let Some(last) = lib.get_setting("last_track_path").filter(|p| Path::new(p).is_file()) else { return false };
        let pos_ms = lib.get_setting("last_pos_ms").and_then(|s| s.parse().ok()).unwrap_or(0);
        let saved: Vec<PathBuf> = std::fs::read_to_string(self.queue_file())
            .map(|s| s.lines().map(PathBuf::from).collect())
            .unwrap_or_default();
        let paths = match saved.iter().position(|p| p.to_string_lossy() == last) {
            Some(i) => (saved, i),
            None => {
                let all: Vec<PathBuf> = lib.tracks("all").unwrap_or_default().into_iter().map(|t| PathBuf::from(t.0)).collect();
                match all.iter().position(|p| p.to_string_lossy() == last) {
                    Some(i) => (all, i),
                    None => (vec![PathBuf::from(&last)], 0),
                }
            }
        };
        self.engine.send(Cmd::RestoreSession { paths: paths.0, index: paths.1, pos_ms });
        true
    }

    /// A consistent snapshot of the library to hand to the platform's "save as" (or keep, on the desktop).
    pub fn backup_snapshot(&self) -> Result<PathBuf, String> {
        let out = self.db_path.with_file_name("snowbeat-backup.sqlite");
        self.open_lib()?.backup_to(&out)?;
        Ok(out)
    }

    /// Checks a backup and stages it; it replaces the library the next time the app starts.
    pub fn stage_restore(&self, file: &Path) -> Result<(), String> {
        Library::check_backup(file)?;
        std::fs::copy(file, self.db_path.with_file_name("restore-pending.sqlite")).map(|_| ()).map_err(|e| e.to_string())
    }

    pub fn set_file_hook(&self, hook: Arc<dyn Fn(&str) + Send + Sync>) {
        *self.file_hook.lock().unwrap() = Some(hook);
    }

    /// Shows `text` as a toast (from any thread).
    pub fn notify(&self, text: impl Into<String>) {
        *self.notice.lock().unwrap() = Some(text.into());
        self.repaint();
    }

    /// Asks the UI to redraw, from any thread. The context is cloned out first: holding `ui_ctx` while egui takes
    /// its own lock deadlocked against the UI thread, which takes `ui_ctx` during a frame.
    fn repaint(&self) {
        let c = self.ui_ctx.lock().unwrap().clone();
        if let Some(c) = c {
            c.request_repaint();
        }
    }

    pub fn has_file_picker(&self) -> bool {
        self.file_hook.lock().unwrap().is_some()
    }

    /// Imports Last.fm CSVs the platform's picker copied into `dir` (Android), then refreshes.
    pub fn import_lastfm_from(&self, dir: &Path) {
        let msg = match Library::open(&self.db_path).and_then(|mut l| l.import_lastfm_dir(dir)) {
            Ok((loved, top, seas, scr)) => format!("Imported {loved} liked, {top} plays, {seas} seasonal, {scr} scrobbles"),
            Err(e) => format!("Import failed: {e}"),
        };
        let _ = std::fs::remove_dir_all(dir);
        self.bump_rev();
        self.notify(msg);
    }

    /// Android's own (MediaStore) playlists, one per line as `name\tpath\tpath…`, saved as M3U files in
    /// Music/Playlists; ones that already exist there are left alone.
    pub fn import_system_playlists(&self, lists: &str) {
        let root = self.music_dir.lock().unwrap().clone();
        let (mut made, mut skipped) = (0, 0);
        let res = Library::open(&self.db_path).map(|lib| {
            for line in lists.lines() {
                let mut f = line.split('\t');
                let name = f.next().unwrap_or("").trim();
                let paths: Vec<PathBuf> = f.filter(|p| !p.is_empty()).map(PathBuf::from).collect();
                if name.is_empty() || paths.is_empty() {
                    continue;
                }
                match lib.create_playlist(&root, name, &paths) {
                    Ok(_) => made += 1,
                    Err(_) => skipped += 1,
                }
            }
        });
        let msg = match res {
            Err(e) => format!("Import failed: {e}"),
            Ok(()) if made + skipped == 0 => "Android has no playlists with songs in them".to_string(),
            Ok(()) => format!("Imported {made} playlists{}", if skipped > 0 { format!(" ({skipped} already here)") } else { String::new() }),
        };
        self.bump_rev();
        self.notify(msg);
    }

    /// "backup", "restore" or "lastfm": the platform's picker; on the desktop a fixed file next to the library.
    pub fn backup_or_restore(&self, mode: &str) {
        if let Some(h) = self.file_hook.lock().unwrap().clone() {
            return h(mode);
        }
        let file = self.db_path.with_file_name("snowbeat-backup.sqlite");
        self.notify(match mode {
            "backup" => match self.backup_snapshot() {
                Ok(p) => format!("Backed up to {}", p.display()),
                Err(e) => format!("Backup failed: {e}"),
            },
            _ => match self.stage_restore(&file) {
                Ok(()) => "Backup loaded: restart Snowbeat to finish restoring".into(),
                Err(e) => format!("Could not restore {}: {e}", file.display()),
            },
        });
    }

    pub fn set_platform_hook(&self, hook: Arc<dyn Fn(&'static str, String) -> bool + Send + Sync>) {
        *self.platform_hook.lock().unwrap() = Some(hook);
    }

    /// Runs `method` on the platform's activity; false when there is none (desktop, or its window is gone) or the call failed.
    pub fn platform_call(&self, method: &'static str, arg: String) -> bool {
        let h = self.platform_hook.lock().unwrap().clone();
        h.is_some_and(|h| h(method, arg))
    }

    /// A cover picked by hand for every song in `folder` (`None` = back to their own); the UI reloads its cover.
    pub fn set_cover(&self, folder: &Path, image: Option<&Path>) {
        let msg = match self.open_lib().and_then(|l| l.set_art_override(folder, image)) {
            Ok(()) if image.is_some() => "Cover set".to_string(),
            Ok(()) => "Back to the songs' own cover".to_string(),
            Err(e) => format!("Couldn't set the cover: {e}"),
        };
        self.art_epoch.fetch_add(1, Ordering::Relaxed);
        self.bump_rev();
        self.notify(msg);
    }

    /// Switches to the song's (or folder's) EQ preset, or back to your own EQ when it has none.
    fn apply_eq_for(&self, lib: &Library, path: &str) {
        let want = lib.eq_settings_for(path);
        if self.engine.eq() != want {
            self.engine.set_eq(want);
        }
    }

    /// The sound moved to another output ("bt", "wired", "speaker", then optionally "|" and a description for the
    /// format line): re-picks the EQ if that output has a preset.
    pub fn set_output(&self, kind_desc: &str) {
        let (kind, desc) = kind_desc.split_once('|').unwrap_or((kind_desc, ""));
        let before = self.peq_key();
        *self.output_desc.lock().unwrap() = desc.to_string();
        self.bump_rev();
        *player_core::library::OUTPUT.lock().unwrap() = kind.to_string();
        // only on a real device change: rebuilding the filters resets their state, and codec reports repeat
        if self.peq_key() != before
            && let Ok(lib) = self.open_lib()
        {
            let v = lib.get_setting(&self.peq_key()).or_else(|| lib.get_setting("peq")).unwrap_or_default();
            self.engine.set_parametric(v.split_once('\n').and_then(|(n, t)| player_core::dsp::ParametricEq::parse(n, t)));
        }
        let path = self.engine.status().path;
        if !path.is_empty() && !self.car_profile_active.load(Ordering::Relaxed)
            && let Ok(lib) = self.open_lib()
        {
            self.apply_eq_for(&lib, &path);
        }
    }

    /// Android's car mode (Android Auto) came on or off: the car profile, if enabled, swaps in the road EQ, compression
    /// and driving mode, and puts the usual sound back after.
    pub fn set_car_mode(&self, on: bool) {
        let Ok(lib) = self.open_lib() else { return };
        let active = on && lib.get_setting("car_profile").as_deref() == Some("1");
        self.car_profile_active.store(active, Ordering::Relaxed);
        player_core::library::IN_CAR.store(active, Ordering::Relaxed);
        let setting = |k: &str| lib.get_setting(k).unwrap_or_default();
        if active {
            self.engine.set_eq(player_core::dsp::ROAD_EQ);
            self.engine.set_compress(true);
        } else {
            self.engine.set_eq(lib.eq_settings_for(&self.engine.status().path));
            self.engine.set_compress(setting("compress") == "1");
        }
        self.repaint();
    }

    /// An AutoEQ / Equalizer APO `ParametricEQ.txt` as headphone correction (saved for next time).
    /// A skin pack picked by the user: its colours over the theme, kept for next time.
    pub fn load_skin(&self, file_name: &str, text: &str) {
        let n = theme::set_skin(text);
        if n == 0 {
            theme::set_skin("");
            return self.notify(format!("{file_name} has no skin colours (lines like  primary = #a0d8ff)"));
        }
        if let Ok(lib) = self.open_lib() {
            let _ = lib.set_setting("skin", text);
        }
        let name = theme::SKIN.read().unwrap().0.clone();
        self.notify(format!("Skin {}: {n} colours", if name.is_empty() { file_name } else { &name }));
        self.repaint();
    }

    /// The output device in use, by name ("Corolla", "Space A40", "Phone speaker"); empty if not known.
    pub fn output_name(&self) -> String {
        self.output_desc.lock().unwrap().split(" · ").next().unwrap_or_default().to_string()
    }

    /// The setting holding this device's correction ("peq:bt:Corolla"), or "peq" (every device) when not known.
    pub fn peq_key(&self) -> String {
        let kind = player_core::library::OUTPUT.lock().unwrap().clone();
        if kind.is_empty() { "peq".into() } else { format!("peq:{kind}:{}", self.output_name()) }
    }

    /// A recording of [`player_core::roomeq::sweep`] from the mic: fits a correction for the output in use, uses it,
    /// and writes it (Equalizer APO filters) and the measurement (for REW) next to the music.
    /// Before measuring: which output this is for. False (with a notice) when it isn't known yet: a correction saved
    /// then would apply to every device.
    pub fn room_start(&self) -> bool {
        let key = self.peq_key();
        if key == "peq" {
            self.notify("Play a song for a moment first, so Snowbeat knows which speaker it's measuring");
            return false;
        }
        *self.room_for.lock().unwrap() = key;
        true
    }

    pub fn room_measured(&self, rec: &[f32], rate: u32) {
        use player_core::roomeq;
        let started = std::mem::take(&mut *self.room_for.lock().unwrap());
        if started != self.peq_key() {
            return self.notify("The speaker changed during the measurement (Bluetooth connected or dropped): measure again");
        }
        let resp = match roomeq::response(rec, rate) {
            Ok(r) => r,
            Err(e) => return self.notify(e),
        };
        let dev = self.output_name();
        let name = format!("{} measured", if dev.is_empty() { "Room" } else { &dev });
        let p = roomeq::fit(&resp, &name);
        let text = roomeq::to_apo(&p);
        let file = name.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "-");
        let dir = self.music_dir.lock().unwrap().clone();
        let saved = std::fs::write(dir.join(format!("{file} ParametricEQ.txt")), &text)
            .and_then(|_| std::fs::write(dir.join(format!("{file} measurement.txt")), roomeq::to_rew(&resp)));
        self.load_parametric(&format!("{name}.txt"), &text);
        *self.room.lock().unwrap() = Some((started, resp, p));
        if let Err(e) = saved {
            self.notify(format!("{name} is in use, but the files couldn't be saved ({e})"));
        }
    }

    /// A plug-in the user picked, already copied into [`Self::plugin_dir`]: loads it and rescans for its formats.
    pub fn add_plugin(self: &Arc<Self>, file: &Path) {
        match player_core::plugin::load(file) {
            Ok((name, exts)) => {
                self.notify(format!("Plug-in {name}: plays {}", exts.iter().map(|e| format!(".{e}")).collect::<Vec<_>>().join(" ")));
                self.trigger_scan();
            }
            Err(e) => {
                let _ = std::fs::remove_file(file);
                self.notify(format!("Not added: {e}"));
            }
        }
        self.bump_rev();
    }

    /// Deletes a plug-in; it stays loaded until the app restarts.
    pub fn remove_plugin(&self, file: &Path) {
        let _ = std::fs::remove_file(file);
        self.notify("Plug-in removed: it's gone after Snowbeat restarts");
    }

    /// Turns the correction off for the output in use (other devices keep theirs).
    pub fn clear_parametric(&self) {
        if let Ok(lib) = self.open_lib() {
            let _ = lib.set_setting(&self.peq_key(), "");
        }
        self.engine.set_parametric(None);
    }

    /// An AutoEQ (headphones) or REW (room/car measurement) Equalizer APO file, kept for the output in use.
    pub fn load_parametric(&self, file_name: &str, text: &str) {
        let name = file_name.trim_end_matches(".txt").trim_end_matches("ParametricEQ").trim_end_matches([' ', '-', '_']);
        let name = if name.is_empty() { "Sound correction" } else { name };
        match player_core::dsp::ParametricEq::parse(name, text) {
            Some(p) => {
                let msg = format!("{name}: {} filters, preamp {:+.1} dB", p.filters.len(), p.preamp);
                if let Ok(lib) = self.open_lib() {
                    let _ = lib.set_setting(&self.peq_key(), &format!("{name}\n{text}"));
                }
                self.engine.set_parametric(Some(p));
                self.notify(msg);
            }
            None => self.notify(format!("{file_name} has no parametric EQ filters (use AutoEQ's ParametricEQ.txt or REW's Equalizer APO export)")),
        }
    }

    /// The platform's dark mode (Android), for the follow-day/night theme.
    pub fn set_system_night(&self, night: bool) {
        self.system_night.store(if night { 1 } else { 0 }, Ordering::Relaxed);
        self.repaint();
    }

    pub fn set_delete_hook(&self, hook: Arc<dyn Fn(Vec<String>) + Send + Sync>) {
        *self.delete_hook.lock().unwrap() = Some(hook);
    }

    /// Whether deleting goes through the platform's own confirmation (so the app needn't ask first).
    pub fn delete_confirmed_by_platform(&self) -> bool {
        self.delete_hook.lock().unwrap().is_some()
    }

    /// Deletes music files: through the platform when it has a hook, else from disk. Then rescans.
    pub fn delete_files(self: &Arc<Self>, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        if let Some(h) = self.delete_hook.lock().unwrap().clone() {
            return h(paths); // the result comes back through `files_deleted`
        }
        let gone: Vec<String> = paths.into_iter().filter(|p| std::fs::remove_file(p).is_ok()).collect();
        self.files_deleted(gone.len());
    }

    /// Writes tag changes into files, in the background: directly where the app may write, otherwise the new files
    /// are staged in the app's cache and Android asks the user to allow the change (the result comes back through
    /// [`Self::files_written`]).
    pub fn write_tags(self: &Arc<Self>, jobs: Vec<(PathBuf, player_core::tagwrite::TagEdit)>) {
        // one batch at a time: each stages its files as 0.bin, 1.bin… in the same folder, so a second batch would
        // overwrite the first's and Android would copy one song's bytes into another (cleared in files_written)
        if TAG_WRITE_BUSY.swap(true, Ordering::AcqRel) {
            self.notify("Still saving tags; try again when that's done");
            return;
        }
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new().name("tag-write".into()).spawn(move || {
            let stage = me.db_path.with_file_name("tagwrite");
            let batch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
            let (mut direct, mut staged, mut staged_bytes, mut failed) = (0, Vec::new(), 0, Vec::new());
            let mut jobs = jobs.into_iter();
            while staged_bytes < STAGE_MOST.0 && staged.len() < STAGE_MOST.1 {
                let Some((path, edit)) = jobs.next() else { break };
                let bytes = match player_core::tagwrite::rewrite(&path, &edit) {
                    Ok(b) => b,
                    Err(e) => {
                        failed.push(format!("{}: {e}", path.file_name().unwrap_or_default().to_string_lossy()));
                        continue;
                    }
                };
                // written beside it and renamed over it, so a crash mid-write can't leave half a song
                let tmp = path.with_extension("tagwrite.tmp");
                if std::fs::write(&tmp, &bytes).is_ok() {
                    if std::fs::rename(&tmp, &path).is_ok() {
                        direct += 1;
                        continue;
                    }
                }
                let _ = std::fs::remove_file(&tmp); // half of one too, when the disk is full
                let _ = std::fs::create_dir_all(&stage);
                // a name of its own: an earlier batch's unfinished copies may still be here (see `unfinished_tag_writes`)
                let tmp = stage.join(format!("{batch}-{}.bin", staged.len()));
                match std::fs::write(&tmp, &bytes).and_then(|()| std::fs::write(tmp.with_extension("path"), path.to_string_lossy().as_bytes())) {
                    Ok(()) => {
                        staged_bytes += bytes.len();
                        staged.push(format!("{}\t{}", path.display(), tmp.display()));
                    }
                    Err(e) => failed.push(e.to_string()),
                }
            }
            *TAG_WRITE_REST.lock().unwrap() = jobs.collect();
            if !failed.is_empty() {
                me.notify(format!("Couldn't write tags: {}", failed.join("; ")));
            }
            if !staged.is_empty() && me.platform_call("writeFiles", staged.join("\n")) {
                if direct > 0 {
                    me.trigger_scan();
                }
                return; // the rest arrive through files_written
            }
            me.files_written(direct);
        });
        if spawned.is_err() {
            TAG_WRITE_BUSY.store(false, Ordering::Release);
        }
    }

    /// Writes star ratings into the files whose tags don't have them yet (FLAC and MP3), as one batch.
    pub fn write_ratings(self: &Arc<Self>) {
        let me = Arc::clone(self);
        let _ = std::thread::Builder::new().name("rating-write".into()).spawn(move || {
            let rated = me.open_lib().map(|l| l.rated_songs()).unwrap_or_default();
            let jobs: Vec<_> = rated
                .into_iter()
                .map(|(p, stars)| (PathBuf::from(p), stars))
                .filter(|(p, stars)| {
                    player_core::tagwrite::can_write(p) && player_core::decode::Decoder::open(p).is_ok_and(|d| d.tags.rating != *stars)
                })
                .map(|(p, stars)| (p, player_core::tagwrite::TagEdit { rating: Some(stars), ..Default::default() }))
                .collect();
            if jobs.is_empty() {
                me.notify("The files already have their ratings");
            } else {
                me.write_tags(jobs);
            }
        });
    }

    /// Songs whose new contents were being copied in (`.busy`, see MainActivity) when it failed or the app was
    /// killed, as "path\tstaged". Only a song that is the start of its staged copy was cut short: one that is whole,
    /// or was replaced since, is left alone and its copy dropped.
    fn unfinished_tag_writes(&self) -> Vec<String> {
        let mut left = Vec::new();
        for busy in std::fs::read_dir(self.db_path.with_file_name("tagwrite")).into_iter().flatten().flatten().map(|f| f.path()) {
            if busy.extension().is_none_or(|e| e != "busy") {
                continue;
            }
            let Ok(song) = std::fs::read_to_string(busy.with_extension("path")) else { continue };
            // can't be read now (its card is out, say): asked again next time
            let (Ok(now), Ok(whole)) = (std::fs::read(&song), std::fs::read(&busy)) else { continue };
            if now.len() < whole.len() && whole.starts_with(&now) {
                left.push(format!("{song}\t{}", busy.display()));
            } else {
                let _ = std::fs::remove_file(&busy);
                let _ = std::fs::remove_file(busy.with_extension("path"));
            }
        }
        left
    }

    /// Finishes tag saves that were cut off partway, so no song stays cut short. Android asks again first. Called
    /// when the app's window opens.
    pub fn finish_tag_writes(self: &Arc<Self>) {
        if TAG_WRITE_BUSY.swap(true, Ordering::AcqRel) {
            return;
        }
        let left = self.unfinished_tag_writes();
        if !left.is_empty() {
            self.notify("Finishing a tag save that was interrupted");
        }
        if left.is_empty() || !self.platform_call("writeFiles", left.join("\n")) {
            TAG_WRITE_BUSY.store(false, Ordering::Release);
        }
    }

    /// `n` files got their new tags (0: refused or failed).
    pub fn files_written(self: &Arc<Self>, n: usize) {
        // a copy Android began putting into its song and didn't finish stays: that song may be cut short
        for f in std::fs::read_dir(self.db_path.with_file_name("tagwrite")).into_iter().flatten().flatten().map(|f| f.path()) {
            if !f.with_extension("busy").exists() {
                let _ = std::fs::remove_file(f);
            }
        }
        TAG_WRITE_BUSY.store(false, Ordering::Release);
        self.notify(match n {
            0 => "No tags were saved".to_string(),
            1 => "Saved the tags".to_string(),
            n => format!("Saved tags in {n} files"),
        });
        // refused: the rest isn't asked for either
        let rest = std::mem::take(&mut *TAG_WRITE_REST.lock().unwrap());
        if n > 0 && !rest.is_empty() {
            self.write_tags(rest);
        } else if n > 0 {
            self.trigger_scan();
        }
    }

    /// The platform deleted `n` files (0: refused or failed).
    pub fn files_deleted(self: &Arc<Self>, n: usize) {
        self.notify(match n {
            0 => "Nothing was deleted".to_string(),
            1 => "Deleted 1 file".to_string(),
            n => format!("Deleted {n} files"),
        });
        if n > 0 {
            self.trigger_scan();
        }
    }

    pub fn set_screen_on_hook(&self, hook: Arc<dyn Fn(bool) + Send + Sync>) {
        *self.screen_on_hook.lock().unwrap() = Some(hook);
    }

    pub fn set_on_play_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.on_play_hook.lock().unwrap() = Some(hook);
    }

    pub fn notify_user_play(&self) {
        if let Some(h) = self.on_play_hook.lock().unwrap().clone() {
            h();
        }
    }

    pub fn open_lib(&self) -> Result<Library, String> {
        Library::open(&self.db_path)
    }

    /// Starts, restarts or stops the network share to match the settings.
    pub fn apply_share(&self) {
        let lib = self.open_lib().ok();
        let get = |k: &str| lib.as_ref().and_then(|l| l.get_setting(k)).unwrap_or_default();
        let mut slot = self.share.lock().unwrap();
        *slot = None;
        if get("share_on") != "1" {
            self.share_status.lock().unwrap().clear();
            self.platform_call("multicastLock", "0".into());
            return;
        }
        let cfg = player_core::share::Config {
            root: self.music_dir.lock().unwrap().clone(),
            port: get("share_port").trim().parse().unwrap_or(8200),
            write: get("share_write") == "1",
            password: get("share_pass"),
            name: "Snowbeat".into(),
        };
        // the old server lets go of the port a moment after it's dropped
        let mut res = player_core::share::start(cfg.clone());
        for _ in 0..10 {
            if res.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            res = player_core::share::start(cfg.clone());
        }
        *self.share_status.lock().unwrap() = match res {
            Ok(sh) => {
                let ip = player_core::share::lan_ip().map_or("this device's address".into(), |ip| ip.to_string());
                let url = format!("http://{ip}:{}/", sh.port());
                *slot = Some(sh);
                self.platform_call("multicastLock", "1".into());
                url
            }
            Err(e) => format!("Couldn't start: {e}"),
        };
    }

    /// A running share needs the platform's multicast lock; a new window takes it when the share began without one.
    pub fn hold_share_lock(&self) {
        if self.share.lock().unwrap().is_some() {
            self.platform_call("multicastLock", "1".into());
        }
    }

    pub fn bump_rev(&self) {
        self.db_rev.fetch_add(1, Ordering::Relaxed);
        self.engine.nudge(); // the notification shows likes
    }

    pub fn trigger_scan(self: &Arc<Self>) {
        self.run_scan_job(false);
    }

    pub fn trigger_rebuild(self: &Arc<Self>) {
        self.run_scan_job(true);
    }

    /// SHA-256s the same-size copies in Duplicates in the background, then refreshes the list.
    fn hash_duplicates_job(self: &Arc<Self>) {
        let me = Arc::clone(self);
        let _ = std::thread::Builder::new().name("dup-hash".into()).spawn(move || {
            if let Ok(lib) = Library::open(&me.db_path)
                && lib.hash_duplicates() > 0
            {
                me.bump_rev();
                me.repaint();
            }
        });
    }

    fn run_scan_job(self: &Arc<Self>, full_rebuild: bool) {
        self.scan_wanted.fetch_max(1 + u8::from(full_rebuild), Ordering::SeqCst);
        self.start_wanted_scan();
    }

    /// Runs the scan that was asked for, unless one is running: that one calls this when it's done, so files that
    /// came in meanwhile aren't missed.
    fn start_wanted_scan(self: &Arc<Self>) {
        if self.scan_wanted.load(Ordering::SeqCst) == 0 || self.scanning.swap(true, Ordering::SeqCst) {
            return;
        }
        let full_rebuild = self.scan_wanted.swap(0, Ordering::SeqCst) == 2;
        let me = Arc::clone(self);
        std::thread::Builder::new()
            .name("lib-scan".into())
            .spawn(move || {
                let dir = me.music_dir.lock().unwrap().clone();
                *me.scan_msg.lock().unwrap() = if full_rebuild {
                    format!("Rebuilding tags in {}...", dir.display())
                } else {
                    format!("Scanning {}...", dir.display())
                };
                let res = Library::open(&me.db_path).and_then(|mut lib| {
                    let changed = if full_rebuild { lib.force_rebuild(&dir)? } else { lib.update(&dir)? };
                    let total = lib.count().unwrap_or(0);
                    Ok((changed, total))
                });
                match res {
                    Ok((changed, total)) => {
                        *me.scan_msg.lock().unwrap() = if changed == 0 {
                            format!("{total} tracks")
                        } else {
                            format!("{total} tracks ({changed} updated)")
                        };
                    }
                    Err(e) => {
                        *me.scan_msg.lock().unwrap() = format!("Scan error: {e}");
                    }
                }
                me.scanning.store(false, Ordering::SeqCst);
                me.bump_rev();
                me.start_wanted_scan();
            })
            .ok();
    }

    /// Measures the loudness of every song without ReplayGain tags, in the background (once per song).
    pub fn trigger_loudness_scan(self: &Arc<Self>) {
        if self.scanning.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::clone(self);
        let _ = std::thread::Builder::new().name("loudness".into()).spawn(move || {
            let mut done = 0;
            if let Ok(lib) = Library::open(&me.db_path) {
                let todo = lib.loudness_todo();
                for (i, p) in todo.iter().enumerate() {
                    *me.scan_msg.lock().unwrap() = format!("Measuring loudness {}/{}", i + 1, todo.len());
                    me.repaint();
                    let g = player_core::loudness::gain_if_untagged(Path::new(p));
                    done += usize::from(g.is_some());
                    let _ = lib.save_scanned_gain(p, g);
                }
            }
            *me.scan_msg.lock().unwrap() = format!("Loudness measured for {done} songs without ReplayGain tags");
            me.scanning.store(false, Ordering::SeqCst);
            me.start_wanted_scan();
            me.notify(format!("Loudness scan done: {done} songs measured"));
        });
    }

    pub fn trigger_convert(self: &Arc<Self>, src: PathBuf, fmt: EncodeFormat) {
        if self.converting.swap(true, Ordering::SeqCst) {
            return;
        }
        self.convert_permille.store(10, Ordering::Relaxed);
        let me = Arc::clone(self);
        std::thread::Builder::new()
            .name("audio-encode".into())
            .spawn(move || {
                let out_dir = me.music_dir.lock().unwrap().join("Converted");
                let dst = output_path_for(&src, &out_dir, fmt);
                let dst_name = dst
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| dst.to_string_lossy().into_owned());
                *me.convert_msg.lock().unwrap() = format!("Encoding {dst_name}...");
                let prog_ref = &me.convert_permille;
                let res = transcode_file(
                    &src,
                    &dst,
                    fmt,
                    Some(&|f| {
                        prog_ref.store((f.clamp(0.0, 1.0) * 1000.0) as u32, Ordering::Relaxed);
                    }),
                );
                match res {
                    Ok(missing) => {
                        *me.convert_msg.lock().unwrap() = match missing {
                            0 => format!("Saved Converted/{dst_name}"),
                            s => format!("Saved Converted/{dst_name}, but the song's file is damaged: its last {}:{:02} couldn't be read", s / 60, s % 60),
                        };
                        let root = me.music_dir.lock().unwrap().clone();
                        if let Ok(mut lib) = Library::open(&me.db_path) {
                            let _ = lib.update(&root);
                        }
                        me.bump_rev();
                    }
                    Err(e) => {
                        *me.convert_msg.lock().unwrap() = format!("Encode failed: {e}");
                    }
                }
                me.convert_permille.store(1000, Ordering::Relaxed);
                me.converting.store(false, Ordering::SeqCst);
            })
            .ok();
    }

    /// Android `onTrimMemory`: free the UI's image caches on its next frame.
    pub fn trim_memory(&self) {
        self.trim_pending.store(true, Ordering::Relaxed);
        self.repaint();
    }

    /// Android Back: true if the UI steps back itself, false if the app should go to the background.
    pub fn request_back(&self) -> bool {
        if !self.ui_can_back.load(Ordering::Relaxed) {
            return false;
        }
        self.back_pending.store(true, Ordering::Relaxed);
        self.repaint();
        true
    }

    pub fn play_item(&self, id: &str) -> Result<bool, String> {
        if id == "resume" {
            // Play with nothing loaded (a car or Bluetooth button right after a cold start): the saved session first
            if self.engine.status().queue_len == 0 && !self.restore_session() {
                return self.play_item("shuffle");
            }
            self.notify_user_play();
            self.engine.send(Cmd::Play);
            return Ok(true);
        }
        self.flush_outcomes();
        let lib = self.open_lib()?;
        let Some(mut p) = lib.play(id)? else {
            return Ok(false);
        };
        if p.shuffle {
            player_core::shuffle(&mut p.paths);
            p.index = 0;
        }
        self.notify_user_play();
        self.engine.send(Cmd::QueueMode {
            paths: p.paths,
            index: p.index,
            album: p.album,
        });
        // a bookmark plays from its spot
        if let Some((_, pos)) = id.strip_prefix("bm\u{1f}").and_then(|n| n.parse().ok()).and_then(|n| lib.bookmark(n)) {
            self.engine.send(Cmd::Seek(pos));
        }
        Ok(true)
    }

    pub fn shuffle_node(&self, node: &str) -> Result<bool, String> {
        self.flush_outcomes();
        let lib = self.open_lib()?;
        let mut paths: Vec<PathBuf> = lib.tracks(node)?.into_iter().map(|t| PathBuf::from(t.0)).collect();
        if paths.is_empty() {
            return Ok(false);
        }
        player_core::shuffle(&mut paths);
        self.notify_user_play();
        self.engine.send(Cmd::QueueMode { paths, index: 0, album: false });
        Ok(true)
    }

    /// What to say after a 👍/👎 from the car: "Liked", "Resting for a month", …
    pub fn rating_phrase(v: i32, stats: &TrackStats, now: i64) -> String {
        if v > 0 {
            return "Liked".into();
        }
        if stats.review {
            return "Hidden until you review it".into();
        }
        match (stats.cooldown_until - now) / 86_400 {
            ..1 => "Skipped".into(),
            d @ 1..=20 => format!("Resting for {d} days"),
            21..=45 => "Resting for a month".into(),
            46..=120 => "Resting for three months".into(),
            d => format!("Resting for {} months", d / 30),
        }
    }

    pub fn rate_current(&self, v: i32) -> Option<(String, TrackStats)> {
        let st = self.engine.status();
        if st.path.is_empty() {
            return None;
        }
        let lib = self.open_lib().ok()?;
        let before = lib.rating_snapshot(&st.path);
        let stats = lib.rate(&st.path, v).ok()?;
        if v != 0 && lib.queue_love(&st.path, v > 0).is_ok() {
            self.lastfm_flush();
        }
        *self.last_rating.lock().unwrap() = before.map(|b| (st.path.clone(), b));
        if lib.get_setting("kodi_ratings").is_some_and(|v| v == "1")
            && let Some(k) = self.kodi()
        {
            let (artist, title, r) = (st.tags.artist.clone(), st.tags.title.clone(), player_core::kodi::rating_for(stats.likes, stats.dislikes));
            // quietly: a song Kodi doesn't have, or Kodi being off, isn't worth a message
            let _ = std::thread::Builder::new().name("kodi-rate".into()).spawn(move || {
                if let Ok(Some(id)) = k.find_song(&artist, &title) {
                    let _ = k.set_rating(id, r);
                }
            });
        }
        self.bump_rev();
        if v < 0 {
            self.engine.send(Cmd::Next);
        }
        Some((st.path, stats))
    }

    /// Home Assistant, if set up: updates `media_player.snowbeat`, and on a new song follows the holiday switch.
    fn ha_sync(&self, lib: &Library, st: &Status, new_track: bool) {
        let get = |k: &str| lib.get_setting(k).unwrap_or_default();
        let (url, token, holiday) = (get("ha_url"), get("ha_token"), get("ha_holiday"));
        if url.trim().is_empty() || token.trim().is_empty() {
            return;
        }
        let state = match st.state {
            State::Playing => "playing",
            State::Paused => "paused",
            _ => "idle",
        };
        let (t, db) = (st.tags.clone(), self.db_path.clone());
        let (pos_ms, dur_ms) = (st.pos_ms, st.dur_ms);
        let _ = std::thread::Builder::new().name("ha".into()).spawn(move || {
            let ha = player_core::ha::Ha::new(&url, &token);
            let p = player_core::ha::Playing { state, title: &t.title, artist: &t.artist, album: &t.album, pos_ms, dur_ms };
            let mut status = ha.push(&p).err().unwrap_or_else(|| "Connected".into());
            if new_track && !holiday.trim().is_empty() {
                match ha.is_on(&holiday) {
                    Ok(Some(on)) => {
                        let mode = if on { SeasonMode::AllowAll } else { SeasonMode::HideHoliday };
                        if let Ok(lib) = Library::open(&db) {
                            let _ = lib.set_season_mode(mode);
                        }
                    }
                    Ok(None) => status = format!("Home Assistant has no {holiday}"),
                    Err(e) => status = e,
                }
            }
            if let Ok(lib) = Library::open(&db) {
                let _ = lib.set_setting("ha_status", &status);
            }
        });
    }

    /// Kodi as set up in Settings, if it is.
    pub fn kodi(&self) -> Option<player_core::kodi::Kodi> {
        let lib = self.open_lib().ok()?;
        let get = |k: &str| lib.get_setting(k).unwrap_or_default();
        let host = get("kodi_host");
        (!host.trim().is_empty()).then(|| player_core::kodi::Kodi::new(&host, &get("kodi_user"), &get("kodi_pass")))
    }

    /// Runs something against Kodi in the background; its message (or error) shows as a toast, if not empty.
    pub fn kodi_job(self: &Arc<Self>, job: impl FnOnce(&player_core::kodi::Kodi) -> Result<String, String> + Send + 'static) {
        let Some(k) = self.kodi() else { return self.notify("Set up Kodi first: Settings → Kodi") };
        let me = Arc::clone(self);
        let _ = std::thread::Builder::new().name("kodi".into()).spawn(move || match job(&k) {
            Ok(m) if m.is_empty() => {}
            Ok(m) => me.notify(m),
            Err(e) => me.notify(e),
        });
    }

    /// Plays the current song on Kodi from where it is here, then pauses here.
    pub fn continue_on_kodi(self: &Arc<Self>) {
        let st = self.engine.status();
        if st.path.is_empty() {
            return;
        }
        let me = Arc::clone(self);
        self.kodi_job(move |k| {
            let id = k.find_song(&st.tags.artist, &st.tags.title)?.ok_or_else(|| format!("Kodi's library has no \"{}\"", st.tags.title))?;
            k.play_song(id, st.pos_ms)?;
            me.engine.send(Cmd::Pause);
            Ok("Playing on Kodi".into())
        });
    }

    /// Sends what's waiting for Last.fm, in the background, if it's set up; failures leave it queued for next time
    /// (the next counted play, rating or start) and are noted in the "lastfm_status" setting.
    pub fn lastfm_flush(&self) {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let db = self.db_path.clone();
        if BUSY.swap(true, Ordering::AcqRel) {
            return;
        }
        let spawned = std::thread::Builder::new().name("lastfm".into()).spawn(move || {
            if let Ok(lib) = Library::open(&db) {
                let get = |k: &str| lib.get_setting(k).unwrap_or_default();
                let c = player_core::lastfm::Creds { key: get("lastfm_key"), secret: get("lastfm_secret"), session: get("lastfm_session") };
                if !c.session.is_empty() {
                    let api = player_core::lastfm::API;
                    loop {
                        let batch = lib.lastfm_outbox(50);
                        let Some(first) = batch.first() else { break };
                        // scrobbles go 50 at a time; a love or unlove on its own
                        let (sent, res) = if first.kind == "scrobble" {
                            let run: Vec<_> = batch.iter().take_while(|p| p.kind == "scrobble").cloned().collect();
                            let r = player_core::lastfm::scrobble(api, &c, &run);
                            (run.iter().map(|p| p.id).collect::<Vec<_>>(), r)
                        } else {
                            (vec![first.id], player_core::lastfm::love(api, &c, &first.artist, &first.title, first.kind == "love"))
                        };
                        match res {
                            Ok(()) => {
                                let _ = lib.lastfm_sent(&sent);
                                let _ = lib.set_setting("lastfm_status", "");
                            }
                            Err(e) => {
                                let _ = lib.set_setting("lastfm_status", &e);
                                break;
                            }
                        }
                    }
                }
                let token = get("lb_token");
                while !token.is_empty() {
                    let batch = lib.lb_outbox(100);
                    if batch.is_empty() {
                        break;
                    }
                    let res = player_core::listenbrainz::submit(player_core::listenbrainz::API, &token, &batch);
                    let _ = lib.set_setting("lb_status", res.as_ref().err().map_or("", |e| e.as_str()));
                    if res.is_err() || lib.lb_sent(&batch.iter().map(|p| p.id).collect::<Vec<_>>()).is_err() {
                        break;
                    }
                }
            }
            BUSY.store(false, Ordering::Release);
        });
        if spawned.is_err() {
            BUSY.store(false, Ordering::Release);
        }
    }

    /// Fetches every song's Last.fm tags (a few a second, as Last.fm asks) and marks holiday songs; notes when done.
    pub fn lastfm_tag_scan(self: &Arc<Self>) {
        static BUSY: AtomicBool = AtomicBool::new(false);
        if BUSY.swap(true, Ordering::AcqRel) {
            return self.notify("Already checking Last.fm tags");
        }
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new().name("lastfm-tags".into()).spawn(move || {
            let msg = match me.open_lib() {
                Err(e) => e,
                Ok(lib) => {
                    let key = lib.get_setting("lastfm_key").unwrap_or_default();
                    let (mut done, mut holiday, mut err) = (0, 0, String::new());
                    for (path, artist, title) in lib.lastfm_tags_todo() {
                        match player_core::lastfm::top_tags(player_core::lastfm::API, &key, &artist, &title) {
                            Ok(tags) => {
                                holiday += usize::from(lib.save_lastfm_tags(&path, &tags).unwrap_or(false));
                                done += 1;
                            }
                            Err(e) => {
                                err = e;
                                break;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    me.bump_rev();
                    let tail = if err.is_empty() { String::new() } else { format!(" (stopped: {err}; run it again to go on)") };
                    format!("Checked {done} songs' Last.fm tags, {holiday} more holiday songs{tail}")
                }
            };
            BUSY.store(false, Ordering::Release);
            me.notify(msg);
        });
        if spawned.is_err() {
            BUSY.store(false, Ordering::Release);
        }
    }

    /// Measures every song not yet measured (tempo, key, energy), in the background.
    pub fn sonic_scan(self: &Arc<Self>) {
        static BUSY: AtomicBool = AtomicBool::new(false);
        if BUSY.swap(true, Ordering::AcqRel) {
            return self.notify("Already measuring songs");
        }
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new().name("sonic".into()).spawn(move || {
            let msg = match me.open_lib() {
                Err(e) => e,
                Ok(lib) => {
                    let todo = lib.sonic_todo();
                    me.notify(format!("Measuring {} songs in the background…", todo.len()));
                    let mut done = 0;
                    for path in todo {
                        let f = player_core::sonic::analyze(Path::new(&path));
                        done += usize::from(f.is_some());
                        let _ = lib.save_sonic(&path, f.as_ref());
                    }
                    me.bump_rev();
                    format!("Measured {done} songs: \"Songs like this\" and Sonic Adventure can use them")
                }
            };
            BUSY.store(false, Ordering::Release);
            me.notify(msg);
        });
        if spawned.is_err() {
            BUSY.store(false, Ordering::Release);
        }
    }

    /// Finds album folders with no cover at all and fetches one from Last.fm for each, kept in the app's own folder.
    pub fn lastfm_cover_scan(self: &Arc<Self>) {
        static BUSY: AtomicBool = AtomicBool::new(false);
        if BUSY.swap(true, Ordering::AcqRel) {
            return self.notify("Already looking for covers");
        }
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new().name("lastfm-covers".into()).spawn(move || {
            let msg = match me.open_lib() {
                Err(e) => e,
                Ok(lib) => {
                    let key = lib.get_setting("lastfm_key").unwrap_or_default();
                    let dir = me.db_path.with_file_name("covers");
                    let _ = std::fs::create_dir_all(&dir);
                    let (mut found, mut missing, mut err) = (0, 0, String::new());
                    for (folder, artist, album, song) in lib.album_folders_without_override() {
                        if player_core::decode::art(Path::new(&song)).is_some() {
                            continue;
                        }
                        missing += 1;
                        match player_core::lastfm::album_cover(player_core::lastfm::API, &key, &artist, &album) {
                            Ok(Some(bytes)) if image::guess_format(&bytes).is_ok() => {
                                let h = {
                                    use std::hash::{Hash, Hasher};
                                    let mut h = std::hash::DefaultHasher::new();
                                    folder.hash(&mut h);
                                    h.finish()
                                };
                                let file = dir.join(format!("lastfm-{h:016x}.img"));
                                if std::fs::write(&file, &bytes).is_ok() && lib.set_art_override(Path::new(&folder), Some(&file)).is_ok() {
                                    found += 1;
                                }
                            }
                            Ok(_) => {}
                            Err(e) => {
                                err = e;
                                break;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    me.art_epoch.fetch_add(1, Ordering::Relaxed);
                    me.bump_rev();
                    let tail = if err.is_empty() { String::new() } else { format!(" (stopped: {err}; run it again to go on)") };
                    format!("{missing} albums had no cover; found {found} on Last.fm{tail}")
                }
            };
            BUSY.store(false, Ordering::Release);
            me.notify(msg);
        });
        if spawned.is_err() {
            BUSY.store(false, Ordering::Release);
        }
    }

    /// MIDI's SoundFont (None: off). It's loaded once now in the background, to say whether it works.
    pub fn set_soundfont(self: &Arc<Self>, path: Option<PathBuf>, name: &str) {
        if let Ok(lib) = self.open_lib() {
            let _ = lib.set_setting("soundfont", &path.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default());
            let _ = lib.set_setting("soundfont_name", if path.is_some() { name } else { "" });
        }
        let on = path.is_some();
        player_core::midi::set_soundfont(path);
        self.bump_rev();
        if !on {
            return self.notify("MIDI SoundFont off");
        }
        let (me, name) = (Arc::clone(self), name.to_string());
        let _ = std::thread::Builder::new().name("soundfont".into()).spawn(move || {
            me.notify(match player_core::midi::soundfont() {
                Ok(sf) => format!("MIDI plays through {name} ({} instruments)", sf.get_presets().len()),
                Err(e) => e,
            });
        });
    }

    /// The artist's Wikipedia photo, kept in the app's covers folder (an empty file: there's none); None until it's
    /// fetched, once a run, in the background.
    pub fn artist_image(self: &Arc<Self>, artist: &str) -> Option<PathBuf> {
        static ASKED: Mutex<std::collections::BTreeSet<String>> = Mutex::new(std::collections::BTreeSet::new());
        // FNV-1a: a name that stays the same across Rust versions
        let h = artist.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
        let file = self.db_path.with_file_name("covers").join(format!("artist-{h:016x}.img"));
        if let Ok(m) = std::fs::metadata(&file) {
            return (m.len() > 0).then_some(file);
        }
        if !ASKED.lock().unwrap().insert(artist.to_string()) {
            return None;
        }
        let (me, name) = (Arc::clone(self), artist.to_string());
        let _ = std::thread::Builder::new().name("artist-image".into()).spawn(move || {
            // offline: left unwritten, so the next run tries again
            if let Ok(bytes) = player_core::wiki::artist_image(player_core::wiki::WIKIPEDIA, &name) {
                let bytes = bytes.filter(|b| image::guess_format(b).is_ok()).unwrap_or_default();
                let _ = std::fs::create_dir_all(file.parent().unwrap());
                if std::fs::write(&file, bytes).is_ok() {
                    me.repaint();
                }
            }
        });
        None
    }

    /// An artist's bio: from the library, else fetched once in the background from Wikipedia (no key needed), then
    /// Last.fm (with an API key set). Wikipedia's are kept as "W\u{1f}text". None until it's known; Some("") when none.
    pub fn artist_bio(self: &Arc<Self>, artist: &str) -> Option<String> {
        static BIOS: std::sync::LazyLock<Mutex<std::collections::HashMap<String, Option<String>>>> = std::sync::LazyLock::new(Default::default);
        if let Some(known) = BIOS.lock().unwrap().get(artist) {
            return known.clone();
        }
        BIOS.lock().unwrap().insert(artist.to_string(), None);
        let (me, name) = (Arc::clone(self), artist.to_string());
        let _ = std::thread::Builder::new().name("artist-bio".into()).spawn(move || {
            let Ok(lib) = me.open_lib() else { return };
            let bio = lib.artist_bio(&name).or_else(|| {
                let wiki = player_core::wiki::artist_bio(player_core::wiki::WIKIPEDIA, &name);
                let bio = match (wiki, lib.get_setting("lastfm_key").filter(|k| !k.is_empty())) {
                    (Ok(Some(text)), _) => format!("W\u{1f}{text}"),
                    (_, Some(key)) => player_core::lastfm::artist_bio(player_core::lastfm::API, &key, &name).ok()?.unwrap_or_default(),
                    (Ok(None), None) => String::new(),
                    (Err(_), None) => return None, // offline: try again next time
                };
                let _ = lib.set_artist_bio(&name, &bio);
                Some(bio)
            });
            if bio.is_some() {
                BIOS.lock().unwrap().insert(name, bio);
                me.repaint();
            }
        });
        None
    }

    /// Logs in to Last.fm once with the user's own API key and secret; keeps the session key, not the password.
    pub fn lastfm_connect(self: &Arc<Self>, key: String, secret: String, user: String, password: String) {
        let me = Arc::clone(self);
        std::thread::Builder::new()
            .name("lastfm-login".into())
            .spawn(move || {
                let msg = match player_core::lastfm::mobile_session(player_core::lastfm::API, key.trim(), secret.trim(), user.trim(), &password) {
                    Ok(session) => match me.open_lib() {
                        Ok(lib) => {
                            for (k, v) in [("lastfm_key", key.trim()), ("lastfm_secret", secret.trim()), ("lastfm_user", user.trim()), ("lastfm_session", &session)] {
                                let _ = lib.set_setting(k, v);
                            }
                            format!("Connected to Last.fm as {}", user.trim())
                        }
                        Err(e) => e,
                    },
                    Err(e) => format!("Last.fm login failed: {e}"),
                };
                me.notify(msg);
                me.lastfm_flush();
            })
            .ok();
    }

    /// Checks a ListenBrainz token and, if it's good, keeps it and turns on sending listens.
    pub fn listenbrainz_connect(self: &Arc<Self>, token: String) {
        let me = Arc::clone(self);
        std::thread::Builder::new()
            .name("listenbrainz-login".into())
            .spawn(move || {
                let token = token.trim();
                let msg = match player_core::listenbrainz::validate(player_core::listenbrainz::API, token) {
                    Ok(user) => match me.open_lib() {
                        Ok(lib) => {
                            for (k, v) in [("lb_token", token), ("lb_user", &user), ("lb_scrobble", "1")] {
                                let _ = lib.set_setting(k, v);
                            }
                            format!("Connected to ListenBrainz as {user}")
                        }
                        Err(e) => e,
                    },
                    Err(e) => format!("ListenBrainz: {e}"),
                };
                me.notify(msg);
                me.lastfm_flush();
            })
            .ok();
    }

    /// Takes back the last 👍 or 👎; returns what was undone, in words.
    pub fn undo_rating(&self) -> String {
        let Some((path, before)) = self.last_rating.lock().unwrap().take() else { return "Nothing to undo".into() };
        let Ok(lib) = self.open_lib() else { return String::new() };
        if lib.restore_rating(&path, before).is_err() {
            return String::new();
        }
        self.bump_rev();
        "Rating undone".into()
    }

    pub fn flush_outcomes(&self) {
        let outcomes = self.engine.drain_outcomes();
        if outcomes.is_empty() {
            return;
        }
        if let Ok(lib) = self.open_lib() {
            for o in outcomes {
                let _ = lib.record_outcome(&o.path, o.played_ms, o.dur_ms, o.manual_skip);
            }
            self.bump_rev();
            self.lastfm_flush();
        }
    }
}

/// Album covers wanted by the grid, and the ones the cover thread has made.
#[derive(Default)]
struct ThumbQueue {
    want: Vec<String>,
    done: Vec<(String, Option<egui::ColorImage>)>,
    running: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Playing,
    Library,
    Queue,
    Settings,
    Convert,
}

/// Clean standard BlackPlayer EX / Poweramp library pages — zero gimmicky catchphrase tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LibPage {
    Tracks,
    Albums,
    Artists,
    Folders,
    Genres,
    Playlists,
}

const LIB_PAGES: [LibPage; 6] = [
    LibPage::Tracks,
    LibPage::Albums,
    LibPage::Artists,
    LibPage::Folders,
    LibPage::Genres,
    LibPage::Playlists,
];

/// The library pages shown, in order (setting `lib_pages`: their nodes, comma-separated). None set or none left: all.
fn parse_pages(v: Option<&str>) -> Vec<LibPage> {
    let pages: Vec<LibPage> = v.unwrap_or("").split(',').filter_map(|n| LIB_PAGES.into_iter().find(|p| p.node() == n)).collect();
    if pages.is_empty() { LIB_PAGES.to_vec() } else { pages }
}

/// The screen to open on (setting `start_page`): "playing", "queue" or a library page's node ("all", "albums"…).
fn start_tab(v: &str) -> (Tab, LibPage) {
    match v {
        "queue" => (Tab::Queue, LibPage::Tracks),
        "" | "playing" => (Tab::Playing, LibPage::Tracks),
        _ => (Tab::Library, LIB_PAGES.into_iter().find(|p| p.node() == v).unwrap_or(LibPage::Tracks)),
    }
}

impl LibPage {
    fn title(self) -> &'static str {
        match self {
            Self::Tracks => "TRACKS",
            Self::Albums => "ALBUMS",
            Self::Artists => "ARTISTS",
            Self::Folders => "FOLDERS",
            Self::Genres => "GENRES",
            Self::Playlists => "PLAYLISTS",
        }
    }

    fn node(self) -> &'static str {
        match self {
            Self::Tracks => "all",
            Self::Albums => "albums",
            Self::Artists => "artists",
            Self::Folders => "folders",
            Self::Genres => "genres",
            Self::Playlists => "playlists",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RowDensity {
    Compact,
    #[default]
    Comfortable,
    Large,
}

impl RowDensity {
    fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Comfortable => "comfortable",
            Self::Large => "large",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "compact" => Self::Compact,
            "large" => Self::Large,
            _ => Self::Comfortable,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Comfortable => "Comfortable",
            Self::Large => "Large",
        }
    }

    fn row_height(self) -> f32 {
        match self {
            Self::Compact => 48.0,
            Self::Comfortable => 56.0,
            Self::Large => 64.0,
        }
    }

    fn title_size(self) -> f32 {
        match self {
            Self::Compact => 14.2,
            Self::Comfortable => 15.5,
            Self::Large => 16.8,
        }
    }

    fn sub_size(self) -> f32 {
        match self {
            Self::Compact => 11.8,
            Self::Comfortable => 12.6,
            Self::Large => 13.4,
        }
    }
}

struct Toast {
    text: String,
    holiday_rescue_path: Option<String>,
    until: Instant,
}

/// The year in review, on its way from the thread that works it out.
#[derive(Default)]
enum RecapAnswer {
    #[default]
    None,
    Busy,
    Ready(Option<(Vec<i32>, player_core::library::YearRecap)>),
}

struct DecodedArt {
    path: String,
    image: Option<ColorImage>,
    extracted_accent: Option<Color32>,
    /// A 12×12 copy of the cover: stretched with linear filtering it reads as a heavy blur, for the background.
    blur: Option<ColorImage>,
}

struct ArtCache {
    tex: Option<TextureHandle>,
    extracted_accent: Option<Color32>,
    blur_tex: Option<TextureHandle>,
}

#[derive(Clone)]
enum PlDialog {
    New(String),
    Rename(String),
}

pub struct PlayerApp {
    core: Arc<CoreContext>,
    lib: Option<Library>,
    tab: Tab,
    page: LibPage,
    nav_stack: Vec<(String, String)>,
    search_open: bool,
    search_query: String,
    /// focus the box on the frame search opens, so typing works without a second tap
    search_focus: bool,
    /// the page changed by a swipe: scroll its tab into view
    page_swiped: bool,
    /// The library pages shown, in order ("Manage Pages").
    pages: Vec<LibPage>,
    /// The sliding left menu is open.
    drawer: bool,
    /// XMB-style big mode: on, its category, the folders opened in it, and the list shown (node, db rev, items).
    big: bool,
    /// The full-screen visualizer (#146): open, its presets, and when the preset name was last shown.
    viz_full: bool,
    viz: viz::Viz,
    viz_shown: Instant,
    big_cat: usize,
    big_stack: Vec<(String, String)>,
    big_cache: (String, u64, Vec<Item>),
    /// The focused text box and its last keyboard request (#228).
    last_ime: Option<(egui::Id, egui::output::IMEOutput)>,
    /// The text box Settings last scrolled above the keyboard.
    ime_scrolled: Option<egui::Id>,
    /// When (egui time) the screen was last touched or a key pressed: animations wind down after a while.
    last_input: f64,
    cached_items: Vec<Item>,
    /// The playlists songs can be added to: (path, name).
    cached_playlists: Vec<(String, String)>,
    cached_node_key: String,
    cached_rev: u64,
    cached_summary: (i64, i64, i64, i64, i64),
    /// Listening stats for Settings, re-read at most once a minute.
    cached_stats: Option<(Instant, player_core::library::ListeningStats)>,
    /// Year in review: the years with plays and the open one's recap, worked out in the background.
    cached_recap: Option<(Vec<i32>, player_core::library::YearRecap)>,
    /// The library state (`db_rev`) and year it was last asked for, and the answer when it's there.
    recap_asked: Option<(u64, Option<i32>)>,
    recap_answer: Arc<Mutex<RecapAnswer>>,

    // Queue cache
    cached_queue_seq: u64,
    cached_queue_rows: Vec<(PathBuf, String, String)>,
    cached_queue_ms: u64,
    /// Dragging a queue row by its number: (from, drop target).
    queue_drag: Option<(usize, usize)>,
    /// Now Playing's info line under the artist: genre (on by default), file format and sample rate (off).
    show_genre: bool,
    show_format: bool,
    /// Keep the screen on: "0" never, "playing" while music plays, "1" always (while the app is open).
    keep_screen: String,
    screen_on_applied: Option<bool>,
    /// -1 left .. 1 right (engine applies it); mono fold.
    balance: f32,
    mono: bool,
    eq: player_core::dsp::EqSettings,
    /// Your saved EQ presets, and the name box for saving one.
    eq_presets: Vec<(String, [f32; 10])>,
    eq_name: String,
    /// List orders ("title" is the default): songs and albums.
    sort_songs: String,
    sort_albums: String,
    /// A–B loop: A picked, waiting for B (ms).
    ab_a: Option<u64>,
    /// Name dialog: (playlist to rename, or None for a new one holding this song), the name being typed.
    pl_dialog: Option<(PlDialog, String)>,
    /// Delete pressed once on this playlist: a second press deletes.
    pl_confirm_delete: Option<String>,
    /// Files waiting for "Delete?" (platforms without their own confirmation).
    confirm_delete: Option<Vec<String>>,
    /// Albums [0] and Folders [1] as a grid of covers instead of a list; the covers loaded so far (None = loading or none) and
    /// the queue the cover thread works through.
    album_grid: [bool; 2],
    /// Grid tiles' target width in points: 110 small, 150 medium, 210 large.
    grid_size: f32,
    thumbs: std::collections::HashMap<String, Option<egui::TextureHandle>>,
    thumb_q: Arc<Mutex<ThumbQueue>>,
    /// Internet radio: the "name, URL" being typed.
    radio_new: (String, String),
    /// Kodi's address, user and password as typed (loaded from settings when first shown).
    kodi_form: Option<[String; 3]>,
    /// Network share: password, port.
    share_form: Option<[String; 2]>,
    /// Copying from another share: WebDAV address, user, password; and the browser's state.
    net_form: [String; 3],
    net: Arc<Mutex<NetBrowse>>,
    /// Home Assistant's address, token and holiday switch as typed.
    ha_form: Option<[String; 3]>,
    /// Multi-select: the songs picked (paths) and the list they were picked in.
    selected: Vec<String>,
    selected_node: String,

    // Current track metadata, group links & non-blocking async cover art
    cur_stats_path: String,
    cur_stats_rev: u64,
    cur_stats: TrackStats,
    /// The playing song's tempo and key, once measured.
    cur_sonic: Option<player_core::sonic::Features>,
    cur_links: TrackLinks,
    scroll_to_playing: bool,
    art: Option<ArtCache>,
    art_requested_path: String,
    pending_art: Arc<Mutex<Option<DecodedArt>>>,
    /// The playing song's lyrics (loaded with its cover), whether they replace the cover, the line last scrolled to,
    /// and the user's timing offset (positive = lines show earlier).
    lyrics: Option<player_core::lyrics::Lyrics>,
    pending_lyrics: Arc<Mutex<Option<(String, Option<player_core::lyrics::Lyrics>)>>>,
    show_lyrics: bool,
    /// Now Playing, portrait: the height of everything but the cover last frame, so the cover leaves room for it
    np_rest_h: f32,
    lyrics_line: Option<usize>,
    lyrics_offset_ms: i64,
    /// The lyrics editor: song path and the text being edited.
    lyrics_editor: Option<(String, String)>,
    /// An LRCLIB lookup for the lyrics editor: the song, then its answer once it's back.
    lrclib: Arc<Mutex<Option<(String, Option<Result<Option<String>, String>>)>>>,
    /// Settings → About & updates: the GitHub release check and download.
    update: Arc<Mutex<UpdateJob>>,
    /// The long-press menu: the song's path and the list it was pressed in.
    press_menu: Option<(String, String)>,
    /// Last.fm login form: API key, secret, user name, password (the password is never saved).
    lastfm_form: [String; 4],
    /// The ListenBrainz token being typed in.
    lb_form: String,
    /// The tag editor: song path, each field's text as loaded, and as edited.
    tag_editor: Option<(String, Vec<String>, Vec<String>)>,
    /// The tag editor's MusicBrainz lookup: the song, then the answer.
    mb_lookup: Arc<Mutex<Option<(String, Option<Result<Vec<player_core::musicbrainz::Match>, String>>)>>>,
    /// Smart playlist editor: the name and rules being edited.
    smart_editor: Option<(String, player_core::library::SmartRules)>,
    /// A blurred copy of the cover behind Now Playing.
    art_background: bool,
    /// Follow the system's dark mode: Daylight by day, the chosen dark theme at night. `shown_theme` is the result.
    follow_system: bool,
    pause_fade_ms: u32,
    /// Extra media-notification buttons, comma-separated keys (PlaybackService reads the setting).
    notif_buttons: String,
    /// Saved queues: the one now playing (saved back when switching away) and the name being typed.
    active_saved_queue: Option<String>,
    /// Spoken "Title, by Artist" on each new song, and spoken 👍/👎 results (PlaybackService reads these settings).
    speak_track: bool,
    /// Main text font (a fonts::CHOICES name, "" = built-in) and the one last applied.
    font_choice: String,
    seen_art_epoch: u64,
    applied_font: Option<String>,
    speak_rating: bool,
    saved_queue_name: String,
    shown_theme: AppTheme,

    // Custom seekbar drag state
    scrub_frac: Option<f32>,

    // A-Z alphabet fast-scroll & floating big-letter indicator state
    cached_letter_first_idx: [Option<usize>; 27],
    last_lib_scroll_y: f32,
    lib_scroll_tracked_node: String,
    alpha_hud_char: char,
    alpha_hud_until: Option<Instant>,
    last_seen_error: String,

    // Theme, Scaling, Layout, Audio, Snow & Settings
    theme: AppTheme,
    ui_style: UiStyle,
    ui_scale: f32,
    row_density: RowDensity,
    show_visualizer: bool,
    show_seek_buttons: bool,
    /// The seekbar draws the song's waveform (decodes each song once more, in the background).
    show_waveform: bool,
    /// Pages fade and slide in when they change (off = no motion); the page shown and when it changed.
    animations: bool,
    page_anim: (String, Option<Instant>),
    /// (path, peaks) of the song the waveform was worked out for.
    waveform: Arc<Mutex<(String, Vec<f32>)>>,
    /// (path, chapters) of the playing song.
    chapters: Arc<Mutex<(String, Vec<player_core::chapters::Chapter>)>>,
    seek_step_secs: u64,
    resume_session: bool,
    skip_cooldown_hours: i64,
    dislike_cooldown_days: i64,
    album_tint: bool,
    applied_theme: Option<(AppTheme, UiStyle, u32)>,
    snow: SnowField,
    snow_mode: SnowMode,
    snow_density: SnowDensity,
    snow_speed: SnowSpeed,
    season_mode: SeasonMode,
    music_dir_edit: String,
    prev_tab: Tab,
    convert_source: Option<String>,
    convert_format: EncodeFormat,
    convert_picker_open: bool,
    convert_filter: String,
    convert_tracks_cache: Vec<(String, String, String)>,
    convert_tracks_rev: u64,
    top_inset: f32,
    bottom_inset: f32,

    toast: Option<Toast>,
    boot_start: Option<Instant>,
    boot_dismissed: bool,
}

impl PlayerApp {
    pub fn new(core: Arc<CoreContext>) -> Self {
        // the first window uses the settings CoreContext::new just read; the process outlives its windows, and for a
        // later one they may have changed since
        let mut cfg = std::mem::take(&mut *core.initial_settings.lock().unwrap());
        if cfg.is_empty() {
            cfg = core.open_lib().map(|l| l.all_settings()).unwrap_or_default();
        }
        player_core::decode::FOLDER_ART_FIRST.store(cfg.get("art_folder_first").is_some_and(|v| v == "1"), Ordering::Relaxed);
        theme::ACCENT.store(cfg.get("accent").and_then(|v| u32::from_str_radix(v, 16).ok()).unwrap_or(0), Ordering::Relaxed);
        theme::set_skin(cfg.get("skin").map_or("", String::as_str));
        let theme = cfg.get("theme").map(|s| AppTheme::parse(s)).unwrap_or_default();
        let ui_style = cfg.get("ui_style").map(|s| UiStyle::parse(s)).unwrap_or_default();
        let default_scale = if cfg!(target_os = "android") { 1.25 } else { 1.05 };
        let ui_scale = cfg
            .get("ui_scale")
            .and_then(|s| s.parse::<f32>().ok())
            .map(|v| v.clamp(0.85, 1.65))
            .unwrap_or(default_scale);
        let row_density = cfg
            .get("row_density")
            .map(|s| RowDensity::parse(s))
            .unwrap_or(RowDensity::Comfortable);
        let show_visualizer = cfg.get("show_visualizer").is_none_or(|s| s != "0");
        let show_seek_buttons = cfg.get("show_seek_buttons").is_some_and(|s| s == "1");
        let seek_step_secs = cfg
            .get("seek_step_secs")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&v| matches!(v, 5 | 10 | 15 | 30))
            .unwrap_or(10);
        let resume_session = cfg.get("resume_session").is_none_or(|s| s != "0");
        let skip_cooldown_hours = cfg
            .get("skip_cooldown_hours")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(48);
        let dislike_cooldown_days = cfg
            .get("dislike_cooldown_days")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(30);
        let album_tint = cfg.get("album_tint").is_some_and(|s| s == "1");
        let snow_mode = cfg.get("snow_mode").map(|s| SnowMode::parse(s)).unwrap_or(SnowMode::AlwaysOn);
        let snow_density = cfg.get("snow_density").map(|s| SnowDensity::parse(s)).unwrap_or(SnowDensity::Classic);
        let snow_speed = cfg.get("snow_speed").map(|s| SnowSpeed::parse(s)).unwrap_or(SnowSpeed::Normal);
        let season_mode = cfg.get("season_mode").map(|s| SeasonMode::parse(s)).unwrap_or(SeasonMode::Auto);
        let top_inset = cfg
            .get("extra_top_inset")
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(0.0);
        let bottom_inset = cfg
            .get("extra_bottom_inset")
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(0.0);
        let music_dir_edit = core.music_dir.lock().unwrap().to_string_lossy().into_owned();
        let convert_format = cfg
            .get("encode_format")
            .map(|s| EncodeFormat::from_short_id(s))
            .unwrap_or(EncodeFormat::Mp3 { kbps: 320 });

        Self {
            core,
            lib: None,
            tab: start_tab(cfg.get("start_page").map_or("", |s| s.as_str())).0,
            page: start_tab(cfg.get("start_page").map_or("", |s| s.as_str())).1,
            nav_stack: Vec::new(),
            search_open: false,
            search_query: String::new(),
            search_focus: false,
            page_swiped: false,
            pages: parse_pages(cfg.get("lib_pages").map(String::as_str)),
            drawer: false,
            big: false,
            viz_full: false,
            viz: viz::Viz::new(cfg.get("viz_preset").and_then(|s| s.parse().ok()).unwrap_or(0)),
            viz_shown: Instant::now(),
            big_cat: 0,
            big_stack: Vec::new(),
            big_cache: Default::default(),
            last_ime: None,
            ime_scrolled: None,
            last_input: 0.0,
            cached_items: Vec::new(),
            cached_playlists: Vec::new(),
            cached_node_key: String::new(),
            cached_rev: 0,
            cached_summary: (0, 0, 0, 0, 0),
            cached_stats: None,
            cached_recap: None,
            recap_asked: None,
            recap_answer: Arc::default(),
            cached_queue_seq: u64::MAX,
            cached_queue_rows: Vec::new(),
            cached_queue_ms: 0,
            queue_drag: None,
            show_genre: cfg.get("show_genre").is_none_or(|v| v != "0"),
            show_format: cfg.get("show_format").is_some_and(|v| v == "1"),
            keep_screen: cfg.get("keep_screen").cloned().unwrap_or_else(|| "0".into()),
            screen_on_applied: None,
            balance: cfg.get("balance").and_then(|v| v.parse().ok()).unwrap_or(0.0),
            mono: cfg.get("mono").is_some_and(|v| v == "1"),
            eq: player_core::dsp::EqSettings::parse(cfg.get("eq").map_or("", |v| v.as_str())),
            eq_presets: player_core::dsp::parse_presets(cfg.get("eq_presets").map_or("", |v| v.as_str())),
            eq_name: String::new(),
            sort_songs: cfg.get("sort_songs").cloned().unwrap_or_else(|| "title".into()),
            sort_albums: cfg.get("sort_albums").cloned().unwrap_or_else(|| "title".into()),
            ab_a: None,
            pl_dialog: None,
            pl_confirm_delete: None,
            confirm_delete: None,
            selected: Vec::new(),
            selected_node: String::new(),
            radio_new: Default::default(),
            kodi_form: None,
            share_form: None,
            net_form: Default::default(),
            net: Default::default(),
            ha_form: None,
            album_grid: ["album_grid", "folder_grid"].map(|k| cfg.get(k).is_some_and(|s| s == "1")),
            grid_size: cfg.get("grid_size").and_then(|s| s.parse().ok()).unwrap_or(150.0),
            thumbs: Default::default(),
            thumb_q: Default::default(),
            cur_stats_path: String::new(),
            cur_stats_rev: 0,
            cur_stats: TrackStats::default(),
            cur_sonic: None,
            cur_links: TrackLinks::default(),
            scroll_to_playing: false,
            art: None,
            art_requested_path: String::from("\0init"),
            pending_art: Arc::new(Mutex::new(None)),
            lyrics: None,
            pending_lyrics: Arc::new(Mutex::new(None)),
            show_lyrics: cfg.get("show_lyrics").is_some_and(|v| v == "1"),
            np_rest_h: 0.0,
            lyrics_line: None,
            lyrics_offset_ms: cfg.get("lyrics_offset_ms").and_then(|v| v.parse().ok()).unwrap_or(0),
            lyrics_editor: None,
            lrclib: Default::default(),
            update: Default::default(),
            press_menu: None,
            lastfm_form: [cfg.get("lastfm_key").cloned().unwrap_or_default(), cfg.get("lastfm_secret").cloned().unwrap_or_default(), cfg.get("lastfm_user").cloned().unwrap_or_default(), String::new()],
            lb_form: String::new(),
            tag_editor: None,
            mb_lookup: Default::default(),
            smart_editor: None,
            art_background: cfg.get("art_background").is_some_and(|v| v == "1"),
            follow_system: cfg.get("theme_follow").is_some_and(|v| v == "1"),
            pause_fade_ms: cfg.get("pause_fade_ms").and_then(|v| v.parse().ok()).unwrap_or(150),
            active_saved_queue: None,
            speak_track: cfg.get("speak_track").is_some_and(|v| v == "1"),
            font_choice: cfg.get("font").cloned().unwrap_or_default(),
            seen_art_epoch: 0,
            applied_font: None,
            speak_rating: cfg.get("speak_rating").is_some_and(|v| v == "1"),
            saved_queue_name: String::new(),
            notif_buttons: match cfg.get("notif_buttons").map(String::as_str) {
                None | Some("") => "like,dislike".into(),
                Some("none") => String::new(),
                Some(v) => v.to_string(),
            },
            shown_theme: AppTheme::default(),
            scrub_frac: None,
            cached_letter_first_idx: [None; 27],
            last_lib_scroll_y: 0.0,
            lib_scroll_tracked_node: String::new(),
            alpha_hud_char: 'A',
            alpha_hud_until: None,
            last_seen_error: String::new(),
            theme,
            ui_style,
            ui_scale,
            row_density,
            show_visualizer,
            show_seek_buttons,
            show_waveform: cfg.get("waveform").is_some_and(|s| s == "1"),
            animations: cfg.get("animations").is_none_or(|s| s != "0"),
            page_anim: (String::new(), None),
            waveform: Arc::new(Mutex::new((String::new(), Vec::new()))),
            chapters: Arc::new(Mutex::new((String::new(), Vec::new()))),
            seek_step_secs,
            resume_session,
            skip_cooldown_hours,
            dislike_cooldown_days,
            album_tint,
            applied_theme: None,
            snow: SnowField::new(),
            snow_mode,
            snow_density,
            snow_speed,
            season_mode,
            music_dir_edit,
            prev_tab: Tab::Playing,
            convert_source: None,
            convert_format,
            convert_picker_open: false,
            convert_filter: String::new(),
            convert_tracks_cache: Vec::new(),
            convert_tracks_rev: 0,
            top_inset,
            bottom_inset,
            toast: None,
            boot_start: None,
            boot_dismissed: false,
        }
    }

    fn pal(&self) -> Palette {
        self.shown_theme.palette()
    }

    fn font_family(&self) -> FontFamily {
        match self.ui_style {
            UiStyle::Modern => FontFamily::Proportional,
            UiStyle::Deck => FontFamily::Monospace,
        }
    }

    fn corner(&self, px: f32) -> f32 {
        self.ui_style.corner(px)
    }

    fn sync_theme(&mut self, ctx: &Context) {
        let scale_key = (self.ui_scale * 100.0).round() as u32;
        self.shown_theme = self.theme;
        if self.follow_system {
            let night = match self.core.system_night.load(Ordering::Relaxed) {
                -1 => ctx.system_theme().map(|t| t == egui::Theme::Dark),
                n => Some(n == 1),
            };
            self.shown_theme = match night {
                Some(false) => AppTheme::Daylight,
                Some(true) if self.theme.is_light() => AppTheme::default(),
                _ => self.theme,
            };
        }
        // re-applies on an accent or skin change too
        let want = (self.shown_theme, self.ui_style, scale_key ^ theme::ACCENT.load(Ordering::Relaxed) ^ theme::SKIN_REV.load(Ordering::Relaxed).rotate_left(16));
        if self.applied_theme != Some(want) {
            theme::apply_theme(ctx, self.shown_theme, self.ui_style, self.ui_scale);
            self.applied_theme = Some(want);
        }
    }

    fn handle_back(&mut self) -> bool {
        if self.drawer {
            self.drawer = false;
            return true;
        }
        if self.viz_full {
            self.viz_full = false;
            return true;
        }
        if self.big {
            if self.big_stack.pop().is_none() {
                self.big = false;
            }
            return true;
        }
        if self.tab == Tab::Convert {
            self.tab = self.prev_tab;
            return true;
        }
        if self.tab == Tab::Library {
            if !self.selected.is_empty() {
                self.selected.clear();
                return true;
            }
            if self.search_open {
                self.search_open = false;
                self.search_query.clear();
                return true;
            }
            if self.nav_stack.pop().is_some() {
                return true;
            }
        }
        if self.tab != Tab::Playing {
            self.tab = Tab::Playing;
            return true;
        }
        false
    }

    fn ensure_lib(&mut self) -> Option<&Library> {
        if self.lib.is_none() {
            self.lib = self.core.open_lib().ok();
        }
        self.lib.as_ref()
    }

    /// Works out the year in review away from the UI thread: years of scrobbles take a while.
    fn ask_recap(&self, ctx: &egui::Context, year: Option<i32>) {
        let (core, answer, ctx) = (Arc::clone(&self.core), Arc::clone(&self.recap_answer), ctx.clone());
        *answer.lock().unwrap() = RecapAnswer::Busy;
        std::thread::spawn(move || {
            let r = core.open_lib().ok().and_then(|lib| lib.recap(year));
            *answer.lock().unwrap() = RecapAnswer::Ready(r);
            ctx.request_repaint();
        });
    }

    fn net_share_ui(&mut self, ui: &mut egui::Ui) {
        use player_core::netshare::{self, Kind, Server};
        let ctx = ui.ctx().clone();
        let net = Arc::clone(&self.net);
        // runs `job` off the UI thread with the browser marked busy
        let spawn = |job: Box<dyn FnOnce(&Mutex<NetBrowse>) + Send>| {
            let (net, ctx) = (Arc::clone(&net), ctx.clone());
            net.lock().unwrap().busy = true;
            std::thread::spawn(move || {
                job(&net);
                net.lock().unwrap().busy = false;
                ctx.request_repaint();
            });
        };
        let open = |server: Server, path: Vec<(String, String)>| {
            Box::new(move |n: &Mutex<NetBrowse>| {
                let id = path.last().map(|(id, _)| id.clone()).unwrap_or_default();
                let res = netshare::list(&server, &id);
                let mut st = n.lock().unwrap();
                match res {
                    Ok(e) => {
                        st.entries = e;
                        st.server = Some(server);
                        st.path = path;
                        st.status.clear();
                    }
                    Err(e) => st.status = e,
                }
            }) as Box<dyn FnOnce(&Mutex<NetBrowse>) + Send>
        };
        let busy = net.lock().unwrap().busy;
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Find shares")).clicked() {
                spawn(Box::new(|n| {
                    let found = netshare::discover();
                    let mut st = n.lock().unwrap();
                    st.status = if found.is_empty() { "No DLNA servers answered".into() } else { String::new() };
                    st.servers = found;
                }));
            }
            if busy {
                ui.spinner();
            }
        });
        let servers = net.lock().unwrap().servers.clone();
        ui.horizontal_wrapped(|ui| {
            for s in servers {
                if ui.add_enabled(!busy, egui::Button::new(&s.name)).clicked() {
                    spawn(open(s, Vec::new()));
                }
            }
        });
        let mut smb_on = self.ensure_lib().and_then(|l| l.get_setting("share_smb")).is_some_and(|v| v == "1");
        if ui
            .checkbox(&mut smb_on, "SMB (Windows) shares: smb://computer/share/folder")
            .on_hover_text("Windows file sharing, Samba and most NAS boxes; User can be DOMAIN\\name")
            .changed()
        {
            self.save_setting("share_smb", if smb_on { "1" } else { "0" });
        }
        let mut sub_on = self.ensure_lib().and_then(|l| l.get_setting("share_subsonic")).is_some_and(|v| v == "1");
        if ui
            .checkbox(&mut sub_on, "Music servers: Subsonic / Navidrome / Jellyfin")
            .on_hover_text("Your own music server (Navidrome, Airsonic, Gonic, any OpenSubsonic server, or Jellyfin): its address, user and password; browse artists and albums and copy them here")
            .changed()
        {
            self.save_setting("share_subsonic", if sub_on { "1" } else { "0" });
        }
        for (i, (lbl, hint)) in [("Address", if smb_on { "smb://nas/Music or https://… (WebDAV)" } else { "https://cloud.example.com/remote.php/dav/files/me/Music" }), ("User", ""), ("Password", "")].iter().enumerate() {
            ui.horizontal(|ui| {
                ui.label(RichText::new(*lbl).size(12.5));
                ui.add(TextEdit::singleline(&mut self.net_form[i]).hint_text(*hint).password(i == 2).desired_width(260.0));
            });
        }
        let url = self.net_form[0].trim().to_string();
        let smb = url.to_ascii_lowercase().starts_with("smb://");
        let (user, pass) = (self.net_form[1].trim().to_string(), self.net_form[2].clone());
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!busy && (url.starts_with("http") || (smb && smb_on)), egui::Button::new("Open")).clicked() {
                let kind = if smb { Kind::Smb } else { Kind::Dav };
                let url = if smb { format!("smb://{}", &url[6..]) } else { url.clone() };
                spawn(open(Server { name: url.clone(), kind, url, user: user.clone(), password: pass.clone() }, Vec::new()));
            }
            for (label, kind) in [("Open as Subsonic", Kind::Subsonic), ("Open as Jellyfin", Kind::Jellyfin)] {
                if sub_on && ui.add_enabled(!busy && url.starts_with("http"), egui::Button::new(label)).clicked() {
                    spawn(open(Server { name: url.clone(), kind, url: url.clone(), user: user.clone(), password: pass.clone() }, Vec::new()));
                }
            }
        });
        let (server, path, entries, copying, status) = {
            let st = net.lock().unwrap();
            (st.server.clone(), st.path.clone(), st.entries.clone(), st.copying, st.status.clone())
        };
        if let Some(server) = server {
            let here = std::iter::once(server.name.as_str()).chain(path.iter().map(|(_, n)| n.as_str())).collect::<Vec<_>>().join(" › ");
            ui.label(RichText::new(here).strong());
            ui.horizontal_wrapped(|ui| {
                if !path.is_empty() && ui.add_enabled(!busy, egui::Button::new("⬆ Up")).clicked() {
                    spawn(open(server.clone(), path[..path.len() - 1].to_vec()));
                }
                if !path.is_empty() && !copying && ui.add_enabled(!busy, egui::Button::new("Copy this folder to the music folder")).clicked() {
                    let (id, name) = path.last().cloned().unwrap();
                    let folder = name.replace(['/', '\\', ':'], "_");
                    // a server's folder called ".." would be the one above Music
                    let folder = if folder.trim().trim_matches('.').is_empty() { "untitled" } else { &folder };
                    let dest = self.core.music_dir.lock().unwrap().join(folder);
                    let (n2, ctx2, core) = (Arc::clone(&net), ctx.clone(), Arc::clone(&self.core));
                    let stop = Arc::new(AtomicBool::new(false));
                    {
                        let mut st = net.lock().unwrap();
                        st.copying = true;
                        st.stop = Arc::clone(&stop);
                    }
                    let server = server.clone();
                    std::thread::spawn(move || {
                        let progress = |m: String| {
                            n2.lock().unwrap().status = m;
                            ctx2.request_repaint();
                        };
                        let res = netshare::copy_folder(&server, &id, &dest, &progress, &stop);
                        let mut st = n2.lock().unwrap();
                        st.copying = false;
                        st.status = match res {
                            Ok(c) => {
                                let mut said = if c.files == 0 { "Nothing new to copy".to_string() } else { format!("Copied {} files to {}", c.files, dest.display()) };
                                if c.kept > 0 {
                                    said += &format!(". Left {} alone: a different file with that name is already there", c.kept);
                                }
                                said
                            }
                            Err(e) => format!("Copy stopped: {e}"),
                        };
                        drop(st);
                        core.trigger_scan();
                        ctx2.request_repaint();
                    });
                }
                if copying && ui.button("Stop copying").clicked() {
                    net.lock().unwrap().stop.store(true, Ordering::Relaxed);
                }
            });
            let files = entries.iter().filter(|e| !e.dir).count();
            for e in entries.iter().filter(|e| e.dir) {
                if ui.add_enabled(!busy, egui::Button::new(format!("› {}", e.name)).frame(false)).clicked() {
                    let mut p2 = path.clone();
                    p2.push((e.id.clone(), e.name.clone()));
                    spawn(open(server.clone(), p2));
                }
            }
            if files > 0 {
                ui.label(RichText::new(format!("{files} files here")).size(12.5).color(ui.visuals().weak_text_color()));
            }
        }
        if !status.is_empty() {
            ui.label(RichText::new(status).size(12.5));
        }
    }

    fn save_setting(&mut self, k: &str, v: &str) {
        if let Some(lib) = self.ensure_lib() {
            let _ = lib.set_setting(k, v);
        }
    }

    fn show_toast(&mut self, text: impl Into<String>, holiday_rescue_path: Option<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            holiday_rescue_path,
            until: Instant::now() + Duration::from_secs(4),
        });
    }

    fn active_browse_node(&self) -> String {
        let q = self.search_query.trim();
        if self.search_open && !q.is_empty() {
            format!("search{SEP}{q}")
        } else if let Some((id, _)) = self.nav_stack.last() {
            id.clone()
        } else {
            self.page.node().to_string()
        }
    }

    fn resolve_node_items(lib: &Library, node: &str, summary: (i64, i64, i64, i64, i64)) -> Vec<Item> {
        if node == "playlists" {
            let mut pls = vec![
                Item {
                    id: "keepers".into(),
                    title: "Liked".into(),
                    subtitle: format!("{} tracks", summary.1),
                    playable: false,
                },
                Item {
                    id: "recent".into(),
                    title: "Recently Added".into(),
                    subtitle: "Latest imports".into(),
                    playable: false,
                },
                Item {
                    id: "played".into(),
                    title: "Recently Played".into(),
                    subtitle: "Newest first".into(),
                    playable: false,
                },
                Item {
                    id: "most".into(),
                    title: "Most Played".into(),
                    subtitle: "By play count".into(),
                    playable: false,
                },
                Item {
                    id: "shuffle_albums".into(),
                    title: "Shuffle Albums".into(),
                    subtitle: "Whole albums in random order".into(),
                    playable: true,
                },
                Item {
                    id: "recent_albums".into(),
                    title: "Recently Added Albums".into(),
                    subtitle: "Newest first".into(),
                    playable: false,
                },
                Item {
                    id: "most_month".into(),
                    title: "Most Played This Month".into(),
                    subtitle: "Last 30 days".into(),
                    playable: false,
                },
                Item {
                    id: "rated".into(),
                    title: "Top Rated ★".into(),
                    subtitle: "Your star ratings, best first".into(),
                    playable: false,
                },
                Item {
                    id: "timeofday".into(),
                    title: "This Time of Day".into(),
                    subtitle: "What you play around now".into(),
                    playable: false,
                },
                Item {
                    id: "onthisday".into(),
                    title: "On This Day".into(),
                    subtitle: "Played on this date in earlier years".into(),
                    playable: false,
                },
                Item {
                    id: "never".into(),
                    title: "Never Played".into(),
                    subtitle: "Not heard yet".into(),
                    playable: false,
                },
                Item {
                    id: "inbox".into(),
                    title: "Inbox".into(),
                    subtitle: "Added in the last 60 days, not played yet".into(),
                    playable: false,
                },
                Item {
                    id: "duplicates".into(),
                    title: "Duplicates".into(),
                    subtitle: "Same title and artist, same length".into(),
                    playable: false,
                },
                Item {
                    id: "bookmarks".into(),
                    title: "Bookmarks".into(),
                    subtitle: "Spots saved in songs".into(),
                    playable: false,
                },
                Item {
                    id: "composers".into(),
                    title: "Composers".into(),
                    subtitle: "From the composer tag".into(),
                    playable: false,
                },
                Item {
                    id: "years".into(),
                    title: "Years".into(),
                    subtitle: "Newest first".into(),
                    playable: false,
                },
                Item {
                    id: "quiet".into(),
                    title: "Quiet Favorites".into(),
                    subtitle: "Played through, never disliked".into(),
                    playable: false,
                },
            ];
            for (name, rules) in lib.smart_lists() {
                pls.push(Item { id: format!("smart{SEP}{name}"), title: name, subtitle: rules.describe(), playable: false });
            }
            pls.push(Item {
                id: "smart_edit".into(),
                title: "Smart Playlists…".into(),
                subtitle: "Make or change one from rules (stars, score, not played lately…)".into(),
                playable: false,
            });
            if summary.2 > 0 {
                pls.push(Item {
                    id: "season".into(),
                    title: "Seasonal".into(),
                    subtitle: format!("{} tracks", summary.2),
                    playable: false,
                });
            }
            if summary.4 > 0 {
                pls.push(Item {
                    id: "review".into(),
                    title: "Hidden".into(),
                    subtitle: format!("{} tracks", summary.4),
                    playable: false,
                });
            }
            if let Ok(ext_pls) = lib.children("playlists") {
                pls.extend(ext_pls);
            }
            pls
        } else {
            lib.children(node).unwrap_or_default()
        }
    }

    fn sync_caches(&mut self, ctx: &Context, status: &Status) {
        self.core.flush_outcomes();
        let rev = self.core.db_rev.load(Ordering::Relaxed);

        let node = self.active_browse_node();
        if (node != self.cached_node_key || rev != self.cached_rev)
            && let Some((items, summary, playlists)) = self.ensure_lib().map(|lib| {
                let sum = lib.summary_counts();
                let it = Self::resolve_node_items(lib, &node, sum);
                (it, sum, lib.editable_playlists())
            })
        {
            let mut letter_map = [None; 27];
            for (idx, it) in items.iter().enumerate() {
                let slot = alpha_slot(&it.title);
                if letter_map[slot].is_none() {
                    letter_map[slot] = Some(idx);
                }
            }
            self.cached_letter_first_idx = letter_map;
            self.cached_items = items;
            self.cached_playlists = playlists;
            self.cached_summary = summary;
            self.cached_node_key = node;
            self.cached_rev = rev;
        }

        if status.error != self.last_seen_error {
            self.last_seen_error = status.error.clone();
            if !status.error.is_empty() {
                let msg = format!("Playback error: {}", truncate_str(&status.error, 48));
                self.show_toast(msg, None);
            }
        }

        if status.path != self.cur_stats_path || rev != self.cur_stats_rev {
            self.cur_stats_path = status.path.clone();
            self.cur_stats_rev = rev;
            if status.path.is_empty() {
                self.cur_stats = TrackStats::default();
                self.cur_sonic = None;
                self.cur_links = TrackLinks::default();
            } else {
                let (st, lnk) = self
                    .ensure_lib()
                    .map(|l| {
                        (
                            l.track_stats(&status.path).unwrap_or_default(),
                            l.links_for_path_with_tags(&status.path, Some(&status.tags)).unwrap_or_default(),
                        )
                    })
                    .unwrap_or_default();
                self.cur_stats = st;
                self.cur_links = lnk;
                self.cur_sonic = self.ensure_lib().and_then(|l| l.sonic_of(&status.path));
            }
        }

        // Non-blocking background cover art decode: never perform FUSE disk I/O or JPEG decoding on the UI thread!
        if status.path != self.art_requested_path {
            self.art_requested_path = status.path.clone();
            self.lyrics = None;
            self.lyrics_line = None;
            if status.path.is_empty() {
                self.art = Some(ArtCache {
                    tex: None,
                    extracted_accent: None,
                    blur_tex: None,
                });
            } else {
                if self.show_waveform && self.waveform.lock().unwrap().0 != status.path {
                    let (path, slot, ctx) = (status.path.clone(), Arc::clone(&self.waveform), ctx.clone());
                    std::thread::Builder::new()
                        .name("waveform".into())
                        .spawn(move || {
                            let w = player_core::decode::waveform(Path::new(&path), 120).unwrap_or_default();
                            *slot.lock().unwrap() = (path, w);
                            ctx.request_repaint();
                        })
                        .ok();
                }
                let (path, slot, ctx2) = (status.path.clone(), Arc::clone(&self.chapters), ctx.clone());
                std::thread::Builder::new()
                    .name("chapters".into())
                    .spawn(move || {
                        let c = player_core::chapters::read(Path::new(&path));
                        let show = !c.is_empty();
                        *slot.lock().unwrap() = (path, c);
                        if show {
                            ctx2.request_repaint();
                        }
                    })
                    .ok();
                let req_path = status.path.clone();
                let slot = Arc::clone(&self.pending_art);
                let ly_slot = Arc::clone(&self.pending_lyrics);
                let db = self.core.db_path.clone();
                let ctx_clone = ctx.clone();
                std::thread::Builder::new()
                    .name("cover-art".into())
                    .spawn(move || {
                        let decoded = decode_art_off_thread(&req_path);
                        *slot.lock().unwrap() = Some(decoded);
                        ctx_clone.request_repaint();
                        // lyrics the user edited win over the .lrc and the tags
                        let ly = Library::open(&db)
                            .ok()
                            .and_then(|l| l.edited_lyrics(&req_path))
                            .map(|t| player_core::lyrics::Lyrics::parse(&t))
                            .or_else(|| player_core::lyrics::Lyrics::load(Path::new(&req_path)));
                        *ly_slot.lock().unwrap() = Some((req_path, ly));
                        ctx_clone.request_repaint();
                    })
                    .ok();
            }
        }
        let epoch = self.core.art_epoch.load(Ordering::Relaxed);
        if epoch != self.seen_art_epoch {
            self.seen_art_epoch = epoch;
            self.art_requested_path.clear(); // loads the playing song's cover again
        }
        if let Some((path, ly)) = self.pending_lyrics.lock().unwrap().take()
            && path == self.art_requested_path
        {
            self.lyrics = ly;
        }
        if let Some(ready) = self.pending_art.lock().unwrap().take()
            && ready.path == self.art_requested_path
        {
            let tex = ready
                .image
                .map(|cimg| ctx.load_texture(format!("cover:{}", ready.path), cimg, TextureOptions::LINEAR));
            let blur_tex = ready.blur.map(|b| ctx.load_texture(format!("blur:{}", ready.path), b, TextureOptions::LINEAR));
            self.art = Some(ArtCache {
                tex,
                extracted_accent: ready.extracted_accent,
                blur_tex,
            });
        }

        // Reload queue display ONLY when `queue_seq` changes, using a single batched SQL HashMap instead of N queries.
        if status.queue_seq != self.cached_queue_seq {
            self.cached_queue_seq = status.queue_seq;
            let paths = self.core.engine.queue();
            self.cached_queue_ms = self.ensure_lib().map_or(0, |l| l.total_ms(&paths));
            let titles_map = self.ensure_lib().map(|l| l.all_titles_map()).unwrap_or_default();
            let mut rows = Vec::with_capacity(paths.len());
            for p in paths {
                let ps = p.to_string_lossy();
                if let Some((t, a)) = titles_map.get(ps.as_ref()) {
                    rows.push((p, t.clone(), a.clone()));
                } else {
                    let stem = p
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| ps.into_owned());
                    rows.push((p, stem, String::new()));
                }
            }
            self.cached_queue_rows = rows;
        }

    }

    fn active_ice(&self) -> Color32 {
        if self.album_tint
            && let Some(c) = self.art.as_ref().and_then(|a| a.extracted_accent)
        {
            return c;
        }
        self.pal().ice
    }

    /// Jumps directly into a Library browse group (Album, Artist, Folder, or Genre) and scrolls to the playing song.
    fn open_group(&mut self, node_id: String, title: String) {
        if let Some(path) = node_id.strip_prefix("delete\u{1f}") {
            self.ask_delete(vec![path.to_string()]);
            return;
        }
        if let Some((db, path)) = node_id.strip_prefix("gain\u{1f}").and_then(|r| r.split_once('\u{1f}')) {
            let db: f32 = db.parse().unwrap_or(0.0);
            if let Some(lib) = self.ensure_lib()
                && lib.set_user_gain(path, db).is_ok()
            {
                // re-works out the playing song's gain at once (the same preamp, re-sent)
                let status = self.core.engine.status();
                if status.path == path {
                    self.core.engine.send(Cmd::SetPreampDb(status.preamp_db));
                }
                self.show_toast(format!("Volume for this song: {db:+.0} dB"), None);
            }
            return;
        }
        if let Some((key, name)) = node_id.strip_prefix("eqfor\u{1f}").and_then(|r| r.split_once('\u{1f}')) {
            let path = self.core.engine.status().path;
            let in_car = self.core.car_profile_active.load(Ordering::Relaxed);
            if let Some(lib) = self.ensure_lib()
                && lib.set_eq_for(key, (!name.is_empty()).then_some(name)).is_ok()
            {
                let want = (!path.is_empty() && !in_car).then(|| lib.eq_settings_for(&path));
                if let Some(want) = want {
                    self.core.engine.set_eq(want);
                }
                self.cur_stats_rev = self.cur_stats_rev.wrapping_add(1); // reload the menu's links
                let whose = match key.split_once(':') {
                    Some(("song", _)) => "this song".to_string(),
                    Some(("folder", _)) => "this folder".to_string(),
                    Some((_, kind)) => player_core::library::output_label(kind).to_lowercase().replacen("on ", "", 1),
                    None => String::new(),
                };
                let msg = if name.is_empty() { format!("{whose} uses your usual EQ") } else { format!("EQ for {whose}: {name}") };
                self.show_toast(msg, None);
            }
            return;
        }
        if let Some((speed, path)) = node_id.strip_prefix("speed\u{1f}").and_then(|r| r.split_once('\u{1f}')) {
            let speed: f32 = speed.parse().unwrap_or(0.0);
            if let Some(lib) = self.ensure_lib()
                && lib.set_song_speed(path, speed).is_ok()
            {
                let status = self.core.engine.status();
                if status.path == path {
                    // re-read the song's notes, then re-cut the buffered audio from here
                    self.core.engine.send(Cmd::SetPreampDb(status.preamp_db));
                    self.core.engine.send(Cmd::SetSpeed { tempo: status.tempo, pitch: status.pitch });
                }
                let msg = if speed > 0.0 { format!("Speed for this song: {speed}×") } else { "This song plays at the usual speed".into() };
                self.show_toast(msg, None);
            }
            return;
        }
        if let Some((n, path)) = node_id.strip_prefix("stars\u{1f}").and_then(|r| r.split_once('\u{1f}')) {
            let n: u8 = n.parse().unwrap_or(0);
            if let Some(lib) = self.ensure_lib()
                && lib.set_stars(path, n).is_ok()
            {
                if self.cur_links.mix.as_ref().is_some_and(|m| m.0.ends_with(path)) {
                    self.cur_links.stars = n;
                }
                self.show_toast(if n == 0 { "Rating cleared".to_string() } else { "★".repeat(n as usize) }, None);
            }
            return;
        }
        if let Some(path) = node_id.strip_prefix("tags\u{1f}") {
            let t = player_core::decode::Decoder::open(Path::new(path)).map(|d| d.tags).unwrap_or_default();
            let num = |n: u32| if n == 0 { String::new() } else { n.to_string() };
            let vals = vec![t.title, t.artist, t.album, t.album_artist, t.genre, num(t.year), num(t.track), t.composer];
            self.tag_editor = Some((path.to_string(), vals.clone(), vals));
            return;
        }
        if let Some(path) = node_id.strip_prefix("lyrics\u{1f}") {
            self.open_lyrics_editor(path.to_string());
            return;
        }
        if let Some(folder) = node_id.strip_prefix("cover\u{1f}") {
            self.core.platform_call("pickCover", folder.to_string());
            return;
        }
        if let Some(folder) = node_id.strip_prefix("embedcover\u{1f}") {
            let img = player_core::decode::ART_OVERRIDES.lock().unwrap().get(Path::new(folder)).cloned();
            let Some(bytes) = img.and_then(|i| std::fs::read(i).ok()) else { return };
            let songs: Vec<PathBuf> = self
                .ensure_lib()
                .and_then(|l| l.tracks(&format!("folder{SEP}{folder}")).ok())
                .unwrap_or_default()
                .into_iter()
                .map(|t| PathBuf::from(t.0))
                .filter(|p| player_core::tagwrite::can_write(p))
                .collect();
            if songs.is_empty() {
                self.show_toast("No FLAC or MP3 songs in this folder to save it into", None);
                return;
            }
            let edit = player_core::tagwrite::TagEdit { cover: Some(bytes), ..Default::default() };
            self.core.write_tags(songs.into_iter().map(|p| (p, edit.clone())).collect());
            return;
        }
        if let Some(folder) = node_id.strip_prefix("uncover\u{1f}") {
            self.core.set_cover(Path::new(folder), None);
            return;
        }
        if let Some(arg) = node_id.strip_prefix("sound\u{1f}") {
            self.core.platform_call("setSound", arg.to_string());
            return;
        }
        if let Some(path) = node_id.strip_prefix("share\u{1f}") {
            self.core.platform_call("shareTrack", path.to_string());
            return;
        }
        if let Some(song) = node_id.strip_prefix("newpl\u{1f}") {
            self.pl_dialog = Some((PlDialog::New(song.into()), String::new()));
            return;
        }
        if let Some((pl, song)) = node_id.strip_prefix("addpl\u{1f}").and_then(|r| r.split_once('\u{1f}')) {
            let res = self.core.open_lib().and_then(|l| l.add_to_playlist(Path::new(pl), &[song]));
            match res {
                Ok(()) => self.show_toast(format!("Added to {}", truncate_str(&title, 30)), None),
                Err(e) => self.show_toast(format!("Could not add: {}", truncate_str(&e, 40)), None),
            }
            self.core.bump_rev();
            return;
        }
        if node_id.starts_with("mix") {
            self.trigger_play_item(&node_id); // Instant Mix plays rather than opens
            return;
        }
        self.page = if node_id.starts_with("album") {
            LibPage::Albums
        } else if node_id.starts_with("artist") {
            LibPage::Artists
        } else if node_id.starts_with("folder") {
            LibPage::Folders
        } else if node_id.starts_with("genre") {
            LibPage::Genres
        } else {
            LibPage::Tracks
        };
        self.search_open = false;
        self.search_query.clear();
        self.nav_stack.clear();
        self.nav_stack.push((node_id, title));
        self.cached_node_key.clear();
        self.scroll_to_playing = true;
        self.tab = Tab::Library;
    }

    /// Opens the dedicated Convert / Encode menu screen.
    fn open_converter_screen(&mut self) {
        if self.tab != Tab::Convert {
            self.prev_tab = self.tab;
        }
        self.tab = Tab::Convert;
    }

    /// Attaches a right-click / long-press popup offering Album, Artist, Folder, and Genre drill-downs.
    fn attach_track_jump_menu(resp: &egui::Response, links: &TrackLinks, jump_out: &mut Option<(String, String)>) {
        resp.context_menu(|ui| {
            if let Some((id, name)) = &links.album
                && ui.button(format!("Open Album: {}", truncate_str(name, 28))).clicked()
            {
                *jump_out = Some((id.clone(), name.clone()));
                ui.close();
            }
            if let Some((id, name)) = &links.artist
                && ui.button(format!("Open Artist: {}", truncate_str(name, 28))).clicked()
            {
                *jump_out = Some((id.clone(), name.clone()));
                ui.close();
            }
            if let Some((id, name)) = &links.folder
                && ui.button(format!("Open Folder: {}", truncate_str(name, 28))).clicked()
            {
                *jump_out = Some((id.clone(), name.clone()));
                ui.close();
            }
            if let Some((id, name)) = &links.genre
                && ui.button(format!("Open Genre: {}", truncate_str(name, 28))).clicked()
            {
                *jump_out = Some((id.clone(), name.clone()));
                ui.close();
            }
            if let Some((id, name)) = &links.mix
                && ui.button("Instant Mix from this song").clicked()
            {
                *jump_out = Some((id.clone(), name.clone()));
                ui.close();
            }
            if let Some((mix, _)) = &links.mix
                && let Some(path) = mix.strip_prefix("mix\u{1f}")
            {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for n in 1..=5u8 {
                        let star = if n <= links.stars { "★" } else { "☆" };
                        // tapping the current rating again clears it
                        let to = if n == links.stars { 0 } else { n };
                        if ui.add(egui::Button::new(RichText::new(star).size(20.0)).frame(false)).on_hover_text(format!("{n} stars")).clicked() {
                            *jump_out = Some((format!("stars\u{1f}{to}\u{1f}{path}"), String::new()));
                            ui.close();
                        }
                    }
                });
            }
            if let Some((mix, _)) = &links.mix
                && let Some(path) = mix.strip_prefix("mix\u{1f}")
            {
                ui.menu_button("Volume for this song", |ui| {
                    let notes = player_core::decode::GAIN_NOTES.lock().unwrap().get(Path::new(path)).copied().unwrap_or_default();
                    ui.label(format!("Now {:+.0} dB", notes.user_db));
                    ui.horizontal(|ui| {
                        for db in [-6.0f32, -3.0, 0.0, 3.0, 6.0] {
                            let name = if db == 0.0 { "As is".to_string() } else { format!("{db:+.0} dB") };
                            if ui.selectable_label(notes.user_db == db, name).clicked() {
                                *jump_out = Some((format!("gain\u{1f}{db}\u{1f}{path}"), String::new()));
                                ui.close();
                            }
                        }
                    });
                });
                ui.menu_button("EQ for this song or folder", |ui| {
                    let (cur, names) = (&links.eq_for, &links.eq_presets);
                    let folder = Path::new(path).parent().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                    let device = player_core::library::OUTPUT.lock().unwrap().clone();
                    let mut rows = vec![("This song", format!("song:{path}")), ("This folder", format!("folder:{folder}"))];
                    if !device.is_empty() {
                        rows.push((player_core::library::output_label(&device), format!("device:{device}")));
                    }
                    for (label, key) in rows {
                        ui.label(RichText::new(label).strong());
                        ui.horizontal_wrapped(|ui| {
                            let mine = cur.as_ref().filter(|c| c.0 == key).map(|c| c.1.as_str());
                            if ui.selectable_label(mine.is_none(), "Usual").clicked() {
                                *jump_out = Some((format!("eqfor\u{1f}{key}\u{1f}"), String::new()));
                                ui.close();
                            }
                            for n in names {
                                if ui.selectable_label(mine == Some(n.as_str()), n).clicked() {
                                    *jump_out = Some((format!("eqfor\u{1f}{key}\u{1f}{n}"), String::new()));
                                    ui.close();
                                }
                            }
                        });
                    }
                });
                ui.menu_button("Speed for this song", |ui| {
                    let notes = player_core::decode::GAIN_NOTES.lock().unwrap().get(Path::new(path)).copied().unwrap_or_default();
                    ui.horizontal_wrapped(|ui| {
                        for s in [0.0f32, 0.75, 0.9, 1.1, 1.25, 1.5] {
                            let name = if s == 0.0 { "Usual".to_string() } else { format!("{s}×") };
                            if ui.selectable_label(notes.speed == s, name).clicked() {
                                *jump_out = Some((format!("speed\u{1f}{s}\u{1f}{path}"), String::new()));
                                ui.close();
                            }
                        }
                    });
                });
            }
            if let Some((mix, _)) = &links.mix
                && let Some(path) = mix.strip_prefix("mix\u{1f}")
                && player_core::tagwrite::can_write(Path::new(path))
                && ui.button("Edit tags…").clicked()
            {
                *jump_out = Some((format!("tags\u{1f}{path}"), String::new()));
                ui.close();
            }
            if let Some((mix, _)) = &links.mix
                && let Some(path) = mix.strip_prefix("mix\u{1f}")
                && ui.button("Edit lyrics…").clicked()
            {
                *jump_out = Some((format!("lyrics\u{1f}{path}"), String::new()));
                ui.close();
            }
            if let Some((mix, _)) = &links.mix
                && let Some(path) = mix.strip_prefix("mix\u{1f}")
                && ui.button("Often played with this").clicked()
            {
                *jump_out = Some((format!("with\u{1f}{path}"), "Played With This".into()));
                ui.close();
            }
            if let Some((mix, _)) = &links.mix
                && let Some(path) = mix.strip_prefix("mix\u{1f}")
                && ui.button("Delete file…").clicked()
            {
                *jump_out = Some((format!("delete\u{1f}{path}"), String::new()));
                ui.close();
            }
            if let Some((mix, _)) = &links.mix
                && let Some(path) = mix.strip_prefix("mix\u{1f}")
            {
                if cfg!(target_os = "android") && ui.button("Share…").clicked() {
                    *jump_out = Some((format!("share\u{1f}{path}"), String::new()));
                    ui.close();
                }
                if cfg!(target_os = "android")
                    && let Some(folder) = Path::new(path).parent()
                {
                    ui.menu_button("Cover image", |ui| {
                        let f = folder.to_string_lossy();
                        if ui.button("Pick from the gallery…").on_hover_text("For every song in this folder").clicked() {
                            *jump_out = Some((format!("cover\u{1f}{f}"), String::new()));
                            ui.close();
                        }
                        if player_core::decode::ART_OVERRIDES.lock().unwrap().contains_key(folder) {
                            if ui.button("Use the songs' own cover").clicked() {
                                *jump_out = Some((format!("uncover\u{1f}{f}"), String::new()));
                                ui.close();
                            }
                            if ui.button("Save this cover into the files").on_hover_text("FLAC and MP3 songs in this folder").clicked() {
                                *jump_out = Some((format!("embedcover\u{1f}{f}"), String::new()));
                                ui.close();
                            }
                        }
                    });
                }
                if cfg!(target_os = "android") {
                    ui.menu_button("Use as phone sound", |ui| {
                        for (kind, name) in [("ringtone", "Ringtone"), ("notification", "Notification sound"), ("alarm", "Alarm sound")] {
                            if ui.button(name).clicked() {
                                *jump_out = Some((format!("sound\u{1f}{kind}\n{path}"), String::new()));
                                ui.close();
                            }
                        }
                    });
                }
                ui.menu_button("File location", |ui| {
                    ui.set_max_width(300.0);
                    ui.add(egui::Label::new(RichText::new(path).size(12.0)).wrap());
                });
            }
            if !links.add_to.is_empty() {
                ui.menu_button("Add to playlist", |ui| {
                    for (id, name) in &links.add_to {
                        if ui.button(truncate_str(name, 30)).clicked() {
                            *jump_out = Some((id.clone(), name.clone()));
                            ui.close();
                        }
                    }
                });
            }
        });
    }

    /// The Albums or Folders page as a grid of covers; covers load in the background as they scroll into view.
    fn draw_album_grid(&mut self, ui: &mut Ui) {
        let p = self.pal();
        // take finished covers
        let done = std::mem::take(&mut self.thumb_q.lock().unwrap().done);
        for (id, img) in done {
            let tex = img.map(|i| ui.ctx().load_texture(format!("thumb:{id}"), i, TextureOptions::LINEAR));
            self.thumbs.insert(id, tex);
        }
        if self.thumbs.len() > 400 {
            self.thumbs.clear(); // shortcut: drops every cover past 400 (the visible ones reload); an LRU if that flickers
        }
        let gap = 10.0;
        let w = ui.available_width();
        let cols = ((w / self.grid_size).floor() as usize).max(2);
        let tile = ((w - gap * (cols as f32 - 1.0)) / cols as f32 - 1.0).max(40.0);
        let row_h = tile + 44.0;
        let fam = self.font_family();
        let mut want = Vec::new();
        let mut open = None;
        ScrollArea::vertical().id_salt("album_grid").auto_shrink([false, false]).show_rows(
            ui,
            row_h,
            self.cached_items.len().div_ceil(cols),
            |ui, range| {
                ui.spacing_mut().item_spacing = Vec2::new(gap, 0.0);
                for r in range {
                    ui.horizontal(|ui| {
                        for item in self.cached_items.iter().skip(r * cols).take(cols) {
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(tile, row_h), Sense::click());
                            let art = Rect::from_min_size(rect.min, Vec2::splat(tile));
                            let rp = ui.painter();
                            match self.thumbs.get(&item.id) {
                                Some(Some(tex)) => {
                                    rp.image(tex.id(), art, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                                }
                                got => {
                                    if got.is_none() {
                                        want.push(item.id.clone());
                                    }
                                    rp.rect_filled(art, self.corner(8.0), p.bg_card);
                                    paint_icon(rp, Rect::from_center_size(art.center(), Vec2::splat(tile * 0.3)), Icon::Album, p.text_muted);
                                }
                            }
                            if resp.hovered() {
                                rp.rect_stroke(art, self.corner(8.0), Stroke::new(1.5, p.ice), egui::StrokeKind::Inside);
                            }
                            let chars = (tile / 7.5) as usize;
                            rp.text(art.left_bottom() + Vec2::new(0.0, 6.0), egui::Align2::LEFT_TOP, truncate_str(&item.title, chars), FontId::new(13.5, fam.clone()), p.text_primary);
                            rp.text(art.left_bottom() + Vec2::new(0.0, 24.0), egui::Align2::LEFT_TOP, truncate_str(&item.subtitle, chars + 2), FontId::new(11.5, fam.clone()), p.text_muted);
                            if resp.clicked() {
                                open = Some((item.id.clone(), item.title.clone()));
                            }
                        }
                    });
                }
            },
        );
        for id in want {
            self.thumbs.insert(id.clone(), None);
            let mut q = self.thumb_q.lock().unwrap();
            q.want.push(id);
            if !q.running {
                q.running = true;
                let (core, queue, ctx) = (Arc::clone(&self.core), Arc::clone(&self.thumb_q), ui.ctx().clone());
                std::thread::spawn(move || {
                    let lib = core.open_lib().ok();
                    loop {
                        // newest first: the ones just scrolled to
                        let Some(id) = ({
                            let mut q = queue.lock().unwrap();
                            let id = q.want.pop();
                            q.running = id.is_some();
                            id
                        }) else {
                            break;
                        };
                        let img = lib
                            .as_ref()
                            .and_then(|l| l.cover_sample(&id))
                            .and_then(|s| decode::art(Path::new(&s)))
                            .and_then(|b| image::load_from_memory(&b).ok())
                            .map(|i| {
                                let t = i.thumbnail(192, 192).to_rgba8();
                                egui::ColorImage::from_rgba_unmultiplied([t.width() as usize, t.height() as usize], t.as_raw())
                            });
                        queue.lock().unwrap().done.push((id, img));
                        ctx.request_repaint();
                    }
                });
            }
        }
        if let Some(x) = open {
            self.nav_stack.push(x);
        }
    }

    /// The bar over a list while songs are picked: play, queue, add to a playlist or delete them all at once.
    fn draw_selection_bar(&mut self, ui: &mut Ui) {
        let p = self.pal();
        let n = self.selected.len();
        let mut done = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("{n} selected")).size(14.0).strong().color(p.text_primary));
            if ui.button("Play").clicked() {
                self.core.notify_user_play();
                self.core.engine.send(Cmd::Queue(self.selected.iter().map(PathBuf::from).collect(), 0));
                done = true;
            }
            if ui.button("Queue").on_hover_text("Add them to the end of the queue").clicked() {
                self.core.notify_user_play();
                for pt in &self.selected {
                    self.core.engine.send(Cmd::Enqueue { path: PathBuf::from(pt), play_next: false });
                }
                self.show_toast(format!("Added {n} to the queue"), None);
                done = true;
            }
            let pls = self.cached_playlists.clone();
            ui.add_enabled_ui(!pls.is_empty(), |ui| {
                ui.menu_button("Add to playlist", |ui| {
                    for (pl, name) in &pls {
                        if ui.button(truncate_str(name, 30)).clicked() {
                            let res = self.core.open_lib().and_then(|l| l.add_to_playlist(Path::new(pl), &self.selected.iter().collect::<Vec<_>>()));
                            match res {
                                Ok(()) => self.show_toast(format!("Added {n} to {}", truncate_str(name, 30)), None),
                                Err(e) => self.show_toast(format!("Could not add: {}", truncate_str(&e, 40)), None),
                            }
                            self.core.bump_rev();
                            done = true;
                            ui.close();
                        }
                    }
                });
            });
            if ui.button("Delete…").clicked() {
                let paths = std::mem::take(&mut self.selected);
                self.ask_delete(paths);
            }
            if ui.button("All").on_hover_text("Select every song in this list").clicked() {
                let all: Vec<String> =
                    self.cached_items.iter().filter(|it| it.playable).filter_map(|it| it.id.split_once(TRACK).map(|(_, pt)| pt.to_string())).collect();
                self.selected = all;
            }
            if ui.button("✕").on_hover_text("Stop selecting").clicked() {
                done = true;
            }
        });
        ui.add_space(4.0);
        if done {
            self.selected.clear();
        }
    }

    /// XMB-style big mode (PSP): categories along one axis, swiped or tapped; their items, large, along the other.
    /// Full-screen visualizer: tap for the next preset, Back to leave.
    fn draw_viz_full(&mut self, ui: &mut Ui, status: &Status, p: &Palette) {
        CentralPanel::default().frame(Frame::NONE.fill(Color32::BLACK)).show(ui, |ui| {
            let rect = ui.max_rect();
            let resp = ui.allocate_rect(rect, Sense::click());
            let bars = if status.state == State::Playing { status.bars } else { [0.0; 12] };
            self.viz.paint(ui, rect, &bars, p.ice);
            if resp.clicked() {
                self.viz.next();
                self.viz_shown = Instant::now();
                self.save_setting("viz_preset", &self.viz.preset.to_string());
            }
            let painter = ui.painter();
            if let Some(e) = self.viz.error() {
                painter.text(rect.center(), egui::Align2::CENTER_CENTER, e, FontId::proportional(14.0), p.text_secondary);
            }
            // the preset and song names, fading out 3 s after a change
            let a = (1.0 - (self.viz_shown.elapsed().as_secs_f32() - 3.0).max(0.0)).clamp(0.0, 1.0);
            if a > 0.0 {
                let c = with_alpha(Color32::WHITE, (a * 220.0) as u8);
                let top = rect.left_top() + Vec2::new(16.0, 16.0 + self.top_inset.max(40.0));
                painter.text(top, egui::Align2::LEFT_TOP, self.viz.name(), FontId::proportional(20.0), c);
                let song = format!("{}  ·  {}", status.tags.title, status.tags.artist);
                painter.text(top + Vec2::new(0.0, 28.0), egui::Align2::LEFT_TOP, song, FontId::proportional(14.0), c);
            }
        });
    }

    fn draw_big(&mut self, ui: &mut Ui, status: &Status) {
        let p = self.pal();
        let mut cats: Vec<(String, String)> = vec![("playing".into(), "Now Playing".into())];
        cats.extend(self.pages.iter().map(|pg| (pg.node().to_string(), title_case(pg.title()))));
        cats.push(("queue".into(), "Queue".into()));
        self.big_cat = self.big_cat.min(cats.len() - 1);
        let full = ui.max_rect();
        let swipe = ui.input(|i| {
            let (from, to) = (i.pointer.press_origin()?, i.pointer.interact_pos()?);
            let d = to - from;
            (i.pointer.any_released() && d.x.abs() > 80.0 && d.x.abs() > d.y.abs() * 2.0).then_some(d.x)
        });
        let mut go = swipe.and_then(|dx| if dx < 0.0 { Some(self.big_cat + 1) } else { self.big_cat.checked_sub(1) });

        // the category axis: the current one large in the middle, its neighbours smaller to each side
        let (strip, _) = ui.allocate_exact_size(Vec2::new(full.width(), 96.0), Sense::hover());
        let gap = (full.width() * 0.4).max(140.0);
        for (i, (_, title)) in cats.iter().enumerate() {
            let off = i as f32 - self.big_cat as f32;
            if off.abs() > 2.5 {
                continue;
            }
            let cur = i == self.big_cat;
            let (size, col) = if cur { (30.0, p.primary) } else { (17.0, p.text_muted) };
            let at = Pos2::new(strip.center().x + off * gap, strip.center().y);
            let r = ui.painter().text(at, egui::Align2::CENTER_CENTER, title, FontId::proportional(size), col);
            if !cur && ui.interact(r.expand(12.0), egui::Id::unique(("big_cat", i)), Sense::click()).clicked() {
                go = Some(i);
            }
        }
        if let Some(i) = go.filter(|&i| i < cats.len() && i != self.big_cat) {
            self.big_cat = i;
            self.big_stack.clear();
        }
        let line = Rect::from_center_size(Pos2::new(strip.center().x, strip.bottom() - 6.0), Vec2::new(60.0, 2.0));
        ui.painter().rect_filled(line, 1.0, p.ice);
        // ✕ painted, not placed: placing it would move the layout back up over the strip
        let close = Rect::from_min_size(Pos2::new(full.right() - 44.0, full.top()), Vec2::splat(40.0));
        ui.painter().text(close.center(), egui::Align2::CENTER_CENTER, "✕", FontId::proportional(20.0), p.text_secondary);
        if ui.interact(close, egui::Id::unique("big_close"), Sense::click()).clicked() {
            self.big = false;
        }
        ui.add_space(8.0);

        let node = cats[self.big_cat].0.clone();
        let big_row = |ui: &mut Ui, title: &str, sub: &str, on: bool| -> bool {
            let (r, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 68.0), Sense::click());
            if on || resp.hovered() {
                ui.painter().rect_filled(r, 10.0, if on { p.bg_elevated } else { p.bg_card });
            }
            let y = if sub.is_empty() { r.center().y } else { r.center().y - 10.0 };
            ui.painter().text(Pos2::new(r.left() + 16.0, y), egui::Align2::LEFT_CENTER, truncate_str(title, 34), FontId::proportional(22.0), if on { p.primary } else { p.text_primary });
            if !sub.is_empty() {
                ui.painter().text(Pos2::new(r.left() + 16.0, r.center().y + 14.0), egui::Align2::LEFT_CENTER, truncate_str(sub, 44), FontId::proportional(14.0), p.text_muted);
            }
            resp.clicked()
        };
        match node.as_str() {
            "playing" => {
                ui.add_space(30.0);
                ui.vertical_centered(|ui| {
                    let title = if status.tags.title.is_empty() { "Nothing playing" } else { &status.tags.title };
                    ui.label(RichText::new(truncate_str(title, 30)).size(32.0).strong().color(p.text_primary));
                    ui.label(RichText::new(truncate_str(&status.tags.artist, 36)).size(20.0).color(p.text_secondary));
                    ui.add_space(8.0);
                    ui.label(RichText::new(format!("{} / {}", fmt_ms(status.pos_ms), fmt_ms(status.dur_ms))).size(16.0).color(p.text_muted));
                    ui.add_space(24.0);
                    ui.horizontal(|ui| {
                        ui.add_space((ui.available_width() - 3.0 * 84.0 - 2.0 * 24.0).max(0.0) / 2.0);
                        ui.spacing_mut().item_spacing.x = 24.0;
                        if icon_button(ui, Icon::Prev, 84.0, p.bg_card, p.primary, 42.0).clicked() {
                            self.core.engine.send(Cmd::Prev);
                        }
                        let playing = status.state == State::Playing;
                        if icon_button(ui, if playing { Icon::Pause } else { Icon::Play }, 84.0, p.bg_elevated, p.primary, 42.0).clicked() {
                            if playing {
                                self.core.engine.send(Cmd::Pause);
                            } else {
                                self.core.notify_user_play();
                                self.core.engine.send(Cmd::Play);
                            }
                        }
                        if icon_button(ui, Icon::Next, 84.0, p.bg_card, p.primary, 42.0).clicked() {
                            self.core.engine.send(Cmd::Next);
                        }
                    });
                });
            }
            "queue" => {
                let q = self.core.engine.queue();
                ScrollArea::vertical().id_salt("big_queue").show(ui, |ui| {
                    for (i, path) in q.iter().enumerate() {
                        let name = path.file_stem().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                        if big_row(ui, &name, "", i == status.index) {
                            self.core.engine.send(Cmd::JumpTo(i));
                        }
                    }
                });
            }
            _ => {
                let open = self.big_stack.last().map_or(node, |(id, _)| id.clone());
                let rev = self.core.db_rev.load(Ordering::Relaxed);
                if self.big_cache.0 != open || self.big_cache.1 != rev {
                    let items = self.core.open_lib().and_then(|l| l.children_with_current(&open, &status.path)).unwrap_or_default();
                    self.big_cache = (open, rev, items);
                }
                let mut clicked: Option<Item> = None;
                if let Some((_, t)) = self.big_stack.last().cloned()
                    && big_row(ui, &format!("‹  {t}"), "", false)
                {
                    self.big_stack.pop();
                }
                let rows = self.big_cache.2.len();
                ScrollArea::vertical().id_salt("big_list").show_rows(ui, 70.0, rows, |ui, range| {
                    for it in &self.big_cache.2[range] {
                        if big_row(ui, &it.title, &it.subtitle, false) {
                            clicked = Some(it.clone());
                        }
                    }
                });
                if let Some(it) = clicked {
                    if it.playable {
                        self.trigger_play_item(&it.id);
                    } else {
                        self.big_stack.push((it.id, it.title));
                    }
                }
            }
        }
    }

    /// The sliding left menu: every screen and library page, and a few tools, a tap away.
    fn draw_drawer(&mut self, ctx: &egui::Context) {
        let t = ctx.animate_bool_with_time(egui::Id::unique("drawer_anim"), self.drawer, if self.animations { 0.18 } else { 0.0 });
        if t <= 0.0 {
            return;
        }
        let p = self.pal();
        let screen = ctx.content_rect();
        let w = (screen.width() * 0.78).min(300.0);
        // the dimmed rest of the screen closes it
        let back = egui::Area::new(egui::Id::unique("drawer_back")).order(egui::Order::Tooltip).fixed_pos(screen.min).show(ctx, |ui| {
            let (r, resp) = ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
            ui.painter().rect_filled(r, 0.0, Color32::from_black_alpha((140.0 * t) as u8));
            resp
        });
        if back.inner.clicked() || back.inner.drag_stopped() && back.inner.drag_delta().x < 0.0 {
            self.drawer = false;
        }
        let mut go: Option<(Tab, Option<LibPage>)> = None;
        let mut tool = "";
        egui::Area::new(egui::Id::unique("drawer")).order(egui::Order::Tooltip).fixed_pos(screen.min + Vec2::new(-w * (1.0 - t), 0.0)).show(ctx, |ui| {
            let r = Rect::from_min_size(ui.cursor().min, Vec2::new(w, screen.height()));
            ui.painter().rect_filled(r, 0.0, p.bg_panel);
            ui.scope_builder(egui::UiBuilder::new().max_rect(r.shrink2(Vec2::new(14.0, 18.0))), |ui| {
                ui.label(RichText::new("Snowbeat").size(20.0).strong().color(p.primary));
                ui.add_space(10.0);
                let item = |ui: &mut Ui, label: &str, on: bool| {
                    let (r, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 42.0), Sense::click());
                    if on || resp.hovered() {
                        ui.painter().rect_filled(r, 8.0, if on { p.bg_elevated } else { p.bg_card });
                    }
                    let col = if on { p.primary } else { p.text_secondary };
                    ui.painter().text(r.left_center() + Vec2::new(12.0, 0.0), egui::Align2::LEFT_CENTER, label, FontId::proportional(15.5), col);
                    resp.clicked()
                };
                if item(ui, "Now Playing", self.tab == Tab::Playing) {
                    go = Some((Tab::Playing, None));
                }
                for pg in self.pages.clone() {
                    if item(ui, &title_case(pg.title()), self.tab == Tab::Library && self.page == pg) {
                        go = Some((Tab::Library, Some(pg)));
                    }
                }
                if item(ui, "Queue", self.tab == Tab::Queue) {
                    go = Some((Tab::Queue, None));
                }
                ui.separator();
                for (label, key) in [("Big mode", "big"), ("Convert / Encode", "convert"), ("Rescan library", "rescan"), ("Settings", "settings")] {
                    if item(ui, label, key == "settings" && self.tab == Tab::Settings) {
                        tool = key;
                    }
                }
            });
        });
        if let Some((tab, page)) = go {
            self.tab = tab;
            if let Some(pg) = page {
                self.page = pg;
                self.nav_stack.clear();
            }
            self.drawer = false;
        }
        match tool {
            "convert" => self.open_converter_screen(),
            "rescan" => self.core.trigger_scan(),
            "settings" => self.tab = Tab::Settings,
            "big" => {
                self.big = true;
                self.big_stack.clear();
            }
            _ => {}
        }
        if !tool.is_empty() {
            self.drawer = false;
        }
    }

    /// Replaces the queue with songs that sound like `seed`, carrying on from `pos_ms` in it.
    fn sonic_radio(&mut self, seed: &str, pos_ms: u64) {
        let list = self.core.open_lib().map(|l| l.sonic_radio(seed, 40)).unwrap_or_default();
        if list.len() < 2 {
            return self.show_toast("Measure songs first: Settings → Library & Tools → Measure songs".to_string(), None);
        }
        self.core.notify_user_play();
        self.core.engine.send(Cmd::Queue(list.iter().map(PathBuf::from).collect(), 0));
        if pos_ms > 0 {
            self.core.engine.send(Cmd::Seek(pos_ms));
        }
        self.show_toast(format!("Songs like this: {} queued", list.len() - 1), None);
    }

    /// What the long-press menu on a song offers, as the user picked in Settings (default: straight to selecting).
    fn press_actions(&mut self) -> Vec<&'static str> {
        let v = self.ensure_lib().and_then(|l| l.get_setting("long_press")).unwrap_or_else(|| "select".into());
        PRESS_ACTIONS.iter().map(|a| a.0).filter(|k| v.split(',').any(|x| x == *k)).collect()
    }

    fn draw_press_menu(&mut self, ctx: &egui::Context) {
        let Some((path, node)) = self.press_menu.take() else { return };
        let actions = self.press_actions();
        let pls = self.cached_playlists.clone();
        let mut chosen: Option<(&str, String)> = None;
        let modal = egui::Modal::new(egui::Id::unique("press_menu")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 48.0).clamp(220.0, 360.0));
            let name = Path::new(&path).file_stem().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            ui.label(RichText::new(truncate_str(&name, 40)).size(15.0).strong());
            ui.add_space(6.0);
            for (k, label) in PRESS_ACTIONS.iter().filter(|a| actions.contains(&a.0)) {
                if *k == "playlist" {
                    ui.add_enabled_ui(!pls.is_empty(), |ui| {
                        ui.menu_button(*label, |ui| {
                            for (pl, name) in &pls {
                                if ui.button(truncate_str(name, 30)).clicked() {
                                    chosen = Some(("playlist", pl.clone()));
                                    ui.close();
                                }
                            }
                        });
                    });
                } else if ui.add_sized([ui.available_width(), 36.0], egui::Button::new(*label)).clicked() {
                    chosen = Some((k, String::new()));
                }
            }
        });
        let Some((k, arg)) = chosen else {
            if !modal.should_close() {
                self.press_menu = Some((path, node));
            }
            return;
        };
        match k {
            "next" | "queue" => {
                self.core.notify_user_play();
                self.core.engine.send(Cmd::Enqueue { path: PathBuf::from(&path), play_next: k == "next" });
                self.show_toast(if k == "next" { "Plays next" } else { "Added to the queue" }.to_string(), None);
            }
            "playlist" => {
                match self.core.open_lib().and_then(|l| l.add_to_playlist(Path::new(&arg), &[&path])) {
                    Ok(()) => self.show_toast("Added to the playlist".to_string(), None),
                    Err(e) => self.show_toast(format!("Could not add: {}", truncate_str(&e, 40)), None),
                }
                self.core.bump_rev();
            }
            "lyrics" => self.open_lyrics_editor(path),
            "radio" => self.sonic_radio(&path, 0),
            "adventure" => {
                let st = self.core.engine.status();
                let list = self.core.open_lib().map(|l| l.sonic_adventure(&st.path, &path, 12)).unwrap_or_default();
                if list.len() < 3 {
                    self.show_toast("Measure songs first: Settings → Library & Tools → Measure songs".to_string(), None);
                } else {
                    self.core.engine.send(Cmd::Queue(list.iter().map(PathBuf::from).collect(), 0));
                    self.core.engine.send(Cmd::Seek(st.pos_ms));
                    self.show_toast(format!("Sonic Adventure: {} songs to get there", list.len()), None);
                }
            }
            "select" => {
                self.selected_node = node;
                self.selected = vec![path];
            }
            "delete" => self.ask_delete(vec![path]),
            _ => {}
        }
    }

    /// Deletes files: Android shows its own confirmation; elsewhere the app asks first.
    fn ask_delete(&mut self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        if self.core.delete_confirmed_by_platform() {
            self.core.delete_files(paths);
        } else {
            self.confirm_delete = Some(paths);
        }
    }

    fn draw_delete_dialog(&mut self, ctx: &egui::Context) {
        let Some(paths) = self.confirm_delete.take() else { return };
        let mut done: Option<bool> = None;
        let modal = egui::Modal::new(egui::Id::unique("delete_dialog")).show(ctx, |ui| {
            ui.set_width(280.0);
            let what = if paths.len() == 1 {
                Path::new(&paths[0]).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()
            } else {
                format!("{} files", paths.len())
            };
            ui.label(RichText::new(format!("Delete {what}?")).size(16.0).strong());
            ui.label("This removes it from the device. It can't be undone.");
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    done = Some(false);
                }
                if ui.button(RichText::new("Delete").color(Color32::from_rgb(230, 90, 90))).clicked() {
                    done = Some(true);
                }
            });
        });
        if modal.should_close() && done.is_none() {
            done = Some(false);
        }
        match done {
            None => self.confirm_delete = Some(paths),
            Some(true) => self.core.delete_files(paths),
            Some(false) => {}
        }
    }

    fn open_lyrics_editor(&mut self, path: String) {
        let text = self
            .ensure_lib()
            .and_then(|l| l.edited_lyrics(&path))
            .or_else(|| player_core::lyrics::raw_text(Path::new(&path)))
            .unwrap_or_default();
        self.lyrics_editor = Some((path, text));
    }

    /// Tag editor for one FLAC or MP3 file; only the fields changed are written.
    fn draw_tag_editor(&mut self, ctx: &egui::Context) {
        use player_core::tagwrite::{Field, TagEdit};
        let Some((path, orig, mut vals)) = self.tag_editor.take() else { return };
        let mut done: Option<bool> = None;
        let modal = egui::Modal::new(egui::Id::unique("tag_editor")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 48.0).clamp(240.0, 460.0));
            let name = Path::new(&path).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            ui.label(RichText::new("Edit tags").size(16.0).strong());
            ui.label(RichText::new(name).size(12.0));
            ScrollArea::vertical().max_height(ctx.content_rect().height() * 0.55).show(ui, |ui| {
                // MusicBrainz (free, no key): only when asked; a pick fills the boxes, Save writes them
                let job = self.mb_lookup.lock().unwrap().clone();
                let searching = matches!(&job, Some((p, None)) if *p == path);
                match job {
                    Some((p, None)) if p == path => {
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new());
                            ui.label("Searching MusicBrainz…");
                        });
                        ctx.request_repaint_after(std::time::Duration::from_millis(200));
                    }
                    Some((p, Some(Ok(found)))) if p == path => {
                        if found.is_empty() {
                            ui.label("MusicBrainz has nothing matching this title and artist.");
                        } else {
                            ui.label(RichText::new("Tap the right one (then Save):").size(12.5));
                        }
                        for m in &found {
                            let len = if m.length_ms > 0 { format!(" · {}:{:02}", m.length_ms / 60_000, m.length_ms / 1000 % 60) } else { String::new() };
                            let year = if m.year > 0 { format!(" ({})", m.year) } else { String::new() };
                            let text = format!("{} · {}\n{}{year}{}{len}", m.title, m.artist, m.album, if m.track > 0 { format!(" #{}", m.track) } else { String::new() });
                            if ui.add(egui::Button::new(RichText::new(text).size(12.5)).wrap()).clicked() {
                                let num = |n: u32| if n == 0 { String::new() } else { n.to_string() };
                                for (i, v) in [(0, m.title.clone()), (1, m.artist.clone()), (2, m.album.clone()), (3, m.album_artist.clone()), (5, num(m.year)), (6, num(m.track))] {
                                    if !v.is_empty() {
                                        vals[i] = v;
                                    }
                                }
                                *self.mb_lookup.lock().unwrap() = None;
                            }
                        }
                    }
                    Some((p, Some(Err(e)))) if p == path => {
                        ui.label(format!("MusicBrainz: {e}"));
                    }
                    _ => {}
                }
                if !searching
                    && ui.button("Look up on MusicBrainz").on_hover_text("Finds this song on musicbrainz.org by title, artist and length").clicked()
                {
                    let dur = self.core.open_lib().ok().and_then(|l| l.track_row(&path)).map_or(0, |r| r.dur_ms);
                    *self.mb_lookup.lock().unwrap() = Some((path.clone(), None));
                    let (job, p, ctx, title, artist) = (self.mb_lookup.clone(), path.clone(), ctx.clone(), vals[0].clone(), vals[1].clone());
                    std::thread::spawn(move || {
                        let answer = player_core::musicbrainz::search(player_core::musicbrainz::MUSICBRAINZ, VERSION, &title, &artist, dur);
                        let mut j = job.lock().unwrap();
                        if j.as_ref().is_some_and(|(q, _)| *q == p) {
                            *j = Some((p, Some(answer)));
                        }
                        ctx.request_repaint();
                    });
                }
                if !searching
                    && !env!("ACOUSTID_KEY").is_empty()
                    && ui.button("Identify by sound (AcoustID)").on_hover_text("For songs with wrong or missing tags: matches the sound itself").clicked()
                {
                    *self.mb_lookup.lock().unwrap() = Some((path.clone(), None));
                    let (job, p, ctx) = (self.mb_lookup.clone(), path.clone(), ctx.clone());
                    std::thread::spawn(move || {
                        let answer = player_core::acoustid::fingerprint(Path::new(&p))
                            .ok_or_else(|| "couldn't read the song (or it's under 10 s)".to_string())
                            .and_then(|(fp, secs)| player_core::acoustid::lookup(player_core::acoustid::API, env!("ACOUSTID_KEY"), &fp, secs).map(|ids| (ids, secs)))
                            .and_then(|(ids, secs)| {
                                let ids: Vec<String> = ids.into_iter().filter(|(_, score)| *score >= 0.5).map(|(id, _)| id).collect();
                                if ids.is_empty() {
                                    return Err("AcoustID doesn't know this recording".into());
                                }
                                player_core::musicbrainz::by_ids(player_core::musicbrainz::MUSICBRAINZ, VERSION, &ids, secs * 1000)
                            });
                        let mut j = job.lock().unwrap();
                        if j.as_ref().is_some_and(|(q, _)| *q == p) {
                            *j = Some((p, Some(answer)));
                        }
                        ctx.request_repaint();
                    });
                }
                for (f, v) in Field::ALL.iter().zip(vals.iter_mut()) {
                    ui.label(RichText::new(f.label()).size(12.5));
                    ui.add(TextEdit::singleline(v).desired_width(f32::INFINITY));
                }
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    done = Some(false);
                }
                if ui.add_enabled(vals != orig, egui::Button::new("Save")).clicked() {
                    done = Some(true);
                }
            });
        });
        if modal.should_close() && done.is_none() {
            done = Some(false);
        }
        if done.is_some() {
            *self.mb_lookup.lock().unwrap() = None;
        }
        match done {
            None => self.tag_editor = Some((path, orig, vals)),
            Some(false) => {}
            Some(true) => {
                let text = Field::ALL.iter().zip(orig.iter().zip(&vals)).filter(|(_, (a, b))| a != b).map(|(f, (_, b))| (*f, b.clone())).collect();
                self.core.write_tags(vec![(PathBuf::from(path), TagEdit { text, ..TagEdit::default() })]);
            }
        }
    }

    /// Smart playlist editor: rules, a name, and the saved ones to load or delete.
    fn draw_smart_editor(&mut self, ctx: &egui::Context) {
        let Some((mut name, mut r)) = self.smart_editor.take() else { return };
        let saved = self.ensure_lib().map(|l| l.smart_lists()).unwrap_or_default();
        let (mut close, mut save, mut delete) = (false, false, None);
        let modal = egui::Modal::new(egui::Id::unique("smart_editor")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 48.0).clamp(240.0, 460.0));
            ui.label(RichText::new("Smart playlist").size(16.0).strong());
            ScrollArea::vertical().max_height(ctx.content_rect().height() * 0.6).show(ui, |ui| {
                if !saved.is_empty() {
                    ui.label(RichText::new("Yours").size(12.5));
                    for (n, rules) in &saved {
                        ui.horizontal_wrapped(|ui| {
                            if ui.button(n).on_hover_text(rules.describe()).clicked() {
                                (name, r) = (n.clone(), rules.clone());
                            }
                            if ui.small_button("Delete").clicked() {
                                delete = Some(n.clone());
                            }
                        });
                    }
                    ui.separator();
                }
                ui.label(RichText::new("Name").size(12.5));
                ui.add(TextEdit::singleline(&mut name).desired_width(f32::INFINITY));
                ui.label(RichText::new("Songs that…  (0 = any)").size(12.5));
                ui.horizontal(|ui| {
                    ui.label("have at least");
                    ui.add(egui::DragValue::new(&mut r.min_stars).range(0..=5));
                    ui.label("stars");
                });
                ui.horizontal(|ui| {
                    let mut on = r.min_score.is_some();
                    ui.checkbox(&mut on, "score at least");
                    let mut v = r.min_score.unwrap_or(3.0);
                    ui.add_enabled(on, egui::DragValue::new(&mut v).range(-10.0..=20.0).speed(0.5));
                    r.min_score = on.then_some(v);
                });
                ui.horizontal(|ui| {
                    ui.label("weren't played in the last");
                    ui.add(egui::DragValue::new(&mut r.unplayed_days).range(0..=3650));
                    ui.label("days");
                });
                ui.horizontal(|ui| {
                    ui.label("were added in the last");
                    ui.add(egui::DragValue::new(&mut r.added_days).range(0..=3650));
                    ui.label("days");
                });
                ui.horizontal(|ui| {
                    ui.label("were played at least");
                    ui.add(egui::DragValue::new(&mut r.min_plays).range(0..=10_000));
                    ui.label("times");
                });
                ui.horizontal(|ui| {
                    ui.label("genre has");
                    ui.add(TextEdit::singleline(&mut r.genre).desired_width(140.0));
                });
                ui.horizontal(|ui| {
                    ui.label("at most");
                    ui.add(egui::DragValue::new(&mut r.limit).range(0..=10_000));
                    ui.label("songs (best score first)");
                });
                ui.label(RichText::new(format!("{} · out-of-season and hidden songs are left out", r.describe())).size(11.5));
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Close").clicked() {
                    close = true;
                }
                if ui.add_enabled(!name.trim().is_empty(), egui::Button::new("Save")).clicked() {
                    save = true;
                }
            });
        });
        if let Some(n) = delete
            && let Some(lib) = self.ensure_lib()
        {
            let _ = lib.set_smart_list(&n, None);
            self.cached_rev = u64::MAX; // re-read the lists
        }
        if save
            && let Some(lib) = self.ensure_lib()
        {
            let n = name.trim().to_string();
            if lib.set_smart_list(&n, Some(&r)).is_ok() {
                self.cached_rev = u64::MAX; // re-read the lists
                self.show_toast(format!("Saved \"{n}\" in Playlists"), None);
            }
            return;
        }
        if !(close || modal.should_close()) {
            self.smart_editor = Some((name, r));
        }
    }

    /// Lyrics editor: plain lines or LRC ([mm:ss.xx]line), saved to the library and as song.lrc when allowed.
    fn draw_lyrics_editor(&mut self, ctx: &egui::Context) {
        let Some((path, mut text)) = self.lyrics_editor.take() else { return };
        let mut done: Option<bool> = None;
        let modal = egui::Modal::new(egui::Id::unique("lyrics_editor")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 48.0).clamp(240.0, 520.0));
            let name = Path::new(&path).file_stem().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            ui.label(RichText::new(format!("Lyrics: {name}")).size(16.0).strong());
            ui.label(RichText::new("One line each. Add [mm:ss.xx] before a line to sync it.").size(12.0));
            // sync while the song plays: each tap stamps the next line with where the song is
            let st = self.core.engine.status();
            if st.path == path {
                ui.horizontal_wrapped(|ui| {
                    let playing = st.state == State::Playing;
                    if ui.button(if playing { "⏸ Pause" } else { "▶ Play" }).clicked() {
                        self.core.engine.send(if playing { Cmd::Pause } else { Cmd::Play });
                    }
                    ui.label(fmt_ms(st.pos_ms));
                    if ui.button("Stamp next line").on_hover_text("Tap as each line starts").clicked()
                        && let Some(t) = player_core::lyrics::stamp_next_line(&text, st.pos_ms)
                    {
                        text = t;
                    }
                    if ui.button("Undo stamp").clicked()
                        && let Some(t) = player_core::lyrics::unstamp_last_line(&text)
                    {
                        text = t;
                    }
                });
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
            // LRCLIB (lrclib.net): only when asked, never on its own
            ui.horizontal_wrapped(|ui| {
                let job = self.lrclib.lock().unwrap().clone();
                match job {
                    Some((p, None)) if p == path => {
                        ui.add(egui::Spinner::new());
                        ui.label("Searching LRCLIB…");
                        ctx.request_repaint_after(std::time::Duration::from_millis(200));
                    }
                    Some((p, Some(answer))) if p == path => {
                        *self.lrclib.lock().unwrap() = None;
                        match answer {
                            Ok(Some(found)) => {
                                text = found;
                                self.show_toast("Lyrics from LRCLIB: check them, then Save", None);
                            }
                            Ok(None) => self.show_toast("LRCLIB has no lyrics for this song", None),
                            Err(e) => self.show_toast(format!("LRCLIB: {e}"), None),
                        }
                    }
                    _ => {
                        if ui
                            .button("Find on the web")
                            .on_hover_text("Looks the song up on LRCLIB (lrclib.net, free); replaces the text here until you Save")
                            .clicked()
                        {
                            let row = self.core.open_lib().ok().and_then(|l| l.track_row(&path));
                            let (artist, title, album, dur) = row.map_or((String::new(), name.clone(), String::new(), 0), |r| (r.artist, if r.title.is_empty() { name.clone() } else { r.title }, r.album, r.dur_ms));
                            *self.lrclib.lock().unwrap() = Some((path.clone(), None));
                            let (job, p, ctx) = (self.lrclib.clone(), path.clone(), ctx.clone());
                            std::thread::spawn(move || {
                                let answer = player_core::lyrics::lrclib(player_core::lyrics::LRCLIB, &artist, &title, &album, dur);
                                *job.lock().unwrap() = Some((p, Some(answer)));
                                ctx.request_repaint();
                            });
                        }
                    }
                }
            });
            ScrollArea::vertical().max_height(ctx.content_rect().height() * 0.5).show(ui, |ui| {
                ui.add(TextEdit::multiline(&mut text).desired_rows(12).desired_width(f32::INFINITY));
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    done = Some(false);
                }
                if ui.button("Save").clicked() {
                    done = Some(true);
                }
            });
        });
        if modal.should_close() && done.is_none() {
            done = Some(false);
        }
        match done {
            None => self.lyrics_editor = Some((path, text)),
            Some(false) => {}
            Some(true) => {
                let res = self.core.open_lib().and_then(|l| l.save_lyrics(&path, &text));
                let msg = match res {
                    Ok(true) => "Lyrics saved (also as a .lrc file)".to_string(),
                    Ok(false) if text.trim().is_empty() => "Edited lyrics removed".to_string(),
                    Ok(false) => "Lyrics saved".to_string(),
                    Err(e) => format!("Could not save lyrics: {e}"),
                };
                self.show_toast(msg, None);
                if path == self.art_requested_path {
                    let parsed = player_core::lyrics::Lyrics::parse(&text);
                    self.lyrics = (!parsed.lines.is_empty()).then_some(parsed);
                    self.lyrics_line = None;
                    self.show_lyrics = self.lyrics.is_some();
                }
            }
        }
    }

    /// New playlist / rename: a name box over the app.
    fn draw_playlist_dialog(&mut self, ctx: &egui::Context) {
        let Some((kind, mut name)) = self.pl_dialog.take() else { return };
        let mut done: Option<bool> = None; // Some(true) = save, Some(false) = cancel
        let title = match &kind {
            PlDialog::New(_) => "New playlist",
            PlDialog::Rename(_) => "Rename playlist",
        };
        let modal = egui::Modal::new(egui::Id::unique("pl_dialog")).show(ctx, |ui| {
            ui.set_width(260.0);
            ui.label(RichText::new(title).size(16.0).strong());
            ui.add_space(6.0);
            let r = ui.add_sized([250.0, 30.0], TextEdit::singleline(&mut name).hint_text("Name"));
            r.request_focus();
            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                done = Some(true);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    done = Some(false);
                }
                if ui.add_enabled(!name.trim().is_empty(), egui::Button::new("Save")).clicked() {
                    done = Some(true);
                }
            });
        });
        if modal.should_close() && done.is_none() {
            done = Some(false);
        }
        match done {
            None => self.pl_dialog = Some((kind, name)),
            Some(false) => {}
            Some(true) => {
                let root = self.core.music_dir.lock().unwrap().clone();
                let res = self.core.open_lib().and_then(|lib| match &kind {
                    PlDialog::New(song) => lib.create_playlist(&root, &name, &[PathBuf::from(song)]).map(|_| format!("Created {}", name.trim())),
                    PlDialog::Rename(pl) => lib.rename_playlist(Path::new(pl), &name).map(|to| {
                        // the open list follows the file
                        let id = format!("playlist\u{1f}{}", to.display());
                        if let Some(top) = self.nav_stack.last_mut() {
                            *top = (id, name.trim().to_string());
                        }
                        format!("Renamed to {}", name.trim())
                    }),
                });
                match res {
                    Ok(msg) => self.show_toast(msg, None),
                    Err(e) => {
                        self.show_toast(truncate_str(&e, 44), None);
                        self.pl_dialog = Some((kind, name)); // keep it open to fix the name
                    }
                }
                self.core.bump_rev();
            }
        }
    }

    fn handle_like(&mut self) {
        let _ = self.core.rate_current(1);
    }

    fn handle_dislike(&mut self) {
        let was_hol = self.cur_stats.is_holiday;
        if let Some((path, _)) = self.core.rate_current(-1)
            && !was_hol
            && !is_holiday_window(now_unix())
        {
            self.show_toast("Track skipped", Some(path));
        }
    }

    fn trigger_play_item(&mut self, id: &str) {
        match self.core.play_item(id) {
            Ok(true) => {}
            Ok(false) => {
                if self.core.scanning.load(Ordering::Relaxed) {
                    self.show_toast("Scanning music folder — try again in a moment", None);
                } else {
                    self.show_toast("No playable tracks found in this list", None);
                }
            }
            Err(e) => {
                self.show_toast(format!("Could not start playback: {}", truncate_str(&e, 44)), None);
            }
        }
    }

    fn effective_top_inset(&self, ctx: &Context) -> f32 {
        let ppp = ctx.pixels_per_point().max(1.0);
        let sys_px = self.core.sys_top_px.load(Ordering::Relaxed);
        let base = if cfg!(target_os = "android") {
            if sys_px > 0 { sys_px as f32 / ppp } else { 36.0 }
        } else {
            0.0
        };
        (base + self.top_inset).max(0.0)
    }

    fn effective_bottom_inset(&self, ctx: &Context) -> f32 {
        let ppp = ctx.pixels_per_point().max(1.0);
        let sys_px = self.core.sys_bottom_px.load(Ordering::Relaxed);
        let base = if cfg!(target_os = "android") {
            if sys_px > 0 {
                (sys_px as f32 / ppp) + 2.0
            } else if !self.core.auto_hide_nav.load(Ordering::Relaxed) {
                40.0
            } else {
                4.0
            }
        } else {
            0.0
        };
        (base + self.bottom_inset).max(0.0)
    }

    fn draw_top_bar(&mut self, ui: &mut Ui) {
        let p = self.pal();
        let eff_top = self.effective_top_inset(ui.ctx());
        if eff_top > 0.5 {
            ui.add_space(eff_top);
        }

        ui.horizontal(|ui| {
            ui.add_space(4.0);
            if self.tab == Tab::Convert {
                if icon_button(ui, Icon::Back, 36.0, Color32::TRANSPARENT, p.primary, 8.0).clicked() {
                    self.tab = self.prev_tab;
                }
                ui.label(RichText::new("Convert / Encode").size(16.5).strong().color(p.text_primary));
            } else if self.tab == Tab::Library && !self.nav_stack.is_empty() && !self.search_open {
                if icon_button(ui, Icon::Back, 36.0, Color32::TRANSPARENT, p.primary, 8.0).clicked() {
                    self.nav_stack.pop();
                }
                let trail = self.nav_stack.last().map(|(_, t)| t.as_str()).unwrap_or("");
                ui.label(RichText::new(truncate_str(trail, 28)).size(16.5).strong().color(p.text_primary));
            } else {
                // ☰: the sliding left menu
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::click());
                for dy in [-6.0, 0.0, 6.0] {
                    let y = r.center().y + dy;
                    ui.painter().line_segment([Pos2::new(r.left() + 9.0, y), Pos2::new(r.right() - 9.0, y)], Stroke::new(2.0, p.text_secondary));
                }
                if resp.on_hover_text("Menu").clicked() {
                    self.drawer = true;
                }
                let scanning = self.core.scanning.load(Ordering::Relaxed);
                let subtitle = if scanning {
                    "Scanning...".to_string()
                } else {
                    match self.tab {
                        Tab::Playing => String::new(),
                        Tab::Library => format!("{} tracks", self.cached_summary.0),
                        Tab::Queue => "Queue".to_string(),
                        Tab::Settings => "Settings".to_string(),
                        Tab::Convert => "Convert / Encode".to_string(),
                    }
                };
                if !subtitle.is_empty() {
                    ui.label(RichText::new(subtitle).size(14.5).color(p.text_muted));
                }
            }

            let mut menu_open_convert = false;
            let mut menu_rescan = false;
            let mut menu_settings = false;

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(2.0);
                let more_resp = icon_button(ui, Icon::More, 36.0, Color32::TRANSPARENT, p.text_secondary, 8.0)
                    .on_hover_text("Menu");
                Popup::menu(&more_resp).show(|ui| {
                    ui.set_min_width(188.0);
                    if ui.button("Convert / Encode...").clicked() {
                        menu_open_convert = true;
                        ui.close();
                    }
                    if ui.button("Rescan Library").clicked() {
                        menu_rescan = true;
                        ui.close();
                    }
                    if self.core.kodi().is_some() && ui.button("Continue on Kodi").clicked() {
                        self.core.continue_on_kodi();
                        ui.close();
                    }
                    // off unless turned on in Settings: Android's switcher also offers casting (Chromecast)
                    if cfg!(target_os = "android")
                        && self.ensure_lib().and_then(|l| l.get_setting("output_switcher")).is_some_and(|v| v == "1")
                        && ui.button("Play on… (output device)").clicked()
                    {
                        self.core.platform_call("showOutputSwitcher", String::new());
                        ui.close();
                    }
                    if self.tab != Tab::Settings && ui.button("Settings").clicked() {
                        menu_settings = true;
                        ui.close();
                    }
                });

                let snow_on = self.snow_mode.is_active();
                if icon_button(
                    ui,
                    Icon::Snow,
                    36.0,
                    Color32::TRANSPARENT,
                    if snow_on { p.ice } else { p.text_muted },
                    8.0,
                )
                .on_hover_text(format!("Snow: {}", self.snow_mode.label()))
                .clicked()
                {
                    self.snow_mode = self.snow_mode.cycle();
                    let val = self.snow_mode.as_str();
                    self.save_setting("snow_mode", val);
                }

                if self.tab == Tab::Library
                    && icon_button(
                        ui,
                        Icon::Search,
                        36.0,
                        Color32::TRANSPARENT,
                        if self.search_open { p.primary } else { p.text_secondary },
                        8.0,
                    )
                    .clicked()
                {
                    self.search_open = !self.search_open;
                    self.search_focus = self.search_open;
                    if !self.search_open {
                        self.search_query.clear();
                    }
                }
            });

            if menu_open_convert {
                self.open_converter_screen();
            } else if menu_rescan {
                self.core.trigger_scan();
            } else if menu_settings {
                self.tab = Tab::Settings;
            }
        });
    }

    fn draw_toast(&mut self, ui: &mut Ui) {
        let Some(t) = &self.toast else { return };
        if Instant::now() > t.until {
            self.toast = None;
            return;
        }
        let p = self.pal();
        let text = t.text.clone();
        let rescue = t.holiday_rescue_path.clone();
        let mut mark_hol = false;
        let mut dismiss = false;

        Frame::NONE
            .fill(p.bg_card)
            .stroke(Stroke::new(1.0, p.hairline))
            .corner_radius(self.corner(8.0))
            .inner_margin(Margin::symmetric(12, 7))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(ui, Icon::Close, 20.0, Color32::TRANSPARENT, p.text_muted, 4.0).clicked() {
                            dismiss = true;
                        }
                        if rescue.is_some()
                            && ui
                                .add(egui::Button::new(RichText::new("Mark Seasonal").size(11.5).color(p.ice)).fill(p.bg_elevated))
                                .clicked()
                        {
                            mark_hol = true;
                        }
                        // a long message wraps in the room the buttons leave instead of widening the dock
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(&text).size(12.5).color(p.text_secondary)).wrap());
                        });
                    });
                });
            });

        if mark_hol
            && let Some(path) = rescue
            && let Ok(lib) = self.core.open_lib()
        {
            let _ = lib.set_holiday_override(&path, Some(true), true);
            self.core.bump_rev();
            self.toast = None;
        } else if dismiss {
            self.toast = None;
        }
    }

    fn draw_mini_player(&mut self, ui: &mut Ui, status: &Status) {
        if status.path.is_empty() || self.tab == Tab::Playing {
            return;
        }
        let p = self.pal();
        let ice = self.active_ice();
        let fam = self.font_family();

        Frame::NONE
            .fill(p.bg_panel)
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                // Razor-thin 2px progress line along top edge (BlackPlayer EX style)
                let frac = if status.dur_ms > 0 {
                    (status.pos_ms as f32 / status.dur_ms as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let bar_w = ui.available_width();
                let (p_rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 2.0), Sense::hover());
                ui.painter().rect_filled(p_rect, 0.0, p.hairline);
                ui.painter().rect_filled(Rect::from_min_size(p_rect.min, Vec2::new(bar_w * frac, 2.0)), 0.0, ice);

                ui.add_space(4.0);
                let mut mini_jump: Option<(String, String)> = None;
                let mut go_now_playing = false;
                let links = self.cur_links.clone();
                ui.horizontal(|ui| {
                    let (thumb_rect, thumb_resp) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::click());
                    let thumb_resp = thumb_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                    draw_cover_art(ui, thumb_rect, self.art.as_ref(), &p, ice, self.corner(6.0));
                    if self.show_visualizer && status.state == State::Playing && !status.bars.is_empty() {
                        // a 6-bar level meter over the bottom of the cover, so the library shows it too
                        let n = 6;
                        let w = thumb_rect.width() / n as f32;
                        for i in 0..n {
                            let lvl = status.bars[i * (status.bars.len() - 1) / (n - 1)];
                            let h = (2.0 + lvl * 18.0).min(20.0);
                            let x = thumb_rect.left() + (i as f32 + 0.5) * w;
                            let r = Rect::from_min_max(Pos2::new(x - 2.0, thumb_rect.bottom() - 3.0 - h), Pos2::new(x + 2.0, thumb_rect.bottom() - 3.0));
                            ui.painter().rect_filled(r, 1.5, with_alpha(Color32::WHITE, 200));
                        }
                    }
                    Self::attach_track_jump_menu(&thumb_resp, &links, &mut mini_jump);
                    if thumb_resp.clicked() {
                        go_now_playing = true;
                    }

                    let title_w = (ui.available_width() - 102.0).max(60.0);
                    let title = if status.tags.title.is_empty() { "Untitled" } else { &status.tags.title };
                    let artist = if status.tags.artist.is_empty() { "Unknown Artist" } else { &status.tags.artist };

                    ui.allocate_ui_with_layout(Vec2::new(title_w, 44.0), Layout::top_down(Align::Min), |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let t_resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(truncate_str(title, 34))
                                        .font(FontId::new(15.0, fam.clone()))
                                        .color(p.text_primary),
                                )
                                .sense(Sense::click()),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        let t_col = if t_resp.hovered() { ice } else { p.text_primary };
                        if t_resp.hovered() {
                            ui.painter().line_segment(
                                [t_resp.rect.left_bottom(), t_resp.rect.right_bottom()],
                                Stroke::new(1.0, with_alpha(t_col, 140)),
                            );
                        }
                        Self::attach_track_jump_menu(&t_resp, &links, &mut mini_jump);
                        if t_resp.clicked() {
                            if let Some((id, name)) = links.primary_group() {
                                if self.tab == Tab::Library && self.nav_stack.last().is_some_and(|(cur, _)| cur == id) {
                                    go_now_playing = true;
                                } else {
                                    mini_jump = Some((id.clone(), name.clone()));
                                }
                            } else {
                                go_now_playing = true;
                            }
                        }

                        let a_resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(truncate_str(artist, 38))
                                        .font(FontId::new(12.8, fam))
                                        .color(p.text_muted),
                                )
                                .sense(Sense::click()),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if a_resp.hovered() {
                            ui.painter().line_segment(
                                [a_resp.rect.left_bottom(), a_resp.rect.right_bottom()],
                                Stroke::new(1.0, with_alpha(ice, 140)),
                            );
                        }
                        Self::attach_track_jump_menu(&a_resp, &links, &mut mini_jump);
                        if a_resp.clicked() {
                            if let Some((id, name)) = &links.artist {
                                mini_jump = Some((id.clone(), name.clone()));
                            } else {
                                go_now_playing = true;
                            }
                        }
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(ui, Icon::Next, 38.0, Color32::TRANSPARENT, p.text_secondary, 8.0).clicked() {
                            self.core.engine.send(Cmd::Next);
                        }
                        let play_ic = if status.state == State::Playing { Icon::Pause } else { Icon::Play };
                        if icon_button(ui, play_ic, 38.0, Color32::TRANSPARENT, p.primary, 8.0).clicked() {
                            if status.state == State::Playing {
                                self.core.engine.send(Cmd::Pause);
                            } else {
                                self.core.notify_user_play();
                                self.core.engine.send(Cmd::Play);
                            }
                        }
                    });
                });
                if let Some((id, name)) = mini_jump {
                    self.open_group(id, name);
                } else if go_now_playing {
                    self.tab = Tab::Playing;
                }
            });
    }

    fn draw_bottom_nav(&mut self, ui: &mut Ui) {
        let p = self.pal();
        let fam = self.font_family();
        let tabs = [
            (Tab::Playing, Icon::Play, "Playing"),
            (Tab::Library, Icon::Album, "Library"),
            (Tab::Queue, Icon::Queue, "Queue"),
            (Tab::Settings, Icon::Settings, "Settings"),
        ];
        let avail_w = ui.available_width();
        let tab_w = (avail_w / tabs.len() as f32).max(56.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for (t, ic, label) in tabs {
                let selected = self.tab == t;
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(tab_w, 52.0), Sense::click());
                if resp.clicked() {
                    self.tab = t;
                }
                let painter = ui.painter();
                let color = if selected {
                    p.primary
                } else if resp.hovered() {
                    p.text_secondary
                } else {
                    p.text_muted
                };
                if selected {
                    let line = Rect::from_center_size(Pos2::new(rect.center().x, rect.top() + 1.0), Vec2::new(28.0, 2.5));
                    painter.rect_filled(line, 1.2, p.ice);
                }
                let ic_rect = Rect::from_center_size(Pos2::new(rect.center().x, rect.top() + 18.0), Vec2::splat(20.0));
                paint_icon(painter, ic_rect, ic, color);
                painter.text(
                    Pos2::new(rect.center().x, rect.bottom() - 6.0),
                    egui::Align2::CENTER_BOTTOM,
                    label,
                    FontId::new(11.8, fam.clone()),
                    color,
                );
            }
        });
        let eff_bot = self.effective_bottom_inset(ui.ctx());
        if eff_bot > 0.5 {
            ui.add_space(eff_bot);
        }
    }

    // =========================================================================
    // TAB 1: NOW PLAYING (Poweramp / BlackPlayer EX Dark Glass)
    // =========================================================================
    fn draw_now_playing(&mut self, ui: &mut Ui, status: &Status) {
        let p = self.pal();
        let ice = self.active_ice();
        let links = self.cur_links.clone();
        let has_track = !status.path.is_empty();
        let mut pending_jump: Option<(String, String)> = None;

        if self.art_background
            && has_track
            && let Some(tex) = self.art.as_ref().and_then(|a| a.blur_tex.as_ref())
        {
            // fill the panel, cropping the square image to its shape
            let r = ui.max_rect();
            let a = (r.width() / r.height()).clamp(0.01, 100.0);
            let uv = if a < 1.0 {
                Rect::from_min_max(Pos2::new(0.5 - a / 2.0, 0.0), Pos2::new(0.5 + a / 2.0, 1.0))
            } else {
                Rect::from_min_max(Pos2::new(0.0, 0.5 - 0.5 / a), Pos2::new(1.0, 0.5 + 0.5 / a))
            };
            let alpha = if self.shown_theme.is_light() { 60 } else { 80 };
            ui.painter().image(tex.id(), r, uv, Color32::from_white_alpha(alpha));
        }

        let avail_w = ui.available_width();
        let avail_h = ui.available_height();
        // landscape (a phone on its side, a car-style screen): cover and controls side by side
        let landscape = avail_w > avail_h * 1.2;
        let art_side = if landscape {
            (avail_h * 0.78).min(avail_w * 0.42).clamp(120.0, 360.0)
        } else {
            // what's left once the other rows (lyrics button, a two-line title, the rating row…) have their room
            let fit = if self.np_rest_h > 0.0 { avail_h - self.np_rest_h - 8.0 } else { avail_h * 0.46 };
            (avail_w * 0.78).min(fit).clamp(160.0, 320.0)
        };

        let mut part = |ui: &mut Ui, which: u8| {
            if which == 0 {
                ui.add_space((avail_h * 0.03).clamp(4.0, 20.0));

                // Square Cover Art: tap when playing to open the Album (or Folder if untagged); right-click/long-press for all groups.
                let (art_rect, art_resp) = ui.allocate_exact_size(Vec2::splat(art_side), Sense::click_and_drag());
                // swipe the cover sideways: left = next track, right = previous
                if has_track
                    && art_resp.drag_stopped()
                    && let Some((from, to)) = ui.input(|i| i.pointer.press_origin().zip(i.pointer.latest_pos()))
                {
                    let d = to - from;
                    if d.x.abs() > 60.0 && d.x.abs() > d.y.abs() * 1.5 {
                        self.core.engine.send(if d.x < 0.0 { Cmd::Next } else { Cmd::Prev });
                    }
                }
                if self.show_lyrics
                    && let Some(ly) = &self.lyrics
                {
                    ui.painter().rect_filled(art_rect, self.corner(10.0), p.bg_card);
                    let pos = (status.pos_ms as i64 + self.lyrics_offset_ms).max(0) as u64;
                    let cur = ly.current(pos);
                    let jump = cur != self.lyrics_line;
                    let mut box_ui = ui.new_child(egui::UiBuilder::new().max_rect(art_rect.shrink(12.0)));
                    ScrollArea::vertical().id_salt("lyrics").auto_shrink([false, false]).show(&mut box_ui, |ui| {
                        ui.vertical_centered(|ui| {
                            for (i, line) in ly.lines.iter().enumerate() {
                                let now = cur == Some(i);
                                let r = if let Some(sung) = ly.sung_len(i, pos).filter(|_| now) {
                                    // word-synced: the words sung so far in the accent, the rest dimmed
                                    let mut job = egui::text::LayoutJob::default();
                                    let font = FontId::proportional(16.5);
                                    let (done, todo) = line.text.split_at(sung.min(line.text.len()));
                                    job.append(done, 0.0, egui::TextFormat::simple(font.clone(), p.primary));
                                    job.append(todo, 0.0, egui::TextFormat::simple(font, p.text_secondary));
                                    job.halign = Align::Center;
                                    ui.add(egui::Label::new(job).wrap())
                                } else {
                                    let text = RichText::new(&line.text).size(if now { 16.5 } else { 14.0 });
                                    let text = if now { text.color(p.primary).strong() } else { text.color(p.text_secondary) };
                                    ui.add(egui::Label::new(text).wrap())
                                };
                                if now && jump {
                                    r.scroll_to_me(Some(Align::Center));
                                }
                            }
                        });
                    });
                    self.lyrics_line = cur;
                    if ly.synced && status.state == State::Playing {
                        let words = cur.is_some_and(|i| !ly.lines[i].words.is_empty());
                        ui.ctx().request_repaint_after(Duration::from_millis(if words { 100 } else { 250 }));
                    }
                } else {
                    draw_cover_art(ui, art_rect, self.art.as_ref(), &p, ice, self.corner(10.0));
                }
                if has_track {
                    if art_resp.hovered() {
                        ui.painter().rect_stroke(
                            art_rect,
                            self.corner(10.0),
                            Stroke::new(1.2, with_alpha(ice, 120)),
                            StrokeKind::Inside,
                        );
                    }
                    Self::attach_track_jump_menu(&art_resp, &links, &mut pending_jump);
                    if art_resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
                        && let Some((id, name)) = links.primary_group()
                    {
                        pending_jump = Some((id.clone(), name.clone()));
                    }
                } else if art_resp.clicked() && status.queue_len == 0 {
                    self.trigger_play_item("shuffle");
                }

                if let Some(synced) = self.lyrics.as_ref().map(|l| l.synced) {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let synced_w = if self.show_lyrics && synced { 150.0 } else { 0.0 };
                        ui.add_space(((ui.available_width() - 70.0 - synced_w) / 2.0).max(0.0));
                        if ui.selectable_label(self.show_lyrics, "Lyrics").clicked() {
                            self.show_lyrics = !self.show_lyrics;
                            self.lyrics_line = None;
                            let v = if self.show_lyrics { "1" } else { "0" };
                            self.save_setting("show_lyrics", v);
                        }
                        if self.show_lyrics && ui.small_button("Edit").clicked() {
                            self.open_lyrics_editor(status.path.clone());
                        }
                        if self.show_lyrics && synced {
                            let mut step = 0;
                            if ui.small_button("−0.5 s").on_hover_text("Lines later").clicked() {
                                step = -500;
                            }
                            ui.label(RichText::new(format!("{:+.1}", self.lyrics_offset_ms as f32 / 1000.0)).size(11.5).color(p.text_muted));
                            if ui.small_button("+0.5 s").on_hover_text("Lines earlier").clicked() {
                                step = 500;
                            }
                            if step != 0 {
                                self.lyrics_offset_ms += step;
                                let v = self.lyrics_offset_ms.to_string();
                                self.save_setting("lyrics_offset_ms", &v);
                            }
                        }
                    });
                }

            } else {
                // the controls' own width (beside the cover in landscape)
                let avail_w = ui.available_width();
                ui.add_space(10.0);

                if self.show_visualizer {
                    // Delicate hairline 24-bar audio level whisper
                    let viz_w = (art_side * 0.84).min(260.0);
                    let (viz_rect, viz_resp) = ui.allocate_exact_size(Vec2::new(viz_w, 15.0), Sense::click());
                    if viz_resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Full-screen visualizer").clicked() {
                        (self.viz_full, self.viz_shown) = (true, Instant::now());
                    }
                    let vp = ui.painter();
                    let n = 24usize;
                    let step = viz_w / n as f32;
                    for i in 0..n {
                        let src = (i as f32 / (n - 1) as f32) * (status.bars.len() - 1) as f32;
                        let i0 = (src.floor() as usize).min(status.bars.len() - 1);
                        let i1 = (i0 + 1).min(status.bars.len() - 1);
                        let frac = src - i0 as f32;
                        let lvl = status.bars[i0] * (1.0 - frac) + status.bars[i1] * frac;
                        let h = if status.state == State::Playing {
                            (1.5 + lvl * 13.5).clamp(1.5, 15.0)
                        } else {
                            1.5
                        };
                        let cx = viz_rect.left() + (i as f32 + 0.5) * step;
                        let bar_r = Rect::from_min_max(Pos2::new(cx - 1.2, viz_rect.bottom() - h), Pos2::new(cx + 1.2, viz_rect.bottom()));
                        vp.rect_filled(bar_r, 1.2, with_alpha(ice, if status.state == State::Playing { 155 } else { 42 }));
                    }
                    ui.add_space(12.0);
                } else {
                    ui.add_space(6.0);
                }

                // Clickable Track Title (opens Album or Folder), Artist (opens Artist), and Album/Folder line
                let title = if !has_track {
                    "No Track Playing"
                } else if status.tags.title.is_empty() {
                    "Untitled"
                } else {
                    &status.tags.title
                };
                let artist = if !has_track {
                    "Select a track or tap play to shuffle"
                } else if status.tags.artist.is_empty() {
                    "Unknown Artist"
                } else {
                    &status.tags.artist
                };

                let title_resp = ui.add(
                    egui::Label::new(RichText::new(truncate_str(title, 38)).size(22.0).strong().color(p.text_primary))
                        .sense(if has_track { Sense::click() } else { Sense::hover() }),
                );
                if has_track {
                    if title_resp.hovered() {
                        ui.painter().line_segment(
                            [title_resp.rect.left_bottom(), title_resp.rect.right_bottom()],
                            Stroke::new(1.0, with_alpha(ice, 165)),
                        );
                    }
                    Self::attach_track_jump_menu(&title_resp, &links, &mut pending_jump);
                    if title_resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
                        && let Some((id, name)) = links.primary_group()
                    {
                        pending_jump = Some((id.clone(), name.clone()));
                    }
                }

                ui.add_space(3.0);
                let artist_target = links.artist.as_ref().or(links.folder.as_ref());
                let artist_resp = ui.add(
                    egui::Label::new(RichText::new(truncate_str(artist, 44)).size(16.0).color(p.text_secondary))
                        .sense(if has_track && artist_target.is_some() { Sense::click() } else { Sense::hover() }),
                );
                if has_track {
                    if artist_resp.hovered() && artist_target.is_some() {
                        ui.painter().line_segment(
                            [artist_resp.rect.left_bottom(), artist_resp.rect.right_bottom()],
                            Stroke::new(1.0, with_alpha(ice, 165)),
                        );
                    }
                    Self::attach_track_jump_menu(&artist_resp, &links, &mut pending_jump);
                    if artist_resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
                        && let Some((id, name)) = artist_target
                    {
                        pending_jump = Some((id.clone(), name.clone()));
                    }
                }

                let fmt_info = if self.show_format {
                    let ext = Path::new(&status.path)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_ascii_uppercase())
                        .unwrap_or_default();
                    let mut f = ext;
                    if let Some(kbps) = kbps(&status.path, status.dur_ms) {
                        f += &format!(" {kbps} kbps");
                    }
                    if status.src_rate > 0 {
                        f += &format!(" {} kHz", khz(status.src_rate));
                    }
                    if let Some(c) = channels_name(status.src_channels) {
                        f += &format!(" {c}");
                    }
                    f.trim().to_string()
                } else {
                    String::new()
                };
                // album (or folder) · genre · format, each part optional; album and genre open their lists
                let mut parts: Vec<(String, Option<(String, String)>)> = Vec::new();
                if let Some((id, n)) = links.album.as_ref().or(links.folder.as_ref()) {
                    parts.push((truncate_str(n, 30), Some((id.clone(), n.clone()))));
                }
                if self.show_genre
                    && let Some((id, n)) = links.genre.as_ref()
                    && !n.is_empty()
                {
                    parts.push((truncate_str(n, 20), Some((id.clone(), n.clone()))));
                }
                if let Some(f) = self.cur_sonic {
                    // tapping it starts "songs like this" radio
                    parts.push((format!("{:.0} BPM {}", f.bpm, player_core::sonic::KEY_NAMES[f.key as usize % 24]), Some((SONIC_RADIO.into(), String::new()))));
                }
                if !fmt_info.is_empty() {
                    parts.push((fmt_info, None));
                }
                if !parts.is_empty() {
                    ui.add_space(3.0);
                    ui.horizontal(|ui| {
                        let chars: usize = parts.iter().map(|(t, _)| t.chars().count() + 5).sum();
                        ui.add_space(((avail_w - chars as f32 * 7.2) * 0.5).max(4.0));
                        ui.spacing_mut().item_spacing.x = 0.0;
                        for (i, (text, target)) in parts.iter().enumerate() {
                            if i > 0 {
                                ui.label(RichText::new("  ·  ").size(12.8).color(p.text_muted));
                            }
                            let Some((id, name)) = target else {
                                ui.label(RichText::new(text).size(12.8).color(p.text_muted));
                                continue;
                            };
                            let r = ui.add(egui::Label::new(RichText::new(text).size(12.8).color(p.text_muted)).sense(Sense::click()));
                            if r.hovered() {
                                ui.painter()
                                    .line_segment([r.rect.left_bottom(), r.rect.right_bottom()], Stroke::new(1.0, with_alpha(ice, 150)));
                            }
                            Self::attach_track_jump_menu(&r, &links, &mut pending_jump);
                            if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                pending_jump = Some((id.clone(), name.clone()));
                            }
                        }
                    });
                }
                if self.show_format {
                    // where it goes: Android's device and Bluetooth codec, our output rate, and a downmix if there is one
                    let mut out = self.core.output_desc.lock().unwrap().clone();
                    if status.rate > 0 && !out.contains("kHz") {
                        out = format!("{out} {} kHz", khz(status.rate)).trim().to_string();
                    }
                    if status.src_channels > 2 {
                        out += " · mixed to stereo";
                    }
                    if !out.is_empty() {
                        ui.vertical_centered(|ui| ui.label(RichText::new(format!("→ {out}")).size(12.0).color(p.text_muted)));
                    }
                }

                ui.add_space(16.0);

                // Custom Minimalist Hairline Seekbar (generous 28pt touch zone)
                let pad_x = 16.0;
                let bar_w = (avail_w - pad_x * 2.0).max(100.0);
                let (seek_rect, seek_resp) = ui.allocate_exact_size(Vec2::new(bar_w, 28.0), Sense::click_and_drag());
                let dur_ms = status.dur_ms.max(1);
                let live_frac = (status.pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);

                if (seek_resp.dragged() || seek_resp.clicked())
                    && let Some(ptr) = seek_resp.interact_pointer_pos()
                {
                    let f = ((ptr.x - seek_rect.left()) / seek_rect.width()).clamp(0.0, 1.0);
                    self.scrub_frac = Some(f);
                    if seek_resp.clicked() {
                        self.core.engine.send(Cmd::Seek((f * dur_ms as f32) as u64));
                        self.scrub_frac = None;
                    }
                }
                if seek_resp.drag_stopped()
                    && let Some(f) = self.scrub_frac.take()
                {
                    self.core.engine.send(Cmd::Seek((f * dur_ms as f32) as u64));
                }

                let shown_frac = self.scrub_frac.unwrap_or(live_frac);
                let sp = ui.painter();
                let cy = seek_rect.center().y;
                let track_r = Rect::from_min_max(Pos2::new(seek_rect.left(), cy - 1.6), Pos2::new(seek_rect.right(), cy + 1.6));
                let fill_x = seek_rect.left() + seek_rect.width() * shown_frac;
                let wave = self.waveform.lock().unwrap();
                if self.show_waveform && wave.0 == status.path && !wave.1.is_empty() {
                    // a thin bar per slice, as tall as that part of the song is loud; played part in the accent colour
                    let n = wave.1.len();
                    let w = seek_rect.width() / n as f32;
                    for (i, &pk) in wave.1.iter().enumerate() {
                        let x = seek_rect.left() + (i as f32 + 0.5) * w;
                        let h = 1.6 + pk.sqrt() * 11.0;
                        let col = if x <= fill_x { p.primary } else { p.hairline };
                        sp.rect_filled(Rect::from_center_size(Pos2::new(x, cy), Vec2::new((w - 1.0).max(1.0), h * 2.0)), 1.0, col);
                    }
                } else {
                    sp.rect_filled(track_r, 1.6, p.hairline);
                    let active_r = Rect::from_min_max(Pos2::new(seek_rect.left(), cy - 1.6), Pos2::new(fill_x, cy + 1.6));
                    sp.rect_filled(active_r, 1.6, p.primary);
                }
                drop(wave);
                let knob_pos = Pos2::new(fill_x, cy);
                if seek_resp.hovered() || seek_resp.dragged() {
                    sp.circle_filled(knob_pos, 10.5, with_alpha(ice, 46));
                    sp.circle_filled(knob_pos, 6.2, p.primary);
                } else {
                    sp.circle_filled(knob_pos, 4.8, p.primary);
                }

                ui.horizontal(|ui| {
                    ui.add_space(pad_x);
                    ui.label(RichText::new(fmt_ms((shown_frac * dur_ms as f32) as u64)).size(12.2).color(p.text_muted));
                    if self.show_seek_buttons && has_track {
                        let step_ms = self.seek_step_secs * 1000;
                        ui.add_space(10.0);
                        if ui.small_button(format!("-{}s", self.seek_step_secs)).clicked() {
                            self.core.engine.send(Cmd::Seek(status.pos_ms.saturating_sub(step_ms)));
                        }
                        if ui.small_button(format!("+{}s", self.seek_step_secs)).clicked() {
                            self.core.engine.send(Cmd::Seek((status.pos_ms + step_ms).min(status.dur_ms)));
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(pad_x);
                        ui.label(RichText::new(fmt_ms(status.dur_ms)).size(12.2).color(p.text_muted));
                        let ch = self.chapters.lock().unwrap();
                        if ch.0 == status.path && ch.1.len() > 1 {
                            // the chapter we're in, and a list to jump to another
                            let cur = ch.1.iter().rposition(|c| c.at_ms <= status.pos_ms).unwrap_or(0);
                            let name = if ch.1[cur].title.is_empty() { format!("Chapter {}", cur + 1) } else { ch.1[cur].title.clone() };
                            ui.menu_button(RichText::new(format!("☰ {}", truncate_str(&name, 24))).size(12.2), |ui| {
                                ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                                    for (i, c) in ch.1.iter().enumerate() {
                                        let t = if c.title.is_empty() { format!("Chapter {}", i + 1) } else { c.title.clone() };
                                        if ui.selectable_label(i == cur, format!("{}  {t}", fmt_ms(c.at_ms))).clicked() {
                                            self.core.engine.send(Cmd::Seek(c.at_ms));
                                            ui.close();
                                        }
                                    }
                                });
                            });
                        }
                    });
                });

                ui.add_space(14.0);

                // Clean Borderless Transport Row: Shuffle | Prev | Play/Pause | Next | Repeat
                ui.horizontal(|ui| {
                    let row_total = 42.0 + 50.0 + 68.0 + 50.0 + 42.0 + 4.0 * 16.0;
                    let left_pad = ((avail_w - row_total) * 0.5).max(4.0);
                    ui.add_space(left_pad);
                    ui.spacing_mut().item_spacing.x = 16.0;

                    if icon_button(ui, Icon::Shuffle, 42.0, Color32::TRANSPARENT, p.text_secondary, 21.0)
                        .on_hover_text("Shuffle")
                        .clicked()
                    {
                        if status.queue_len > 1 {
                            self.core.notify_user_play();
                            self.core.engine.send(Cmd::Reshuffle);
                        } else {
                            self.trigger_play_item("shuffle");
                        }
                    }

                    if icon_button(ui, Icon::Prev, 50.0, Color32::TRANSPARENT, p.primary, 25.0).clicked() {
                        if status.queue_len == 0 {
                            self.trigger_play_item("shuffle");
                        } else {
                            self.core.notify_user_play();
                            self.core.engine.send(Cmd::Prev);
                        }
                    }

                    // Refined translucent crystalline glass Play/Pause button
                    let (p_rect, p_resp) = ui.allocate_exact_size(Vec2::splat(68.0), Sense::click());
                    let pp = ui.painter();
                    let glass_a = if p_resp.is_pointer_button_down_on() {
                        38
                    } else if p_resp.hovered() {
                        26
                    } else {
                        16
                    };
                    let play_cr = if self.ui_style == UiStyle::Deck { 6.0 } else { 34.0 };
                    pp.rect_filled(p_rect, play_cr, with_alpha(p.primary, glass_a));
                    pp.rect_stroke(p_rect, play_cr, Stroke::new(1.2, with_alpha(ice, 95)), StrokeKind::Middle);
                    let play_ic = if status.state == State::Playing { Icon::Pause } else { Icon::Play };
                    paint_icon(pp, p_rect.shrink(17.5), play_ic, p.primary);
                    if p_resp.clicked() {
                        if status.state == State::Playing {
                            self.core.engine.send(Cmd::Pause);
                        } else if status.queue_len == 0 {
                            self.trigger_play_item("shuffle");
                        } else {
                            self.core.notify_user_play();
                            self.core.engine.send(Cmd::Play);
                        }
                    }

                    if icon_button(ui, Icon::Next, 50.0, Color32::TRANSPARENT, p.primary, 25.0).clicked() {
                        if status.queue_len == 0 {
                            self.trigger_play_item("shuffle");
                        } else {
                            self.core.notify_user_play();
                            self.core.engine.send(Cmd::Next);
                        }
                    }

                    let (rep_ic, rep_col) = match status.repeat {
                        Repeat::Off => (Icon::Repeat, p.text_muted),
                        Repeat::All => (Icon::Repeat, ice),
                        Repeat::One => (Icon::RepeatOne, p.primary),
                    };
                    let rep_col = if status.repeat_left > 0 || status.ab_loop.is_some() { ice } else { rep_col };
                    let rep_resp = icon_button(ui, rep_ic, 42.0, Color32::TRANSPARENT, rep_col, 21.0)
                        .on_hover_text(format!("Repeat: {} (long-press for more)", status.repeat.label()));
                    // long-press: repeat this song N more times, and the A–B loop
                    rep_resp.context_menu(|ui| {
                        ui.label(RichText::new("Play this song again").size(12.5).color(p.text_muted));
                        ui.horizontal(|ui| {
                            for n in [1u32, 2, 3, 5] {
                                if ui.selectable_label(status.repeat_left == n, format!("{n}×")).clicked() {
                                    self.core.engine.send(Cmd::RepeatTimes(n));
                                    ui.close();
                                }
                            }
                            if status.repeat_left > 0 && ui.button("Cancel").clicked() {
                                self.core.engine.send(Cmd::RepeatTimes(0));
                                ui.close();
                            }
                        });
                        ui.separator();
                        let fmt = |ms: u64| format!("{}:{:02}", ms / 60_000, ms / 1000 % 60);
                        if let Some((a, b)) = status.ab_loop {
                            ui.label(RichText::new(format!("Looping {} – {}", fmt(a), fmt(b))).size(12.5).color(ice));
                            if ui.button("End A–B loop").clicked() {
                                self.core.engine.send(Cmd::SetAbLoop(None));
                                self.ab_a = None;
                                ui.close();
                            }
                        } else if let Some(a) = self.ab_a {
                            if ui.button(format!("Set B here (A is {})", fmt(a))).clicked() {
                                self.core.engine.send(Cmd::SetAbLoop(Some((a, status.pos_ms))));
                                self.ab_a = None;
                                ui.close();
                            }
                            if ui.button("Cancel").clicked() {
                                self.ab_a = None;
                                ui.close();
                            }
                        } else if status.dur_ms > 0 && ui.button("Set A–B loop: A here").clicked() {
                            self.ab_a = Some(status.pos_ms);
                            ui.close();
                        }
                        ui.separator();
                        if status.dur_ms > 0 && ui.button(format!("Bookmark this spot ({})", fmt(status.pos_ms))).clicked() {
                            if let Some(lib) = self.ensure_lib() {
                                let _ = lib.add_bookmark(&status.path, status.pos_ms);
                            }
                            self.show_toast("Bookmarked: Playlists > Bookmarks", None);
                            ui.close();
                        }
                        // markers saved with the song: it always starts and ends here
                        ui.separator();
                        let (start, end) = self.ensure_lib().map_or((0, 0), |l| l.markers(&status.path));
                        if start > 0 || end > 0 {
                            let e = if end > 0 { fmt(end) } else { "the end".into() };
                            ui.label(RichText::new(format!("This song plays {} – {e}", fmt(start))).size(12.5).color(ice));
                        }
                        let mut marks: Option<(u64, u64)> = None;
                        if ui.button("Always start this song here").clicked() {
                            let pos = status.pos_ms;
                            marks = Some((pos, if end > pos { end } else { 0 }));
                        }
                        if status.pos_ms > start && ui.button("Always end this song here").clicked() {
                            marks = Some((start, status.pos_ms));
                        }
                        if (start > 0 || end > 0) && ui.button("Clear start/end markers").clicked() {
                            marks = Some((0, 0));
                        }
                        if let Some((a, b)) = marks {
                            if let Some(lib) = self.ensure_lib() {
                                let _ = lib.set_markers(&status.path, a, b);
                            }
                            self.core.engine.send(Cmd::SetMarks { path: status.path.clone(), start: a, end: b });
                            ui.close();
                        }
                    });
                    if rep_resp.clicked() {
                        let next_r = status.repeat.cycle();
                        self.core.engine.send(Cmd::SetRepeat(next_r));
                        let s = match next_r {
                            Repeat::Off => "off",
                            Repeat::All => "all",
                            Repeat::One => "one",
                        };
                        self.save_setting("repeat", s);
                    }
                });
                let fmt = |ms: u64| format!("{}:{:02}", ms / 60_000, ms / 1000 % 60);
                let note = match (status.ab_loop, self.ab_a, status.repeat_left) {
                    (Some((a, b)), _, _) => Some(format!("A–B loop {} – {}", fmt(a), fmt(b))),
                    (None, Some(a), _) => Some(format!("A set at {}: long-press repeat to set B", fmt(a))),
                    (None, None, n) if n > 0 => Some(format!("This song plays {n} more time{}", if n == 1 { "" } else { "s" })),
                    _ => None,
                };
                if let Some(note) = note {
                    ui.vertical_centered(|ui| ui.label(RichText::new(note).size(12.0).color(ice)));
                }

                ui.add_space(14.0);

                // Quiet, unlabeled subtle utility icons (ThumbDown | Queue | ThumbUp) — no boxes, no "Keep/Rest" text
                ui.horizontal(|ui| {
                    let util_w = 38.0 * 3.0 + 38.0 * 2.0;
                    ui.add_space(((avail_w - util_w) * 0.5).max(4.0));
                    ui.spacing_mut().item_spacing.x = 38.0;

                    // green / red, on a tinted disc, once the song is liked / disliked; brighter than the queue icon either way
                    let (down_bg, down_fg) = rated(self.cur_stats.dislikes > 0, DISLIKED, p.text_secondary);
                    let (up_bg, up_fg) = rated(self.cur_stats.likes > 0, LIKED, p.text_secondary);
                    if icon_button(ui, Icon::ThumbDown, 38.0, down_bg, down_fg, 19.0).clicked()
                        && !status.path.is_empty()
                    {
                        self.handle_dislike();
                    }

                    if icon_button(ui, Icon::Queue, 38.0, Color32::TRANSPARENT, p.text_muted, 19.0).clicked() {
                        self.tab = Tab::Queue;
                    }

                    if icon_button(ui, Icon::ThumbUp, 38.0, up_bg, up_fg, 19.0).clicked()
                        && !status.path.is_empty()
                    {
                        self.handle_like();
                    }
                });
            }
        };
        if landscape {
            // cover on the left, everything else beside it
            ui.horizontal_top(|ui| {
                let h = ui.available_height();
                ui.allocate_ui_with_layout(Vec2::new(art_side + 24.0, h), Layout::top_down(Align::Center), |ui| part(ui, 0));
                let w = ui.available_width();
                // a short screen can't fit every row beside the cover: the column scrolls
                ui.allocate_ui_with_layout(Vec2::new(w, h), Layout::top_down(Align::Center), |ui| {
                    ScrollArea::vertical().id_salt("np_controls").show(ui, |ui| ui.vertical_centered(|ui| part(ui, 1)));
                });
            });
        } else {
            let top = ui.cursor().top();
            ui.vertical_centered(|ui| {
                part(ui, 0);
                part(ui, 1);
            });
            let rest = ui.cursor().top() - top - art_side;
            if (rest - self.np_rest_h).abs() > 1.0 {
                self.np_rest_h = rest;
                ui.ctx().request_repaint();
            }
        }

        if let Some((id, name)) = pending_jump {
            if id == SONIC_RADIO {
                self.sonic_radio(&status.path, status.pos_ms);
            } else {
                self.open_group(id, name);
            }
        }
    }

    // =========================================================================
    // TAB 2: LIBRARY BROWSER (BlackPlayer EX Underline Tabs + Borderless Rows)
    // =========================================================================
    fn draw_library(&mut self, ui: &mut Ui, status: &Status) {
        let p = self.pal();
        let ice = self.active_ice();
        let fam = self.font_family();

        if self.search_open {
            Frame::NONE
                .fill(p.bg_card)
                .stroke(Stroke::new(1.0, p.hairline))
                .corner_radius(self.corner(6.0))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (sr, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                        paint_icon(ui.painter(), sr, Icon::Search, p.text_muted);
                        let edit_w = (ui.available_width() - 28.0).max(80.0);
                        let r = ui.add_sized(
                            [edit_w, 20.0],
                            TextEdit::singleline(&mut self.search_query)
                                .hint_text("Search tracks, artists, albums...")
                                .frame(Frame::NONE),
                        );
                        if std::mem::take(&mut self.search_focus) {
                            r.request_focus();
                        }
                        if !self.search_query.is_empty()
                            && icon_button(ui, Icon::Close, 18.0, Color32::TRANSPARENT, p.text_muted, 4.0).clicked()
                        {
                            self.search_query.clear();
                        }
                    });
                });
            ui.add_space(6.0);
        } else if self.nav_stack.is_empty() {
            // BlackPlayer EX Clean Uppercase Text Tabs with Razor-Thin 2px Underline Indicator
            ScrollArea::horizontal().id_salt("bp_tabs").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 18.0;
                    for pg in self.pages.clone() {
                        let active = self.page == pg;
                        let font = FontId::new(13.5, fam.clone());
                        let text_w = pg.title().len() as f32 * 8.4 + 8.0;
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(text_w, 34.0), Sense::click());
                        let col = if active {
                            p.primary
                        } else if resp.hovered() {
                            p.text_secondary
                        } else {
                            p.text_muted
                        };
                        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, pg.title(), font, col);
                        if active {
                            let line = Rect::from_min_max(
                                Pos2::new(rect.left() + 2.0, rect.bottom() - 2.0),
                                Pos2::new(rect.right() - 2.0, rect.bottom()),
                            );
                            ui.painter().rect_filled(line, 1.0, ice);
                        }
                        if resp.clicked() && self.page != pg {
                            self.page = pg;
                            self.nav_stack.clear();
                        }
                        if active && std::mem::take(&mut self.page_swiped) {
                            resp.scroll_to_me(None);
                        }
                    }
                });
            });
            let sep_w = ui.available_width();
            let (sep_r, _) = ui.allocate_exact_size(Vec2::new(sep_w, 1.0), Sense::hover());
            ui.painter().rect_filled(sep_r, 0.0, p.hairline);
            ui.add_space(4.0);

            // swipe the list sideways for the next/previous page (not on the A–Z rail at the right edge)
            let list = Rect::from_min_max(ui.cursor().min, ui.max_rect().max - Vec2::new(40.0, 0.0));
            let swipe = ui.input(|i| {
                let (from, to) = (i.pointer.press_origin()?, i.pointer.interact_pos()?);
                let d = to - from;
                (i.pointer.any_released() && list.contains(from) && d.x.abs() > 80.0 && d.x.abs() > d.y.abs() * 2.0).then_some(d.x)
            });
            if let Some(dx) = swipe
                && let Some(at) = self.pages.iter().position(|&pg| pg == self.page)
            {
                let next = if dx < 0.0 { at + 1 } else { at.wrapping_sub(1) };
                if let Some(&pg) = self.pages.get(next) {
                    self.page = pg;
                    self.page_swiped = true;
                }
            }
        }

        let cur_node = self.active_browse_node();
        // an opened .m3u/.m3u8 playlist can be renamed, deleted and edited
        let edit_pl = cur_node
            .strip_prefix("playlist\u{1f}")
            .filter(|pl| [".m3u", ".m3u8"].iter().any(|e| pl.to_ascii_lowercase().ends_with(e)))
            .map(str::to_string);
        // never offered for the whole music folder
        let is_root = cur_node.split_once('\u{1f}').is_some_and(|(_, d)| {
            let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            real(&self.core.music_dir.lock().unwrap()).starts_with(real(Path::new(d)))
        });
        if (cur_node.starts_with("folder\u{1f}") || cur_node.starts_with("dir\u{1f}"))
            && !is_root
            && let Some((_, dir)) = cur_node.split_once('\u{1f}')
        {
            let (mut hide, mut delete) = (false, false);
            ui.horizontal_wrapped(|ui| {
                hide = ui.button(RichText::new("Hide folder").size(12.0).color(p.text_muted)).clicked();
                delete = ui.button(RichText::new("Delete folder…").size(12.0).color(p.text_muted)).clicked();
            });
            if hide && let Ok(lib) = self.core.open_lib() {
                let dir = PathBuf::from(dir);
                if let Err(e) = lib.set_skip_dir(&dir, true) {
                    self.show_toast(format!("Could not hide the folder: {e}"), None);
                } else {
                    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    self.show_toast(format!("Hid {name}. Show it again in Settings → Library & Tools."), None);
                    self.nav_stack.pop();
                    self.core.trigger_scan();
                }
            }
            if delete && let Ok(lib) = self.core.open_lib() {
                // the folder's songs; the system deletes the files, the empty folder stays
                let paths = lib.tracks(&cur_node).map(|t| t.into_iter().map(|t| t.0).collect()).unwrap_or_default();
                self.ask_delete(paths);
            }
        }
        if let Some(pl) = &edit_pl {
            ui.horizontal(|ui| {
                if ui.button("Rename").clicked() {
                    let name = Path::new(pl).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    self.pl_dialog = Some((PlDialog::Rename(pl.clone()), name));
                }
                let confirm = self.pl_confirm_delete.as_deref() == Some(pl.as_str());
                if ui.button(if confirm { "Tap again to delete" } else { "Delete" }).clicked() {
                    if confirm {
                        match self.core.open_lib().and_then(|l| l.delete_playlist(Path::new(pl))) {
                            Ok(()) => {
                                self.nav_stack.pop();
                                self.show_toast("Playlist deleted", None);
                            }
                            Err(e) => self.show_toast(truncate_str(&e, 44), None),
                        }
                        self.pl_confirm_delete = None;
                        self.core.bump_rev();
                    } else {
                        self.pl_confirm_delete = Some(pl.clone());
                    }
                }
                ui.label(RichText::new("Long-press a song to move or remove it").size(11.5).color(p.text_muted));
            });
        }
        if let Some(artist) = cur_node.strip_prefix("artist\u{1f}").or_else(|| cur_node.strip_prefix("artist_all\u{1f}")) {
            let bio = self.core.artist_bio(artist).unwrap_or_default();
            // a texture made once per picture, kept in egui's memory (None: no usable picture)
            let ctx = ui.ctx().clone();
            let texture = |id: egui::Id, load: &dyn Fn() -> Option<Vec<u8>>| {
                ctx.data_mut(|d| d.get_temp::<Option<egui::TextureHandle>>(id)).unwrap_or_else(|| {
                    let tex = load().and_then(|b| image::load_from_memory(&b).ok()).map(|i| {
                        let t = i.thumbnail(320, 320).to_rgba8();
                        let img = egui::ColorImage::from_rgba_unmultiplied([t.width() as usize, t.height() as usize], t.as_raw());
                        ctx.load_texture(format!("artist_photo:{id:?}"), img, TextureOptions::LINEAR)
                    });
                    ctx.data_mut(|d| d.insert_temp(id, tex.clone()));
                    tex
                })
            };
            // the Wikipedia photo, else the cover of one of the artist's songs
            let wiki = self.core.artist_image(artist);
            let photo = match &wiki {
                Some(f) => texture(egui::Id::unique(("artist_photo", f)), &|| std::fs::read(f).ok()),
                None => texture(egui::Id::unique(("artist_cover", artist)), &|| {
                    let song = self.core.open_lib().ok()?.cover_sample(&format!("artist\u{1f}{artist}"))?;
                    decode::art(Path::new(&song))
                }),
            };
            if !bio.is_empty() || photo.is_some() {
                egui::CollapsingHeader::new(RichText::new(format!("About {}", truncate_str(artist, 30))).size(13.0).color(p.text_secondary))
                    .id_salt("artist_bio")
                    .show(ui, |ui| {
                        if let Some(tex) = &photo {
                            ui.add(egui::Image::new(tex).max_size(Vec2::splat(160.0)).corner_radius(8.0));
                        }
                        if !bio.is_empty() {
                            let (text, source) = bio.strip_prefix("W\u{1f}").map_or((bio.as_str(), "Last.fm"), |t| (t, "Wikipedia"));
                            ui.add(egui::Label::new(RichText::new(text).size(12.5).color(p.text_secondary)).wrap());
                            ui.label(RichText::new(format!("From {source} (CC BY-SA)")).size(11.0).color(p.text_muted));
                        }
                        if wiki.is_some() && photo.is_some() {
                            ui.label(RichText::new("Photo from Wikipedia; its licence is on the artist's page there").size(11.0).color(p.text_muted));
                        }
                    });
            }
        }
        let has_playable = self.cached_items.iter().any(|i| i.playable);
        if has_playable && !self.cached_items.is_empty() {
            ui.horizontal(|ui| {
                if ui
                    .add(egui::Button::new(RichText::new("Shuffle").size(12.0).color(p.text_secondary)).fill(Color32::TRANSPARENT))
                    .clicked()
                {
                    match self.core.shuffle_node(&cur_node) {
                        Ok(true) => {}
                        Ok(false) => self.show_toast("No playable tracks in this group", None),
                        Err(e) => self.show_toast(format!("Play failed: {}", truncate_str(&e, 42)), None),
                    }
                }
                if ui
                    .add(egui::Button::new(RichText::new("Play All").size(12.0).color(ice)).fill(Color32::TRANSPARENT))
                    .clicked()
                {
                    self.trigger_play_item(&cur_node);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(format!("{}", self.cached_items.len())).size(11.5).color(p.text_muted));
                });
            });
        }

        if self.cached_items.is_empty() {
            ui.add_space(48.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("Empty").size(15.0).color(p.text_secondary));
                ui.label(RichText::new("Set your music folder in Settings.").size(12.5).color(p.text_muted));
            });
            return;
        }

        // Borderless Flat Virtualized Rows + A-Z Fast-Scroll Alphabet Rail & Floating Big-Letter Indicator
        let row_h = self.row_density.row_height();
        let title_sz = self.row_density.title_size();
        let sub_sz = self.row_density.sub_size();
        let total_rows = self.cached_items.len();
        let is_hidden_view = cur_node == "review";
        let alphabetical = match self.page {
            LibPage::Tracks => self.sort_songs == "title",
            LibPage::Albums => self.sort_albums == "title",
            _ => true,
        };
        let show_az_rail = !self.search_open
            && alphabetical
            && total_rows >= 8
            && ((self.nav_stack.is_empty() && self.page != LibPage::Playlists) || cur_node.starts_with("artist_all"));
        // every other long list gets a draggable fast-scroll thumb (Contacts-style) with the same floating label
        let show_thumb = !show_az_rail && total_rows >= 40;
        let rail_w = if show_az_rail || show_thumb { 24.0 } else { 0.0 };

        if matches!(self.page, LibPage::Albums | LibPage::Folders) && self.nav_stack.is_empty() && !self.search_open {
            let gi = usize::from(self.page == LibPage::Folders);
            ui.horizontal(|ui| {
                for (grid, label) in [(false, "List"), (true, "Grid")] {
                    if ui.selectable_label(self.album_grid[gi] == grid, RichText::new(label).size(12.0)).clicked() && self.album_grid[gi] != grid {
                        self.album_grid[gi] = grid;
                        self.save_setting(["album_grid", "folder_grid"][gi], if grid { "1" } else { "0" });
                    }
                }
                if self.album_grid[gi] {
                    ui.add_space(12.0);
                    for (size, label) in [(110.0, "S"), (150.0, "M"), (210.0, "L")] {
                        if ui.selectable_label(self.grid_size == size, RichText::new(label).size(12.0)).on_hover_text("Cover size").clicked() {
                            self.grid_size = size;
                            self.save_setting("grid_size", &format!("{size}"));
                        }
                    }
                }
            });
            if self.album_grid[gi] {
                return self.draw_album_grid(ui);
            }
        }
        if self.selected_node != cur_node {
            self.selected.clear();
        }
        if !self.selected.is_empty() {
            self.draw_selection_bar(ui);
        }

        let outer_rect = ui.available_rect_before_wrap();
        let rail_rect = Rect::from_min_max(
            Pos2::new((outer_rect.right() - rail_w).max(outer_rect.left()), outer_rect.top()),
            outer_rect.right_bottom(),
        );
        let list_w = (outer_rect.width() - rail_w).max(80.0);

        // Check A-Z scrubber touch/drag BEFORE ScrollArea so jumping happens on the exact same frame!
        let mut jump_scroll_y: Option<f32> = None;
        let mut rail_interacting = false;
        if show_az_rail && rail_rect.height() > 60.0 {
            let rail_resp = ui.interact(rail_rect, ui.scope_id().with("az_fast_rail"), Sense::click_and_drag());
            if (rail_resp.is_pointer_button_down_on() || rail_resp.clicked())
                && let Some(pt) = rail_resp.interact_pointer_pos()
            {
                rail_interacting = true;
                let rel_y = ((pt.y - rail_rect.top()) / rail_rect.height()).clamp(0.0, 0.9999);
                let slot = (rel_y * 27.0) as usize;
                let target_idx = self.nearest_alpha_index(slot);
                if let Some(idx) = target_idx {
                    jump_scroll_y = Some(idx as f32 * row_h);
                }
                self.alpha_hud_char = slot_to_alpha_char(slot);
                self.alpha_hud_until = Some(Instant::now() + Duration::from_millis(900));
                ui.ctx().request_repaint();
            }
        }

        let max_scroll = (total_rows as f32 * row_h - outer_rect.height()).max(1.0);
        if show_thumb && rail_rect.height() > 60.0 {
            let resp = ui.interact(rail_rect, ui.scope_id().with("fast_thumb"), Sense::click_and_drag());
            if (resp.is_pointer_button_down_on() || resp.clicked())
                && let Some(pt) = resp.interact_pointer_pos()
            {
                rail_interacting = true;
                let frac = ((pt.y - rail_rect.top()) / rail_rect.height()).clamp(0.0, 1.0);
                let y = frac * max_scroll;
                jump_scroll_y = Some(y);
                let idx = ((y / row_h) as usize).min(total_rows - 1);
                self.alpha_hud_char = section_char(&self.cached_items[idx].title);
                self.alpha_hud_until = Some(Instant::now() + Duration::from_millis(900));
                ui.ctx().request_repaint();
            }
        }

        let mut clicked_item: Option<Item> = None;
        // (path, play next): tap + plays next, long-press + adds to the end
        let mut enqueue_path: Option<(String, bool)> = None;
        let mut restore_path: Option<String> = None;
        let mut delete_bookmark: Option<i64> = None;
        // playlist edit: (row, -1 up / +1 down / 0 remove)
        let mut pl_edit: Option<(usize, i32)> = None;
        let mut delete_path: Option<String> = None;
        let mut first_visible_idx: usize = 0;
        let mut toggle_sel: Option<String> = None;
        let mut press_menu: Option<String> = None;
        let press = self.press_actions();
        let selecting = !self.selected.is_empty();

        let list_rect = Rect::from_min_size(outer_rect.min, Vec2::new(list_w, outer_rect.height()));
        let scroll_out = ui.scope_builder(egui::UiBuilder::new().max_rect(list_rect), |ui| {
            let mut scroll = ScrollArea::vertical()
                .id_salt("lib_flat_scroll")
                .auto_shrink([false, false]);
            if let Some(y) = jump_scroll_y {
                scroll = scroll.vertical_scroll_offset(y);
            } else if self.scroll_to_playing {
                self.scroll_to_playing = false;
                if !status.path.is_empty()
                    && let Some(pos) = self
                        .cached_items
                        .iter()
                        .position(|it| it.id.split_once(TRACK).is_some_and(|(_, pt)| pt == status.path))
                {
                    scroll = scroll.vertical_scroll_offset(pos.saturating_sub(3) as f32 * row_h);
                }
            }
            scroll.show_rows(ui, row_h, total_rows, |ui, range| {
                first_visible_idx = range.start.min(total_rows.saturating_sub(1));
                ui.spacing_mut().item_spacing.y = 0.0;
                let full_w = ui.available_width();
                for idx in range {
                    let item = &self.cached_items[idx];
                    let item_path = item.id.split_once(TRACK).map(|(_, pt)| pt).unwrap_or("");
                    let is_playing = !status.path.is_empty() && !item_path.is_empty() && item_path == status.path;

                    let (row_rect, row_resp) = ui.allocate_exact_size(Vec2::new(full_w, row_h), Sense::click());
                    let rp = ui.painter();

                    let is_sel = selecting && !item_path.is_empty() && self.selected.iter().any(|s| s == item_path);
                    if is_sel {
                        rp.rect_filled(row_rect, 0.0, with_alpha(ice, 46));
                    }
                    if is_playing {
                        rp.rect_filled(row_rect, 0.0, with_alpha(ice, 18));
                        rp.rect_filled(
                            Rect::from_min_max(row_rect.left_top(), Pos2::new(row_rect.left() + 2.0, row_rect.bottom())),
                            0.0,
                            ice,
                        );
                    } else if row_resp.hovered() {
                        rp.rect_filled(row_rect, 0.0, with_alpha(p.primary, 9));
                    }

                    // Faint hairline divider
                    rp.line_segment(
                        [Pos2::new(row_rect.left() + 36.0, row_rect.bottom()), row_rect.right_bottom()],
                        Stroke::new(1.0, with_alpha(p.hairline, 110)),
                    );

                    // Subtle leading glyph
                    let lead_ic = if item.playable {
                        if is_playing && status.state == State::Playing {
                            Icon::Play
                        } else {
                            Icon::Note
                        }
                    } else if item.id.starts_with("folder") || item.id.starts_with("dir") {
                        Icon::Folder
                    } else if item.id.starts_with("artist") {
                        Icon::Artist
                    } else if item.id.starts_with("playlist")
                        || matches!(item.id.as_str(), "keepers" | "rated" | "shuffle_albums" | "recent" | "recent_albums" | "played" | "most" | "most_month" | "never" | "years" | "composers" | "bookmarks" | "duplicates" | "inbox" | "quiet" | "season" | "review")
                    {
                        Icon::Playlist
                    } else {
                        Icon::Album
                    };
                    let ic_rect = Rect::from_center_size(Pos2::new(row_rect.left() + 18.0, row_rect.center().y), Vec2::splat(18.0));
                    paint_icon(rp, ic_rect, lead_ic, if is_playing { ice } else { p.text_muted });

                    // Title & subtitle
                    let top_pad = (row_h - (title_sz + sub_sz + 5.0)).max(6.0) * 0.5;
                    rp.text(
                        Pos2::new(row_rect.left() + 40.0, row_rect.top() + top_pad),
                        egui::Align2::LEFT_TOP,
                        truncate_str(&item.title, 40),
                        FontId::new(title_sz, fam.clone()),
                        if is_playing { ice } else { p.text_primary },
                    );
                    rp.text(
                        Pos2::new(row_rect.left() + 40.0, row_rect.top() + top_pad + title_sz + 3.0),
                        egui::Align2::LEFT_TOP,
                        truncate_str(&item.subtitle, 46),
                        FontId::new(sub_sz, fam.clone()),
                        p.text_muted,
                    );

                    // Trailing action zone (Play Next `+`, or Restore in Hidden list)
                    let action_rect = Rect::from_center_size(Pos2::new(row_rect.right() - 20.0, row_rect.center().y), Vec2::splat(34.0));
                    let pointer_in_action = row_resp.interact_pointer_pos().is_some_and(|pt| action_rect.contains(pt));
                    if item.playable && !item_path.is_empty() {
                        if is_hidden_view {
                            rp.text(
                                action_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "↺",
                                FontId::new(14.0, fam.clone()),
                                p.ice,
                            );
                        } else if row_resp.hovered() || cfg!(target_os = "android") {
                            paint_icon(rp, action_rect.shrink(7.0), Icon::Plus, p.text_muted);
                        }
                    }

                    if cur_node == "duplicates" && !item_path.is_empty() {
                        row_resp.context_menu(|ui| {
                            if ui.button("Delete this copy…").clicked() {
                                delete_path = Some(item_path.to_string());
                                ui.close();
                            }
                        });
                    }
                    if edit_pl.is_some() {
                        row_resp.context_menu(|ui| {
                            for (label, d) in [("Move up", -1), ("Move down", 1), ("Remove from playlist", 0)] {
                                if ui.button(label).clicked() {
                                    pl_edit = Some((idx, d));
                                    ui.close();
                                }
                            }
                        });
                    }
                    let held_on_action = edit_pl.is_none()
                        && cur_node != "duplicates"
                        && (row_resp.long_touched() || row_resp.secondary_clicked())
                        && ui.ctx().input(|i| i.pointer.interact_pos()).is_some_and(|pt| action_rect.contains(pt));
                    let bookmark_id = item.id.strip_prefix("bm\u{1f}").and_then(|n| n.parse::<i64>().ok());
                    let can_select = item.playable && !item_path.is_empty() && edit_pl.is_none() && cur_node != "duplicates" && bookmark_id.is_none();
                    if can_select && selecting && row_resp.clicked() {
                        toggle_sel = Some(item_path.to_string());
                    } else if can_select && !held_on_action && (row_resp.long_touched() || row_resp.secondary_clicked()) {
                        // the long-press menu, or with only "Select several" in it, start picking several songs
                        if selecting || press == ["select"] {
                            toggle_sel = Some(item_path.to_string());
                        } else if !press.is_empty() {
                            press_menu = Some(item_path.to_string());
                        }
                    } else if held_on_action && item.playable && !item_path.is_empty() && !is_hidden_view {
                        enqueue_path = Some((item_path.to_string(), false));
                    } else if bookmark_id.is_some() && (row_resp.long_touched() || row_resp.secondary_clicked()) {
                        delete_bookmark = bookmark_id; // long-press removes a bookmark
                    } else if row_resp.clicked() {
                        if item.playable && !item_path.is_empty() && pointer_in_action {
                            if is_hidden_view {
                                restore_path = Some(item_path.to_string());
                            } else {
                                enqueue_path = Some((item_path.to_string(), true));
                            }
                        } else {
                            clicked_item = Some(item.clone());
                        }
                    }
                }
            })
        }).inner;

        // Detect normal finger/wheel scrolling and update the floating big-letter indicator (`A`, `B`, `C`...)
        let cur_scroll_y = scroll_out.state.unclamped_offset().y;
        let top_slot = alpha_slot(&self.cached_items[first_visible_idx].title);
        if self.lib_scroll_tracked_node != cur_node {
            self.lib_scroll_tracked_node = cur_node.clone();
            self.last_lib_scroll_y = cur_scroll_y;
        } else if (cur_scroll_y - self.last_lib_scroll_y).abs() > 2.0 {
            self.last_lib_scroll_y = cur_scroll_y;
            if show_az_rail && !rail_interacting {
                self.alpha_hud_char = slot_to_alpha_char(top_slot);
                self.alpha_hud_until = Some(Instant::now() + Duration::from_millis(800));
            } else if show_thumb && !rail_interacting {
                self.alpha_hud_char = section_char(&self.cached_items[first_visible_idx].title);
                self.alpha_hud_until = Some(Instant::now() + Duration::from_millis(800));
            }
        }

        // the fast-scroll thumb: a pill showing where in the list you are; brighter while dragged or scrolling
        if show_thumb && rail_rect.height() > 60.0 {
            let rp = ui.painter();
            let frac = (cur_scroll_y / max_scroll).clamp(0.0, 1.0);
            let thumb_h = 44.0;
            let cy = rail_rect.top() + thumb_h / 2.0 + frac * (rail_rect.height() - thumb_h);
            let active = rail_interacting || self.alpha_hud_until.is_some();
            let w = if active { 10.0 } else { 6.0 };
            rp.rect_filled(
                Rect::from_center_size(Pos2::new(rail_rect.center().x, cy), Vec2::new(w, thumb_h)),
                w / 2.0,
                if active { ice } else { with_alpha(p.text_muted, 140) },
            );
        }

        // Paint Right-Edge A-Z Fast-Scroll Rail (`#`, `A`..`Z`)
        if show_az_rail && rail_rect.height() > 60.0 {
            let rp = ui.painter();
            rp.rect_filled(rail_rect, self.corner(10.0), with_alpha(p.bg_panel, 130));
            let step_h = rail_rect.height() / 27.0;
            let dense = step_h < 12.0;
            let active_slot = if rail_interacting {
                char_to_alpha_slot(self.alpha_hud_char)
            } else {
                top_slot
            };
            for slot in 0..27usize {
                let cy = rail_rect.top() + (slot as f32 + 0.5) * step_h;
                let is_active = slot == active_slot;
                if is_active {
                    let pill = Rect::from_center_size(Pos2::new(rail_rect.center().x, cy), Vec2::new(19.0, step_h.max(14.0)));
                    rp.rect_filled(pill, 7.0, with_alpha(ice, 52));
                }
                if dense && !is_active && slot % 2 == 1 && slot != 26 {
                    rp.circle_filled(Pos2::new(rail_rect.center().x, cy), 1.2, with_alpha(p.text_muted, 95));
                    continue;
                }
                let has_items = self.cached_letter_first_idx[slot].is_some();
                let col = if is_active {
                    ice
                } else if has_items {
                    p.text_secondary
                } else {
                    with_alpha(p.text_muted, 72)
                };
                let ch = slot_to_alpha_char(slot);
                rp.text(
                    Pos2::new(rail_rect.center().x, cy),
                    egui::Align2::CENTER_CENTER,
                    ch.to_string(),
                    FontId::new(if is_active { 11.5 } else { 10.0 }, fam.clone()),
                    col,
                );
            }
        }

        // Paint Floating Frosted-Glass Big-Letter Badge (`A`, `B`, `C`...) during list scrolling or A-Z scrubbing
        if (show_az_rail || show_thumb)
            && let Some(until) = self.alpha_hud_until
        {
            let now = Instant::now();
            if now < until {
                let rem = (until - now).as_secs_f32();
                let fade = (rem / 0.24).clamp(0.0, 1.0);
                let hud_painter = ui.ctx().layer_painter(egui::LayerId::new(
                    egui::Order::Foreground,
                    Id::NULL.with("az_floating_badge"),
                ));
                let badge_rect = Rect::from_center_size(outer_rect.center(), Vec2::splat(74.0));
                let cr = self.corner(16.0);
                hud_painter.rect_filled(badge_rect, cr, with_alpha(p.bg_elevated, (238.0 * fade) as u8));
                hud_painter.rect_stroke(
                    badge_rect,
                    cr,
                    Stroke::new(1.5, with_alpha(ice, (195.0 * fade) as u8)),
                    StrokeKind::Middle,
                );
                hud_painter.text(
                    badge_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    self.alpha_hud_char.to_string(),
                    FontId::new(34.0, fam),
                    with_alpha(p.primary, (250.0 * fade) as u8),
                );
                ui.ctx().request_repaint_after(Duration::from_millis(24));
            } else {
                self.alpha_hud_until = None;
            }
        }

        if let (Some((row, d)), Some(pl)) = (pl_edit, &edit_pl)
            && let Ok(lib) = self.core.open_lib()
        {
            let pl = Path::new(pl);
            if let Ok(mut paths) = lib.playlist_paths(pl)
                && row < paths.len()
            {
                match d {
                    0 => {
                        paths.remove(row);
                    }
                    _ => {
                        let to = row as i64 + d as i64;
                        if (0..paths.len() as i64).contains(&to) {
                            paths.swap(row, to as usize);
                        }
                    }
                }
                if let Err(e) = lib.save_playlist(pl, &paths) {
                    self.show_toast(truncate_str(&e, 44), None);
                }
                self.core.bump_rev();
            }
        }
        if let Some(path) = delete_path {
            self.ask_delete(vec![path]);
        }
        if let Some(pt) = press_menu {
            self.press_menu = Some((pt, cur_node.clone()));
        }
        if let Some(pt) = toggle_sel {
            self.selected_node = cur_node.clone();
            match self.selected.iter().position(|s| *s == pt) {
                Some(i) => {
                    self.selected.remove(i);
                }
                None => self.selected.push(pt),
            }
        }
        if let Some(id) = delete_bookmark
            && let Ok(lib) = self.core.open_lib()
        {
            let _ = lib.delete_bookmark(id);
            self.core.bump_rev();
            self.show_toast("Bookmark removed", None);
        }
        if let Some(pt) = restore_path
            && let Ok(lib) = self.core.open_lib()
        {
            let _ = lib.rate(&pt, 0);
            self.core.bump_rev();
        }
        if let Some((pt, play_next)) = enqueue_path {
            self.core.notify_user_play();
            self.core.engine.send(Cmd::Enqueue {
                path: PathBuf::from(&pt),
                play_next,
            });
            self.show_toast(if play_next { "Queued next" } else { "Added to the end of the queue" }, None);
        }
        if let Some(item) = clicked_item {
            if item.playable {
                self.trigger_play_item(&item.id);
            } else {
                self.search_open = false;
                self.search_query.clear();
                if item.id == "duplicates" {
                    self.core.hash_duplicates_job();
                }
                if item.id == "smart_edit" {
                    self.smart_editor = Some((String::new(), player_core::library::SmartRules::default()));
                    return;
                }
                self.nav_stack.push((item.id, item.title));
            }
        }
    }

    fn nearest_alpha_index(&self, slot: usize) -> Option<usize> {
        let s = slot.min(26);
        if let Some(i) = self.cached_letter_first_idx[s] {
            return Some(i);
        }
        for dist in 1..27 {
            if s >= dist
                && let Some(i) = self.cached_letter_first_idx[s - dist]
            {
                return Some(i);
            }
            if s + dist < 27
                && let Some(i) = self.cached_letter_first_idx[s + dist]
            {
                return Some(i);
            }
        }
        None
    }

    // =========================================================================
    // TAB 3: QUEUE VIEW (Borderless Minimalist)
    // =========================================================================
    /// Save the queue under a name, or switch to a saved one; the queue being left is saved back with its place.
    fn saved_queues_menu(&mut self, ui: &mut Ui, status: &Status) {
        ui.set_min_width(220.0);
        let Ok(lib) = self.core.open_lib() else { return };
        let save_current = |lib: &Library, name: &str| {
            let paths = self.core.engine.queue();
            if !paths.is_empty() {
                let _ = lib.save_queue(name, &paths, status.index, status.pos_ms);
            }
        };
        let mut switch_to = None;
        for (name, n) in lib.saved_queues() {
            ui.horizontal(|ui| {
                let here = self.active_saved_queue.as_deref() == Some(name.as_str());
                if ui.selectable_label(here, format!("{name}  ·  {n}")).clicked() && !here {
                    switch_to = Some(name.clone());
                }
                if ui.small_button("✕").on_hover_text("Forget this saved queue").clicked() {
                    let _ = lib.delete_saved_queue(&name);
                    if here {
                        self.active_saved_queue = None;
                    }
                }
            });
        }
        if let Some(name) = switch_to
            && let Some((paths, idx, pos)) = lib.load_queue(&name)
        {
            // shortcut: "still the same queue" = same first song; a queue started since then isn't saved over it
            if let Some(cur) = &self.active_saved_queue
                && lib.load_queue(cur).and_then(|q| q.0.first().cloned()) == self.core.engine.queue().first().cloned()
            {
                save_current(&lib, cur);
            }
            self.core.notify_user_play();
            self.core.engine.send(Cmd::Queue(paths, idx));
            if pos > 0 {
                self.core.engine.send(Cmd::Seek(pos));
            }
            self.active_saved_queue = Some(name);
            ui.close();
        }
        if status.queue_len > 0 {
            ui.separator();
            ui.horizontal(|ui| {
                ui.add(TextEdit::singleline(&mut self.saved_queue_name).hint_text("Save this queue as…").desired_width(150.0));
                let name = self.saved_queue_name.trim().to_string();
                if ui.add_enabled(!name.is_empty(), egui::Button::new("Save")).clicked() {
                    save_current(&lib, &name);
                    self.active_saved_queue = Some(name);
                    self.saved_queue_name.clear();
                    ui.close();
                }
            });
        }
    }

    fn draw_queue(&mut self, ui: &mut Ui, status: &Status) {
        let p = self.pal();
        let ice = self.active_ice();
        let fam = self.font_family();

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(if status.queue_len == 0 {
                    "Empty".to_string()
                } else {
                    let min = self.cached_queue_ms / 60_000;
                    let total = if min >= 60 { format!("{} h {} min", min / 60, min % 60) } else { format!("{min} min") };
                    format!("{} / {} · {total}", status.index + 1, status.queue_len)
                })
                .size(13.5)
                .color(p.text_secondary),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // a menu closes at any tap inside it: this one has a field to type a name in
                egui::containers::menu::MenuButton::new(RichText::new("Saved").size(12.0).color(p.text_muted))
                    .config(egui::containers::menu::MenuConfig::new().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside))
                    .ui(ui, |ui| self.saved_queues_menu(ui, status));
                if status.queue_len > 0
                    && ui
                        .add(egui::Button::new(RichText::new("Clear").size(12.0).color(p.text_muted)).fill(Color32::TRANSPARENT))
                        .clicked()
                {
                    self.core.engine.send(Cmd::Queue(Vec::new(), 0));
                }
                if status.has_previous
                    && ui
                        .add(egui::Button::new(RichText::new("Previous").size(12.0).color(p.text_muted)).fill(Color32::TRANSPARENT))
                        .on_hover_text("Back to the queue before this one")
                        .clicked()
                {
                    self.core.notify_user_play();
                    self.core.engine.send(Cmd::RestorePrevious);
                }
                if status.queue_len > 1
                    && ui
                        .add(egui::Button::new(RichText::new("Shuffle").size(12.0).color(ice)).fill(Color32::TRANSPARENT))
                        .clicked()
                {
                    self.core.engine.send(Cmd::Reshuffle);
                }
            });
        });

        let sep_w = ui.available_width();
        let (sep_r, _) = ui.allocate_exact_size(Vec2::new(sep_w, 1.0), Sense::hover());
        ui.painter().rect_filled(sep_r, 0.0, p.hairline);

        if self.cached_queue_rows.is_empty() {
            ui.add_space(48.0);
            ui.vertical_centered(|ui| {
                if ui
                    .add(egui::Button::new(RichText::new("Shuffle All Tracks").size(13.5).color(p.primary)).fill(p.bg_card))
                    .clicked()
                {
                    self.trigger_play_item("shuffle");
                }
            });
            return;
        }

        let row_h = self.row_density.row_height();
        let title_sz = self.row_density.title_size();
        let sub_sz = self.row_density.sub_size();
        let total = self.cached_queue_rows.len();
        let mut jump_to: Option<usize> = None;
        let mut remove_at: Option<usize> = None;

        ScrollArea::vertical()
            .id_salt("queue_flat_scroll")
            .auto_shrink([false, false])
            .show_rows(ui, row_h, total, |ui, range| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let full_w = ui.available_width();
                for idx in range {
                    let (_, title, artist) = &self.cached_queue_rows[idx];
                    let current = idx == status.index;
                    let (row_rect, row_resp) = ui.allocate_exact_size(Vec2::new(full_w, row_h), Sense::click());
                    // the number column is the drag handle; dragging anywhere else still scrolls
                    let handle_rect = Rect::from_min_size(row_rect.min, Vec2::new(40.0, row_h));
                    let handle = ui.interact(handle_rect, ui.scope_id().with(("queue_handle", idx)), Sense::drag());
                    if handle.drag_started() {
                        self.queue_drag = Some((idx, idx));
                    }
                    if let Some((from, _)) = self.queue_drag
                        && ui.ctx().pointer_interact_pos().is_some_and(|pt| pt.y >= row_rect.top() && pt.y < row_rect.bottom())
                    {
                        self.queue_drag = Some((from, idx));
                    }
                    let rp = ui.painter();
                    if let Some((from, to)) = self.queue_drag {
                        if idx == from {
                            rp.rect_filled(row_rect, 0.0, with_alpha(p.primary, 22));
                        }
                        if idx == to && to != from {
                            let y = if to > from { row_rect.bottom() - 1.0 } else { row_rect.top() + 1.0 };
                            rp.line_segment([Pos2::new(row_rect.left(), y), Pos2::new(row_rect.right(), y)], Stroke::new(2.0, ice));
                        }
                    }

                    if current {
                        rp.rect_filled(row_rect, 0.0, with_alpha(ice, 18));
                        rp.rect_filled(
                            Rect::from_min_max(row_rect.left_top(), Pos2::new(row_rect.left() + 2.0, row_rect.bottom())),
                            0.0,
                            ice,
                        );
                    } else if row_resp.hovered() {
                        rp.rect_filled(row_rect, 0.0, with_alpha(p.primary, 9));
                    }
                    rp.line_segment(
                        [Pos2::new(row_rect.left() + 40.0, row_rect.bottom()), row_rect.right_bottom()],
                        Stroke::new(1.0, with_alpha(p.hairline, 110)),
                    );

                    rp.text(
                        Pos2::new(row_rect.left() + 19.0, row_rect.center().y),
                        egui::Align2::CENTER_CENTER,
                        format!("{}", idx + 1),
                        FontId::new(12.5, fam.clone()),
                        if current { ice } else { p.text_muted },
                    );
                    let top_pad = (row_h - (title_sz + sub_sz + 5.0)).max(6.0) * 0.5;
                    rp.text(
                        Pos2::new(row_rect.left() + 42.0, row_rect.top() + top_pad),
                        egui::Align2::LEFT_TOP,
                        truncate_str(title, 42),
                        FontId::new(title_sz, fam.clone()),
                        if current { ice } else { p.text_primary },
                    );
                    rp.text(
                        Pos2::new(row_rect.left() + 42.0, row_rect.top() + top_pad + title_sz + 3.0),
                        egui::Align2::LEFT_TOP,
                        truncate_str(if artist.is_empty() { "Unknown Artist" } else { artist }, 46),
                        FontId::new(sub_sz, fam.clone()),
                        p.text_muted,
                    );

                    let del_rect = Rect::from_center_size(Pos2::new(row_rect.right() - 22.0, row_rect.center().y), Vec2::splat(32.0));
                    if row_resp.hovered() || cfg!(target_os = "android") {
                        paint_icon(rp, del_rect.shrink(7.0), Icon::Close, p.text_muted);
                    }
                    if row_resp.clicked() {
                        if row_resp.interact_pointer_pos().is_some_and(|pt| del_rect.contains(pt)) {
                            remove_at = Some(idx);
                        } else {
                            jump_to = Some(idx);
                        }
                    }
                }
            });

        if let Some((from, to)) = self.queue_drag
            && !ui.input(|i| i.pointer.any_down())
        {
            self.queue_drag = None;
            if from != to {
                self.core.engine.send(Cmd::Move { from, to });
            }
        }
        if let Some(i) = jump_to {
            self.core.notify_user_play();
            self.core.engine.send(Cmd::JumpTo(i));
        }
        if let Some(i) = remove_at {
            self.core.engine.send(Cmd::RemoveAt(i));
        }
    }

    // =========================================================================
    // TAB 5: SETTINGS & THEMES
    // =========================================================================
    /// Version, and updating from the project's GitHub releases (only when asked).
    fn draw_updates(&mut self, ui: &mut Ui) {
        const PAGE: &str = "https://github.com/Tom-Neverwinter/snowbeat/releases";
        let android = cfg!(target_os = "android");
        let suffix = if android { "-arm64.apk" } else { "-windows-x64.exe" };
        ui.label(format!("Snowbeat {VERSION}"));
        let job = self.update.lock().unwrap().clone();
        let ctx = ui.ctx().clone();
        let start = |me: &Self, download: Option<player_core::update::Release>| {
            *me.update.lock().unwrap() = if download.is_some() { UpdateJob::Downloading(0, 0) } else { UpdateJob::Checking };
            let (state, core, ctx) = (me.update.clone(), me.core.clone(), ctx.clone());
            std::thread::Builder::new()
                .name("update".into())
                .spawn(move || {
                    let set = |j: UpdateJob| {
                        *state.lock().unwrap() = j;
                        ctx.request_repaint();
                    };
                    match download {
                        None => set(match player_core::update::latest(player_core::update::RELEASES, suffix) {
                            Ok(Some(r)) if player_core::update::is_newer(&r.version, VERSION) => UpdateJob::Found(r),
                            Ok(_) => UpdateJob::UpToDate,
                            Err(e) => UpdateJob::Failed(e),
                        }),
                        Some(r) => {
                            let dest = core.db_path.with_file_name("update.apk");
                            let mut last = std::time::Instant::now();
                            let res = player_core::update::download(&r, &dest, |d, t| {
                                if last.elapsed().as_millis() > 200 {
                                    last = std::time::Instant::now();
                                    set(UpdateJob::Downloading(d, t));
                                }
                            });
                            set(match res {
                                Ok(()) if core.platform_call("installUpdate", dest.to_string_lossy().into_owned()) => UpdateJob::Installing,
                                Ok(()) => UpdateJob::Failed("installing isn't available here".into()),
                                Err(e) => UpdateJob::Failed(e),
                            });
                        }
                    }
                })
                .ok();
        };
        match job {
            UpdateJob::Idle => {
                if ui.button("Check for updates").on_hover_text("Asks GitHub for the newest Snowbeat release").clicked() {
                    start(self, None);
                }
            }
            UpdateJob::Checking => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new());
                    ui.label("Checking GitHub…");
                });
            }
            UpdateJob::UpToDate => {
                ui.label("You have the newest version.");
                if ui.button("Check again").clicked() {
                    start(self, None);
                }
            }
            UpdateJob::Found(r) => {
                ui.label(format!("Snowbeat {} is out ({:.1} MB).", r.version, r.size as f64 / 1e6));
                ui.horizontal_wrapped(|ui| {
                    if android && ui.button("Download and install").on_hover_text("Android asks you to confirm before it installs").clicked() {
                        start(self, Some(r.clone()));
                    }
                    if ui.button("Release notes").clicked() {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(format!("{PAGE}/tag/v{}", r.version)));
                    }
                });
            }
            UpdateJob::Downloading(d, t) => {
                let frac = if t > 0 { d as f32 / t as f32 } else { 0.0 };
                ui.add(egui::ProgressBar::new(frac).text(format!("Downloading… {:.1} MB", d as f64 / 1e6)));
            }
            UpdateJob::Installing => {
                ui.label("Downloaded and checked. Android will ask you to confirm the update; Snowbeat restarts after it.");
                if ui.button("Done").clicked() {
                    *self.update.lock().unwrap() = UpdateJob::Idle;
                }
            }
            UpdateJob::Failed(e) => {
                ui.label(format!("Update failed: {e}"));
                if ui.button("Try again").clicked() {
                    start(self, None);
                }
            }
        }
    }

    fn draw_settings(&mut self, ui: &mut Ui, status: &Status) {
        let p = self.pal();
        let ice = self.active_ice();
        let card_cr = self.corner(8.0);
        let fam = self.font_family();

        ScrollArea::vertical().id_salt("settings_scroll").auto_shrink([false, false]).show(ui, |ui| {
            // long labels beside buttons wrap instead of widening every card past the screen edge
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            // the keyboard covered the box being typed in: bring it up into view
            // (once per focus, so scrolling away by hand isn't undone)
            if let Some((id, ime)) = self.last_ime
                && self.ime_scrolled != Some(id)
                && ui.memory(|m| m.has_focus(id))
                && !ui.clip_rect().contains_rect(ime.rect)
            {
                self.ime_scrolled = Some(id);
                ui.scroll_to_rect(ime.rect, Some(egui::Align::Center));
            }
            // -----------------------------------------------------------------
            // 1. DISPLAY, SCALING & THEME
            // -----------------------------------------------------------------
            let mut commit_scale: Option<f32> = None;
            let mut picked_theme: Option<AppTheme> = None;
            let mut picked_style: Option<UiStyle> = None;
            let mut picked_density: Option<RowDensity> = None;
            let mut toggled_tint: Option<bool> = None;
            let mut toggled_viz: Option<bool> = None;
            let mut toggled_seek_btns: Option<bool> = None;
            let mut toggled_auto_hide_nav: Option<bool> = None;
            let mut new_top: Option<f32> = None;
            let mut new_bot: Option<f32> = None;
            let mut reset_insets = false;

            settings_fold(ui, &p, card_cr, "Display & Scale", |ui| {
                // Manage Pages: which library pages show, and their order
                ui.label(RichText::new("Library pages").size(13.0).strong());
                let mut pages = self.pages.clone();
                let mut changed = false;
                let hidden: Vec<LibPage> = LIB_PAGES.into_iter().filter(|pg| !pages.contains(pg)).collect();
                for (i, pg) in pages.clone().iter().chain(&hidden).enumerate() {
                    ui.horizontal(|ui| {
                        let mut on = i < pages.len();
                        if ui.checkbox(&mut on, title_case(pg.title())).changed() {
                            if on {
                                pages.push(*pg);
                            } else if pages.len() > 1 {
                                pages.retain(|x| x != pg);
                            }
                            changed = true;
                        }
                        if i < pages.len() {
                            if ui.add_enabled(i > 0, egui::Button::new("⬆")).clicked() {
                                pages.swap(i, i - 1);
                                changed = true;
                            }
                            if ui.add_enabled(i + 1 < pages.len(), egui::Button::new("⬇")).clicked() {
                                pages.swap(i, i + 1);
                                changed = true;
                            }
                        }
                    });
                }
                if changed {
                    let v: Vec<&str> = pages.iter().map(|pg| pg.node()).collect();
                    self.save_setting("lib_pages", &v.join(","));
                    if !pages.contains(&self.page) {
                        self.page = pages[0];
                    }
                    self.pages = pages;
                }
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Open on:").size(13.5).color(p.text_secondary));
                    let cur = self.ensure_lib().and_then(|l| l.get_setting("start_page")).unwrap_or_default();
                    let mut opts = vec![("playing", "Now Playing".to_string()), ("queue", "Queue".to_string())];
                    opts.extend(LIB_PAGES.iter().map(|pg| (pg.node(), title_case(pg.title()))));
                    for (v, lbl) in opts {
                        if ui.selectable_label(cur == v || (cur.is_empty() && v == "playing"), lbl).clicked() {
                            self.save_setting("start_page", v);
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Screen rotation:").size(13.5).color(p.text_secondary));
                    let cur = self.ensure_lib().and_then(|l| l.get_setting("rotation")).unwrap_or_default();
                    for (v, lbl) in [("", "Follow the phone"), ("portrait", "Portrait"), ("landscape", "Landscape")] {
                        if ui.selectable_label(cur == v, lbl).clicked() {
                            self.save_setting("rotation", v);
                            self.core.platform_call("setRotation", v.to_string());
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Keep screen on:").size(13.5).color(p.text_secondary));
                    for (v, lbl) in [("0", "Off"), ("playing", "While playing"), ("1", "Always")] {
                        if ui.selectable_label(self.keep_screen == v, lbl).clicked() {
                            self.keep_screen = v.into();
                            self.save_setting("keep_screen", v);
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Now Playing shows:").size(13.5).color(p.text_secondary));
                    let mut g = self.show_genre;
                    if ui.checkbox(&mut g, "Genre").changed() {
                        self.show_genre = g;
                        self.save_setting("show_genre", if g { "1" } else { "0" });
                    }
                    let mut f = self.show_format;
                    if ui.checkbox(&mut f, "Format & output (codec, kbps, kHz, channels; Bluetooth codec)").changed() {
                        self.show_format = f;
                        if f {
                            // Android only tells apps the Bluetooth codec with the "Nearby devices" permission
                            self.core.platform_call("requestBluetooth", String::new());
                        }
                        self.save_setting("show_format", if f { "1" } else { "0" });
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Text font:").size(13.0).color(p.text_secondary));
                    let choices = std::iter::once("").chain(fonts::CHOICES.iter().map(|c| c.0).filter(|n| fonts::choice_path(n).is_some()));
                    for name in choices.collect::<Vec<_>>() {
                        let label = if name.is_empty() { "Standard" } else { name };
                        if ui.selectable_label(self.font_choice == name, label).clicked() {
                            self.font_choice = name.to_string();
                            self.save_setting("font", name);
                        }
                    }
                });
                if ui.checkbox(&mut self.art_background, "Blurred cover behind Now Playing").changed() {
                    let v = if self.art_background { "1" } else { "0" };
                    self.save_setting("art_background", v);
                }
                let mut folder_first = player_core::decode::FOLDER_ART_FIRST.load(Ordering::Relaxed);
                if ui.checkbox(&mut folder_first, "Prefer the folder's cover image (cover.jpg) over art inside the file").changed() {
                    player_core::decode::FOLDER_ART_FIRST.store(folder_first, Ordering::Relaxed);
                    self.save_setting("art_folder_first", if folder_first { "1" } else { "0" });
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("UI Scale:").size(13.5).color(p.text_secondary));
                    for &(val, lbl) in &[(1.00f32, "100%"), (1.15, "115%"), (1.25, "125%"), (1.40, "140%")] {
                        if ui.selectable_label((self.ui_scale - val).abs() < 0.03, lbl).clicked() {
                            commit_scale = Some(val);
                        }
                    }
                });
                let mut pct = (self.ui_scale * 100.0).round();
                let s_resp = guarded(ui, &mut pct, false, |ui, v| ui.add(egui::Slider::new(v, 85.0..=160.0).step_by(5.0).suffix("%")));
                if s_resp.drag_stopped() || (!s_resp.dragged() && s_resp.changed()) {
                    commit_scale = Some((pct / 100.0).clamp(0.85, 1.60));
                }

                ui.add_space(6.0);
                if ui.checkbox(&mut self.follow_system, "Follow the phone's dark mode (Daylight by day, this theme at night)").changed() {
                    let v = if self.follow_system { "1" } else { "0" };
                    self.save_setting("theme_follow", v);
                }
                let avail = ui.available_width();
                let cols = if avail > 520.0 { 4 } else { 2 };
                let tile_w = ((avail - (cols as f32 - 1.0) * 8.0) / cols as f32).max(105.0);
                for row_themes in ALL_THEMES.chunks(cols) {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        for &th in row_themes {
                            let tp = th.palette();
                            let sel = th == self.theme;
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(tile_w, 42.0), Sense::click());
                            let painter = ui.painter();
                            painter.rect_filled(rect, self.corner(6.0), tp.bg_card);
                            painter.rect_stroke(
                                rect,
                                self.corner(6.0),
                                Stroke::new(if sel { 1.6 } else { 1.0 }, if sel { tp.ice } else { tp.hairline }),
                                StrokeKind::Middle,
                            );
                            painter.circle_filled(Pos2::new(rect.left() + 14.0, rect.center().y), 4.5, tp.primary);
                            painter.circle_filled(Pos2::new(rect.left() + 27.0, rect.center().y), 4.5, tp.ice);
                            painter.text(
                                Pos2::new(rect.left() + 40.0, rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                th.label(),
                                FontId::new(13.0, fam.clone()),
                                tp.text_primary,
                            );
                            if resp.clicked() {
                                picked_theme = Some(th);
                            }
                        }
                    });
                }

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Font:").size(13.0).color(p.text_secondary));
                    for st in [UiStyle::Modern, UiStyle::Deck] {
                        if ui.selectable_label(self.ui_style == st, st.label()).clicked() {
                            picked_style = Some(st);
                        }
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Row Size:").size(13.0).color(p.text_secondary));
                    for d in [RowDensity::Compact, RowDensity::Comfortable, RowDensity::Large] {
                        if ui.selectable_label(self.row_density == d, d.label()).clicked() {
                            picked_density = Some(d);
                        }
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Accent:").size(13.0).color(p.text_secondary));
                    let cur = theme::ACCENT.load(Ordering::Relaxed);
                    if ui.selectable_label(cur == 0, "Theme's own").clicked() {
                        theme::ACCENT.store(0, Ordering::Relaxed);
                        self.save_setting("accent", "");
                    }
                    for (name, c) in theme::ACCENTS {
                        let v = u32::from_be_bytes([c.r(), c.g(), c.b(), 0xff]);
                        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
                        ui.painter().circle_filled(rect.center(), 10.0, c);
                        if cur == v {
                            ui.painter().circle_stroke(rect.center(), 12.5, Stroke::new(2.0, p.text_primary));
                        }
                        if resp.on_hover_text(name).clicked() {
                            theme::ACCENT.store(v, Ordering::Relaxed);
                            self.save_setting("accent", &format!("{v:08x}"));
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Skin:").size(13.0).color(p.text_secondary));
                    let (name, n) = { let s = theme::SKIN.read().unwrap(); (s.0.clone(), s.1.len()) };
                    ui.label(if n == 0 { "None".to_string() } else if name.is_empty() { format!("{n} colours") } else { name });
                    if ui
                        .small_button("Load skin file…")
                        .on_hover_text("A text file of  key = #RRGGBB  lines: bg_base, bg_panel, bg_card, bg_elevated, hairline, text_primary, text_secondary, text_muted, primary, ice (and name = …)")
                        .clicked()
                        && !self.core.platform_call("pickText", "skin".into())
                    {
                        // desktop: the file next to the music
                        let f = self.core.music_dir.lock().unwrap().join("skin.txt");
                        match std::fs::read_to_string(&f) {
                            Ok(t) => self.core.load_skin("skin.txt", &t),
                            Err(e) => self.show_toast(format!("Put it at {} ({e})", f.display()), None),
                        }
                    }
                    if n > 0 && ui.small_button("Off").clicked() {
                        theme::set_skin("");
                        self.save_setting("skin", "");
                    }
                });
                let mut tint = self.album_tint;
                if ui.checkbox(&mut tint, "Match accent to embedded cover art").changed() {
                    toggled_tint = Some(tint);
                }
                let mut viz = self.show_visualizer;
                if ui.checkbox(&mut viz, "Show audio level meter on Now Playing").changed() {
                    toggled_viz = Some(viz);
                }
                let mut sb = self.show_seek_buttons;
                if ui.checkbox(&mut sb, "Show -/+ seek step buttons on Now Playing").changed() {
                    toggled_seek_btns = Some(sb);
                }
                if ui
                    .checkbox(&mut self.show_waveform, "Waveform seekbar")
                    .on_hover_text("Draws the song's loud and quiet parts on the seekbar; reads each song once more in the background")
                    .changed()
                {
                    let v = if self.show_waveform { "1" } else { "0" };
                    self.save_setting("waveform", v);
                    self.art_requested_path = "\0waveform".into(); // work it out for the playing song now
                }
                if ui.checkbox(&mut self.animations, "Page animations").on_hover_text("Pages fade and slide in when you change them").changed() {
                    self.save_setting("animations", if self.animations { "1" } else { "0" });
                }
                if cfg!(target_os = "android") {
                    let mut ah = self.core.auto_hide_nav.load(Ordering::Relaxed);
                    if ui
                        .checkbox(&mut ah, "Auto-hide Android bottom navigation buttons (swipe edge to peek)")
                        .changed()
                    {
                        toggled_auto_hide_nav = Some(ah);
                    }
                }

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Top offset").size(12.5).color(p.text_muted));
                    ui.end_row();
                    if guarded(ui, &mut self.top_inset, false, |ui, v| ui.add(egui::Slider::new(v, -20.0..=40.0).suffix(" pt"))).changed() {
                        new_top = Some(self.top_inset);
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Bottom offset").size(12.5).color(p.text_muted));
                    ui.end_row();
                    if guarded(ui, &mut self.bottom_inset, false, |ui, v| ui.add(egui::Slider::new(v, -12.0..=48.0).suffix(" pt"))).changed() {
                        new_bot = Some(self.bottom_inset);
                    }
                    if ui.small_button("Reset").clicked() {
                        reset_insets = true;
                    }
                });
            });

            if let Some(sc) = commit_scale {
                self.ui_scale = sc;
                self.save_setting("ui_scale", &format!("{sc:.2}"));
            }
            if let Some(th) = picked_theme {
                self.theme = th;
                self.save_setting("theme", th.id());
            }
            if let Some(st) = picked_style {
                self.ui_style = st;
                self.save_setting("ui_style", st.as_str());
            }
            if let Some(rd) = picked_density {
                self.row_density = rd;
                self.save_setting("row_density", rd.as_str());
            }
            if let Some(tint) = toggled_tint {
                self.album_tint = tint;
                self.save_setting("album_tint", if tint { "1" } else { "0" });
            }
            if let Some(viz) = toggled_viz {
                self.show_visualizer = viz;
                self.save_setting("show_visualizer", if viz { "1" } else { "0" });
            }
            if let Some(sb) = toggled_seek_btns {
                self.show_seek_buttons = sb;
                self.save_setting("show_seek_buttons", if sb { "1" } else { "0" });
            }
            if let Some(ah) = toggled_auto_hide_nav {
                self.core.auto_hide_nav.store(ah, Ordering::Relaxed);
                self.save_setting("auto_hide_nav", if ah { "1" } else { "0" });
            }
            if reset_insets {
                self.top_inset = 0.0;
                self.bottom_inset = 0.0;
                new_top = Some(0.0);
                new_bot = Some(0.0);
            }
            if let Some(t) = new_top {
                self.save_setting("extra_top_inset", &format!("{t:.0}"));
            }
            if let Some(b) = new_bot {
                self.save_setting("extra_bottom_inset", &format!("{b:.0}"));
            }

            ui.add_space(10.0);

            // -----------------------------------------------------------------
            // 2. AUDIO & PLAYBACK ENGINE
            // -----------------------------------------------------------------
            let mut new_rg_mode: Option<ReplayGainMode> = None;
            let mut new_clip: Option<bool> = None;
            let mut new_preamp: Option<f32> = None;
            let mut new_untagged: Option<f32> = None;
            let mut new_xfade_ms: Option<u32> = None;
            let mut new_gapless: Option<bool> = None;
            let mut new_skip_silence: Option<bool> = None;
            let mut new_fade: Option<bool> = None;
            let mut new_step: Option<u64> = None;
            let mut new_resume: Option<bool> = None;
            let mut new_noisy: Option<bool> = None;

            settings_fold(ui, &p, card_cr, "Audio & Playback", |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("MIDI SoundFont:").size(13.0).color(p.text_secondary));
                    let name = self.ensure_lib().and_then(|l| l.get_setting("soundfont_name")).unwrap_or_default();
                    ui.label(RichText::new(if name.is_empty() { "none (MIDI songs are skipped)" } else { &name }).size(13.0).color(p.text_primary));
                    if ui.small_button("Choose…").on_hover_text("A .sf2 file; the app keeps its own copy").clicked()
                        && !self.core.platform_call("pickSoundFont", String::new())
                    {
                        // desktop: a SoundFont next to the music, or in the Music folder
                        let d = self.core.music_dir.lock().unwrap().clone();
                        let found = std::fs::read_dir(d)
                            .ok()
                            .and_then(|r| r.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("sf2"))));
                        match found {
                            Some(f) => {
                                let n = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                self.core.set_soundfont(Some(f), &n);
                            }
                            None => self.show_toast("Put a .sf2 file in your music folder", None),
                        }
                    }
                    if !name.is_empty() && ui.small_button("Off").clicked() {
                        self.core.set_soundfont(None, "");
                    }
                });
                // Bluetooth codec through Shizuku (#167): Android keeps this in Developer options, out of apps' reach
                let mut shizuku = self.ensure_lib().and_then(|l| l.get_setting("shizuku")).is_some_and(|v| v == "1");
                if cfg!(target_os = "android")
                    && ui
                        .checkbox(&mut shizuku, "Bluetooth codec through Shizuku")
                        .on_hover_text("Choose the codec your headphones or car use (LDAC, AAC…) from here. Needs the free Shizuku app, started; Snowbeat asks for its access once.")
                        .changed()
                {
                    self.save_setting("shizuku", if shizuku { "1" } else { "0" });
                }
                if cfg!(target_os = "android") && shizuku {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Codec:").size(13.0).color(p.text_secondary));
                        for (label, args) in [("Which?", ""), ("SBC", "0"), ("AAC", "1"), ("aptX", "2"), ("aptX HD", "3"), ("LDAC 990", "4 1000"), ("LDAC 660", "4 1001"), ("LDAC 330", "4 1002"), ("LDAC auto", "4 1003")] {
                            if ui.small_button(label).clicked() {
                                self.core.platform_call("btCodec", args.to_string());
                            }
                        }
                    });
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Plug-ins:").size(13.0).color(p.text_secondary));
                    let dir = self.core.plugin_dir.clone();
                    let here: Vec<_> = player_core::plugin::loaded().into_iter().filter(|(_, _, f)| f.exists()).collect();
                    if here.is_empty() {
                        ui.label(RichText::new("none").size(13.0).color(p.text_primary));
                    }
                    for (name, exts, file) in here {
                        ui.label(RichText::new(format!("{name} ({})", exts.iter().map(|e| format!(".{e}")).collect::<Vec<_>>().join(" "))).size(13.0).color(p.text_primary));
                        if ui.small_button("Remove").clicked() {
                            self.core.remove_plugin(&file);
                        }
                    }
                    if ui
                        .small_button("Add…")
                        .on_hover_text("A decoder plug-in (.so, .dll) for more formats. It runs inside Snowbeat with all its rights (your files, network, microphone): only add one you trust.")
                        .clicked()
                        && !self.core.platform_call("pickPlugin", String::new())
                    {
                        // desktop: loads what's in the plug-ins folder
                        let _ = std::fs::create_dir_all(&dir);
                        let found = player_core::plugin::load_dir(&dir);
                        let ok = found.iter().filter(|(_, r)| r.is_ok()).count();
                        let msg = if found.is_empty() { format!("Put the plug-in in {} and tap Add again", dir.display()) } else { format!("{ok} of {} plug-ins in {} loaded", found.len(), dir.display()) };
                        self.show_toast(msg, None);
                        if ok > 0 {
                            self.core.trigger_scan();
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Sleep timer:").size(13.0).color(p.text_secondary));
                    let left = self.core.sleep_remaining();
                    let end_of_track = status.stop_after_current;
                    if ui.selectable_label(left.is_none() && !end_of_track && status.stop_after_songs == 0, "Off").clicked() {
                        self.core.set_sleep_timer(None);
                        self.core.engine.send(Cmd::StopAfterCurrent(false));
                    }
                    for min in [15u64, 30, 45, 60] {
                        if ui.button(format!("{min}m")).clicked() {
                            self.core.engine.send(Cmd::StopAfterCurrent(false));
                            self.core.set_sleep_timer(Some(Duration::from_secs(min * 60)));
                        }
                    }
                    let end_of_track = end_of_track && status.stop_after_songs == 0;
                    if ui.selectable_label(end_of_track, "End of track").clicked() {
                        self.core.set_sleep_timer(None);
                        self.core.engine.send(Cmd::StopAfterCurrent(true));
                    }
                    for n in [2u32, 3, 5] {
                        if ui.button(format!("{n} songs")).clicked() {
                            self.core.set_sleep_timer(None);
                            self.core.engine.send(Cmd::StopAfterSongs(n));
                        }
                    }
                    if status.stop_after_songs > 0 {
                        let n = status.stop_after_songs + 1;
                        ui.label(RichText::new(format!("stops after {n} more songs")).size(13.0).color(p.primary));
                    }
                    if let Some(left) = left {
                        if ui.button("+5m").clicked() {
                            self.core.set_sleep_timer(Some(left + Duration::from_secs(300)));
                        }
                        let s = left.as_secs();
                        ui.label(RichText::new(format!("{}:{:02} left", s / 60, s % 60)).size(13.0).color(p.primary));
                        ui.ctx().request_repaint_after(Duration::from_secs(1));
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Crossfade:").size(13.0).color(p.text_secondary));
                    for &(ms, lbl) in &[
                        (0u32, "Off"),
                        (2000, "2s"),
                        (4000, "4s"),
                        (6000, "6s"),
                        (8000, "8s"),
                        (12000, "12s"),
                    ] {
                        let sel = if ms == 0 {
                            status.crossfade_ms < 500
                        } else {
                            status.crossfade_ms.abs_diff(ms) < 250
                        };
                        if ui.selectable_label(sel, lbl).clicked() {
                            new_xfade_ms = Some(ms);
                        }
                    }
                });
                if status.crossfade_ms >= 500 {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Crossfade style:").size(13.0).color(p.text_secondary));
                        let cur = player_core::engine::CROSSFADE_STYLE.load(Ordering::Relaxed);
                        for (i, lbl) in player_core::engine::CROSSFADE_STYLES.iter().enumerate() {
                            if ui.selectable_label(cur as usize == i, *lbl).clicked() {
                                player_core::engine::CROSSFADE_STYLE.store(i as u8, Ordering::Relaxed);
                                self.save_setting("crossfade_style", &i.to_string());
                            }
                        }
                    });
                    let mut beat = player_core::engine::BEAT_MATCH.load(Ordering::Relaxed);
                    if ui
                        .checkbox(&mut beat, "Beat-matched: line up the beats when the tempos are close (fades of 4 s or more)")
                        .changed()
                    {
                        player_core::engine::BEAT_MATCH.store(beat, Ordering::Relaxed);
                        self.save_setting("beat_match", if beat { "1" } else { "0" });
                    }
                }
                let mut xfade_s = if status.crossfade_ms < 500 {
                    0.0f32
                } else {
                    status.crossfade_ms as f32 / 1000.0
                };
                if guarded(ui, &mut xfade_s, false, |ui, v| {
                    ui.add(
                        egui::Slider::new(v, 0.0..=12.0)
                            .step_by(0.5)
                            .custom_formatter(|v, _| if v < 0.4 { "Off".to_string() } else { format!("{v:.1} s") }),
                    )
                })
                .changed()
                {
                    new_xfade_ms = Some(if xfade_s < 0.5 { 0 } else { (xfade_s * 1000.0).round() as u32 });
                }

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("ReplayGain:").size(13.0).color(p.text_secondary));
                    for m in [
                        ReplayGainMode::Off,
                        ReplayGainMode::Auto,
                        ReplayGainMode::Track,
                        ReplayGainMode::Album,
                    ] {
                        if ui.selectable_label(status.rg_mode == m, m.label()).clicked() {
                            new_rg_mode = Some(m);
                        }
                    }
                });

                if status.replay_gain {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Files without ReplayGain tags:").size(13.0).color(p.text_secondary));
                        ui.end_row();
                        let mut db = status.untagged_db;
                        if guarded(ui, &mut db, false, |ui, v| ui.add(egui::Slider::new(v, -12.0..=6.0).step_by(0.5).suffix(" dB"))).changed() {
                            new_untagged = Some(db);
                        }
                    });
                    let busy = self.core.scanning.load(Ordering::Relaxed);
                    if ui
                        .add_enabled(!busy, egui::Button::new("Measure their loudness"))
                        .on_hover_text("Decodes each untagged song once (slow; best while charging) and uses its measured gain instead")
                        .clicked()
                    {
                        self.core.trigger_loudness_scan();
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Preamp:").size(13.0).color(p.text_secondary));
                    ui.end_row();
                    let mut db = status.preamp_db;
                    if guarded(ui, &mut db, false, |ui, v| ui.add(egui::Slider::new(v, -12.0..=6.0).step_by(0.5).suffix(" dB"))).changed()
                    {
                        new_preamp = Some(db);
                    }
                    if db.abs() > 0.05 && ui.small_button("0 dB").clicked() {
                        new_preamp = Some(0.0);
                    }
                });
                if !status.path.is_empty() {
                    ui.label(
                        RichText::new(format!("Active output gain: {:+.1} dB", status.applied_gain_db))
                            .size(11.8)
                            .color(ice),
                    );
                }

                let mut clip = status.prevent_clipping;
                if ui.checkbox(&mut clip, "Prevent clipping (ReplayGain peak limiter)").changed() {
                    new_clip = Some(clip);
                }
                let mut gap = status.gapless;
                if ui.checkbox(&mut gap, "Gapless album playback").changed() {
                    new_gapless = Some(gap);
                }
                let mut own = self.ensure_lib().and_then(|l| l.get_setting("own_resampler")).is_some_and(|v| v == "1");
                if ui
                    .checkbox(&mut own, "Resample in the app (no gap between songs at different sample rates)")
                    .on_hover_text("Keeps one 48 kHz output and converts each song with a high-quality filter, instead of reopening the output at every song's rate")
                    .changed()
                {
                    self.core.engine.send(Cmd::SetOwnResampler(own));
                    self.save_setting("own_resampler", if own { "1" } else { "0" });
                }
                let mut comp = self.core.engine.compress();
                if ui
                    .add_enabled(
                        !self.core.car_profile_active.load(Ordering::Relaxed),
                        egui::Checkbox::new(&mut comp, "Compression: bring quiet parts up (for noisy places)"),
                    )
                    .changed()
                {
                    self.core.engine.set_compress(comp);
                    self.save_setting("compress", if comp { "1" } else { "0" });
                }
                if cfg!(target_os = "android") {
                    let mut car = self.ensure_lib().and_then(|l| l.get_setting("car_profile")).is_some_and(|v| v == "1");
                    let active = self.core.car_profile_active.load(Ordering::Relaxed);
                    let label = format!(
                        "Car profile with Android Auto: road-noise EQ and compression{}",
                        if active { " (on now)" } else { "" }
                    );
                    if ui.checkbox(&mut car, label).changed() {
                        self.save_setting("car_profile", if car { "1" } else { "0" });
                    }
                }
                let mut driving = self.ensure_lib().and_then(|l| l.get_setting("driving_mode")).is_some_and(|v| v == "1");
                if ui
                    .checkbox(&mut driving, "Driving mode: Shuffle and mixes only pick songs you haven't been skipping")
                    .on_hover_text("Leaves out songs whose score is below zero (skipped early or disliked more than liked)")
                    .changed()
                {
                    self.save_setting("driving_mode", if driving { "1" } else { "0" });
                }
                if cfg!(target_os = "android") {
                    let mut zero = self.ensure_lib().and_then(|l| l.get_setting("pause_at_zero")).is_some_and(|v| v == "1");
                    if ui.checkbox(&mut zero, "Pause when the volume is turned to zero, play when turned back up").changed() {
                        self.save_setting("pause_at_zero", if zero { "1" } else { "0" });
                    }
                    for (key, label) in [
                        ("play_on_headset", "Play when a wired headset is plugged in (until about a minute after a pause: then Android stops the player)"),
                        ("play_on_bt", "Play when Bluetooth audio connects (car, headphones, speaker)"),
                        ("play_on_car", "Play when Android Auto connects"),
                        (
                            "button_gestures",
                            "Button gestures: play/pause twice = like, next twice = dislike, previous then next = undo (next/previous wait ½ s)",
                        ),
                        ("keep_over_others", "Keep playing when another app plays sound (don't pause for navigation, calls or other players)"),
                        ("no_duck", "Don't lower the music for notifications and navigation prompts"),
                        ("vol_skip", "Hold volume up/down to skip to the next/previous song (while the app is on screen)"),
                        ("lock_player", "Show over the lock screen: if Snowbeat was open when the screen went off, waking the phone shows it"),
                        ("lock_popup", "Pop up over the lock screen: the screen going off while music plays brings Snowbeat up, whatever app was open"),
                        ("float_remote", "Floating remote over other apps while music is loaded (drag it by the Snowbeat icon)"),
                        ("output_switcher", "\"Play on…\" in the ⋮ menu: Android's output switcher (Bluetooth, speakers, Chromecast)"),
                        ("car_tabs", "Android Auto: tabs (Home, then your first three library pages from Manage Pages)"),
                    ] {
                        let mut on = self.ensure_lib().and_then(|l| l.get_setting(key)).is_some_and(|v| v == "1");
                        if ui.checkbox(&mut on, label).changed() {
                            self.save_setting(key, if on { "1" } else { "0" });
                            if key == "play_on_bt" {
                                self.core.platform_call("playOnBluetooth", if on { "1" } else { "0" }.to_string());
                            }
                            // both need "Display over other apps"; Android shows its page if it isn't allowed yet
                            if on && (key == "lock_popup" || key == "float_remote") {
                                self.core.platform_call("requestOverlay", String::new());
                            }
                        }
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Balance:").size(13.0).color(p.text_secondary));
                    ui.end_row();
                    let r = guarded(ui, &mut self.balance, false, |ui, v| ui.add(egui::Slider::new(v, -1.0..=1.0).show_value(false).step_by(0.05)));
                    let pct = (self.balance.abs() * 100.0).round() as i32;
                    let side = if pct == 0 { "Centre".to_string() } else if self.balance < 0.0 { format!("L {pct}%") } else { format!("R {pct}%") };
                    ui.label(RichText::new(side).size(13.0).color(p.text_muted));
                    if ui.small_button("Centre").clicked() {
                        self.balance = 0.0;
                        self.core.engine.set_balance(0.0);
                        self.save_setting("balance", "0");
                    }
                    if r.changed() {
                        self.core.engine.set_balance(self.balance);
                    }
                    if r.drag_stopped() || (r.changed() && !r.dragged()) {
                        self.save_setting("balance", &format!("{:.2}", self.balance));
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Stereo:").size(13.0).color(p.text_secondary));
                    let cur = self.core.engine.stereo();
                    for m in player_core::dsp::Stereo::ALL {
                        if ui.selectable_label(cur == m, m.label()).clicked() {
                            self.core.engine.set_stereo(m);
                            self.save_setting("stereo", m.as_str());
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Reverb:").size(13.0).color(p.text_secondary));
                    let cur = self.core.engine.reverb();
                    for r in player_core::dsp::ReverbPreset::ALL {
                        if ui.selectable_label(cur == r, r.label()).clicked() {
                            self.core.engine.set_reverb(r);
                            self.save_setting("reverb", r.as_str());
                        }
                    }
                });
                if cfg!(target_os = "android") {
                    let mut off = self.ensure_lib().and_then(|l| l.get_setting("offload")).is_some_and(|v| v == "1");
                    if ui
                        .checkbox(&mut off, "Battery saver output (offload)")
                        .on_hover_text("Android 16+: the phone's audio chip holds 3 s of music so the processor sleeps between refills. Changes to volume, EQ and effects take up to 3 s to be heard, and pausing doesn't fade. Falls back to the normal output where the phone or the connection (some Bluetooth) doesn't offer it.")
                        .changed()
                    {
                        self.core.engine.set_offload(off);
                        self.save_setting("offload", if off { "1" } else { "0" });
                    }
                    let mut bp = self.ensure_lib().and_then(|l| l.get_setting("bit_perfect")).is_some_and(|v| v == "1");
                    if ui
                        .checkbox(&mut bp, "Bit-perfect USB DAC output")
                        .on_hover_text("Android 14+, with a USB DAC plugged in: Android passes each song's samples to the DAC untouched, at the song's own rate. The phone's volume buttons then don't change the level (use the DAC's or Snowbeat's volume), and other sounds may be muted while music plays.")
                        .changed()
                    {
                        self.save_setting("bit_perfect", if bp { "1" } else { "0" });
                    }
                }
                if !cfg!(target_os = "android") {
                    let mut sur = self.ensure_lib().and_then(|l| l.get_setting("surround")).is_some_and(|v| v == "1");
                    if ui
                        .checkbox(&mut sur, "Surround output (5.1 / 7.1)")
                        .on_hover_text("Songs with 5.1 or 7.1 channels play through every speaker when the output has them (an HDMI TV, receiver or soundbar, set to 5.1/7.1 in Windows' sound settings). Those songs skip the EQ, balance, crossfade and speed; stereo songs are unchanged. Takes effect from the next song.")
                        .changed()
                    {
                        self.core.engine.set_surround(sur);
                        self.save_setting("surround", if sur { "1" } else { "0" });
                    }
                }
                if ui.checkbox(&mut self.mono, "Mono (both channels in each ear)").changed() {
                    self.core.engine.set_mono(self.mono);
                    self.save_setting("mono", if self.mono { "1" } else { "0" });
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("At the end of the queue:").size(13.0).color(p.text_secondary));
                    let cur = self.ensure_lib().and_then(|l| l.get_setting("queue_end")).unwrap_or_default();
                    for (v, lbl) in [("stop", "Stop"), ("shuffle", "Shuffle all songs"), ("shuffle_albums", "Shuffle albums"), ("mix", "Keep going with similar songs")] {
                        if ui.selectable_label(cur == v || (cur.is_empty() && v == "stop"), lbl).clicked() {
                            self.save_setting("queue_end", v);
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Silence between tracks:").size(13.0).color(p.text_secondary));
                    for (ms, lbl) in [(0u32, "Off"), (1000, "1 s"), (2000, "2 s"), (3000, "3 s"), (5000, "5 s")] {
                        if ui.selectable_label(status.gap_ms == ms, lbl).clicked() {
                            self.core.engine.send(Cmd::SetGapMs(ms));
                            self.save_setting("gap_ms", &ms.to_string());
                        }
                    }
                });
                let mut long = self.ensure_lib().and_then(|l| l.get_setting("resume_long")).as_deref() != Some("0");
                if ui.checkbox(&mut long, "Remember the position in tracks over 20 minutes (audiobooks, mixes)").changed() {
                    self.save_setting("resume_long", if long { "1" } else { "0" });
                }
                let mut quiet = status.skip_silence;
                if ui.checkbox(&mut quiet, "Skip silence at the start and end of tracks").changed() {
                    new_skip_silence = Some(quiet);
                }
                let mut fade = status.smooth_fade;
                if ui.checkbox(&mut fade, "Smooth anti-click ramp on skip / resume").changed() {
                    new_fade = Some(fade);
                }
                if fade {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Pause / resume fade:").size(13.0).color(p.text_secondary));
                        for (ms, name) in [(150, "Quick"), (500, "0.5 s"), (1000, "1 s")] {
                            if ui.selectable_label(self.pause_fade_ms == ms, name).clicked() {
                                self.pause_fade_ms = ms;
                                self.core.engine.send(Cmd::SetPauseFadeMs(ms));
                                self.save_setting("pause_fade_ms", &ms.to_string());
                            }
                        }
                    });
                }
                let mut res_on = self.resume_session;
                if ui.checkbox(&mut res_on, "Resume last track and position on startup").changed() {
                    new_resume = Some(res_on);
                }
                let mut noisy = self.core.pause_on_noisy.load(Ordering::Relaxed);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Speed:").size(13.0).color(p.text_secondary));
                    let tempo = if status.tempo > 0.0 { status.tempo } else { 1.0 };
                    for t in [0.75f32, 1.0, 1.25, 1.5, 2.0] {
                        if ui.selectable_label((tempo - t).abs() < 0.01, format!("{t}×")).clicked() {
                            self.core.engine.send(Cmd::SetSpeed { tempo: t, pitch: status.pitch });
                            self.save_setting("tempo", &t.to_string());
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Pitch:").size(13.0).color(p.text_secondary));
                    let mut semis = status.pitch;
                    if ui.small_button("−").clicked() {
                        semis = (semis - 1.0).max(-6.0);
                    }
                    ui.label(format!("{semis:+.0} semitones"));
                    if ui.small_button("+").clicked() {
                        semis = (semis + 1.0).min(6.0);
                    }
                    if semis != status.pitch {
                        let tempo = if status.tempo > 0.0 { status.tempo } else { 1.0 };
                        self.core.engine.send(Cmd::SetSpeed { tempo, pitch: semis });
                        self.save_setting("pitch", &semis.to_string());
                    }
                });
                if cfg!(target_os = "android") {
                    ui.label(RichText::new("Notification buttons (the phone shows the first two; Android Auto more):").size(13.0).color(p.text_secondary));
                    ui.horizontal_wrapped(|ui| {
                        let opts = [("like", "Like"), ("dislike", "Dislike"), ("shuffle", "Shuffle"), ("repeat", "Repeat"), ("back10", "−10 s"), ("fwd10", "+10 s"), ("stop", "Stop")];
                        let mut on: Vec<String> = self.notif_buttons.split(',').filter(|k| !k.is_empty()).map(String::from).collect();
                        let mut changed = false;
                        for (k, name) in opts {
                            let pos = on.iter().position(|x| x == k);
                            let label = match pos {
                                Some(i) => format!("{}. {name}", i + 1),
                                None => name.to_string(),
                            };
                            if ui.selectable_label(pos.is_some(), label).clicked() {
                                match pos {
                                    Some(i) => _ = on.remove(i),
                                    None if on.len() < 6 => on.push(k.to_string()),
                                    None => {}
                                }
                                changed = true;
                            }
                        }
                        if changed {
                            self.notif_buttons = on.join(",");
                            // "none" keeps an empty pick from falling back to the default
                            let v = if on.is_empty() { "none".to_string() } else { self.notif_buttons.clone() };
                            self.save_setting("notif_buttons", &v);
                        }
                    });
                }
                if cfg!(target_os = "android") {
                    if ui.checkbox(&mut self.speak_track, "Announce each new song (\"Title, by Artist\")").changed() {
                        let v = if self.speak_track { "1" } else { "0" };
                        self.save_setting("speak_track", v);
                    }
                    if ui.checkbox(&mut self.speak_rating, "Say what a like or dislike did (\"Liked\", \"Resting for a month\")").changed() {
                        let v = if self.speak_rating { "1" } else { "0" };
                        self.save_setting("speak_rating", v);
                    }
                }
                if ui.checkbox(&mut noisy, "Pause when headphones or Bluetooth disconnect").changed() {
                    new_noisy = Some(noisy);
                }

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Seek Step:").size(13.0).color(p.text_secondary));
                    for secs in [5u64, 10, 15, 30] {
                        if ui.selectable_label(self.seek_step_secs == secs, format!("{secs}s")).clicked() {
                            new_step = Some(secs);
                        }
                    }
                });
            });

            if let Some(xf) = new_xfade_ms {
                self.core.engine.send(Cmd::SetCrossfadeMs(xf));
                self.save_setting("crossfade_ms", &xf.to_string());
            }
            if let Some(m) = new_rg_mode {
                self.core.engine.send(Cmd::SetReplayGainMode(m));
                self.save_setting("rg_mode", m.as_str());
                self.save_setting("replay_gain", if m == ReplayGainMode::Off { "0" } else { "1" });
            }
            if let Some(db) = new_preamp {
                self.core.engine.send(Cmd::SetPreampDb(db));
                self.save_setting("preamp_db", &format!("{db:.1}"));
            }
            if let Some(db) = new_untagged {
                self.core.engine.send(Cmd::SetUntaggedDb(db));
                self.save_setting("untagged_db", &format!("{db:.1}"));
            }
            if let Some(c) = new_clip {
                self.core.engine.send(Cmd::SetPreventClipping(c));
                self.save_setting("prevent_clipping", if c { "1" } else { "0" });
            }
            if let Some(q) = new_skip_silence {
                self.core.engine.send(Cmd::SetSkipSilence(q));
                self.save_setting("skip_silence", if q { "1" } else { "0" });
            }
            if let Some(g) = new_gapless {
                self.core.engine.send(Cmd::SetGapless(g));
                self.save_setting("gapless", if g { "1" } else { "0" });
            }
            if let Some(f) = new_fade {
                self.core.engine.send(Cmd::SetSmoothFade(f));
                self.save_setting("smooth_fade", if f { "1" } else { "0" });
            }
            if let Some(r) = new_resume {
                self.resume_session = r;
                self.save_setting("resume_session", if r { "1" } else { "0" });
            }
            if let Some(n) = new_noisy {
                self.core.pause_on_noisy.store(n, Ordering::Relaxed);
                self.save_setting("pause_on_noisy", if n { "1" } else { "0" });
            }
            if let Some(s) = new_step {
                self.seek_step_secs = s;
                self.save_setting("seek_step_secs", &s.to_string());
            }

            ui.add_space(10.0);

            // -----------------------------------------------------------------
            // 3. SHUFFLE COOLDOWNS & SEASONAL RULES
            // -----------------------------------------------------------------
            let mut new_season = None;
            let mut new_skip_hrs = None;
            let mut new_dislike_days = None;
            let mut do_clear_cooldowns = false;
            let mut do_restore_hidden = false;

            settings_fold(ui, &p, card_cr, "Equalizer", |ui| {
                use player_core::dsp::{BANDS, PRESETS};
                let before = self.eq;
                let mut save = false;
                ui.checkbox(&mut self.eq.on, "Equalizer on");
                ui.horizontal_wrapped(|ui| {
                    for (name, gains) in PRESETS {
                        if ui.selectable_label(self.eq.gains == gains, name).clicked() {
                            self.eq.gains = gains;
                            self.eq.on = true;
                        }
                    }
                });
                // your presets: tap to use (and to fill the name box), x to delete
                let mut delete = None;
                ui.horizontal_wrapped(|ui| {
                    for (i, (name, gains)) in self.eq_presets.iter().enumerate() {
                        if ui.selectable_label(self.eq.gains == *gains, name).clicked() {
                            self.eq.gains = *gains;
                            self.eq.on = true;
                            self.eq_name = name.clone();
                        }
                        if ui.small_button("×").on_hover_text("Delete").clicked() {
                            delete = Some(i);
                        }
                    }
                });
                let mut presets_changed = false;
                if let Some(i) = delete {
                    self.eq_presets.remove(i);
                    presets_changed = true;
                }
                ui.horizontal_wrapped(|ui| {
                    ui.add_sized([150.0, 26.0], TextEdit::singleline(&mut self.eq_name).hint_text("Preset name"));
                    let name = self.eq_name.trim().to_string();
                    if ui.add_enabled(!name.is_empty(), egui::Button::new("Save")).clicked() {
                        match self.eq_presets.iter_mut().find(|p| p.0 == name) {
                            Some(p) => p.1 = self.eq.gains,
                            None => self.eq_presets.push((name.clone(), self.eq.gains)),
                        }
                        presets_changed = true;
                    }
                    // rename: the selected preset (same gains) takes the name in the box
                    let selected = self.eq_presets.iter().position(|p| p.1 == self.eq.gains && p.0 != name);
                    if let Some(i) = selected
                        && ui.add_enabled(!name.is_empty() && !self.eq_presets.iter().any(|p| p.0 == name), egui::Button::new("Rename")).clicked()
                    {
                        self.eq_presets[i].0 = name.clone();
                        presets_changed = true;
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    // Android only lets an app write non-audio files to shared storage in Download/
                    let dir = if cfg!(target_os = "android") {
                        PathBuf::from("/storage/emulated/0/Download")
                    } else {
                        self.core.music_dir.lock().unwrap().clone()
                    };
                    let file = dir.join("Snowbeat EQ presets.txt");
                    if ui.small_button("Export").clicked() {
                        let msg = match std::fs::write(&file, player_core::dsp::format_presets(&self.eq_presets)) {
                            Ok(()) => format!("Saved {}", file.display()),
                            Err(e) => format!("Export failed: {e}"),
                        };
                        self.show_toast(&msg, None);
                    }
                    if ui.small_button("Import").clicked() {
                        let msg = match std::fs::read_to_string(&file) {
                            Ok(t) => {
                                let new = player_core::dsp::parse_presets(&t);
                                let n = new.len();
                                for (name, g) in new {
                                    match self.eq_presets.iter_mut().find(|p| p.0 == name) {
                                        Some(p) => p.1 = g,
                                        None => self.eq_presets.push((name, g)),
                                    }
                                }
                                presets_changed = true;
                                format!("Imported {n} presets")
                            }
                            Err(e) => format!("Can't read {} ({e})", file.display()),
                        };
                        self.show_toast(&msg, None);
                    }
                });
                if presets_changed {
                    self.save_setting("eq_presets", &player_core::dsp::format_presets(&self.eq_presets));
                }
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    let dev = self.core.output_name();
                    let label = if dev.is_empty() { "Sound correction:".to_string() } else { format!("Sound correction for {dev}:") };
                    ui.label(RichText::new(label).size(13.0).color(p.text_secondary));
                    ui.label(self.core.engine.parametric_name().unwrap_or_else(|| "Off".into()));
                    if ui
                        .small_button("Load file…")
                        .on_hover_text(
                            "Equalizer APO filters, kept for this output and used whenever it connects: ParametricEQ.txt for \
                             headphones from autoeq.app, or a room/car measured with REW (Room EQ Wizard) and a mic",
                        )
                        .clicked()
                        && !self.core.platform_call("pickText", "peq".into())
                    {
                        // desktop: the file next to the music
                        let f = self.core.music_dir.lock().unwrap().join("ParametricEQ.txt");
                        match std::fs::read_to_string(&f) {
                            Ok(t) => self.core.load_parametric("ParametricEQ.txt", &t),
                            Err(e) => self.show_toast(format!("Put it at {} ({e})", f.display()), None),
                        }
                    }
                    if ui
                        .small_button("Measure…")
                        .on_hover_text(
                            "Plays a 5-second sweep and listens with the phone's mic, then fits a correction like REW does. \
                             Put the phone where your head is, volume at a normal listening level, engine and fan off.",
                        )
                        .clicked()
                        && self.core.room_start()
                        && !self.core.platform_call("measureRoom", String::new())
                    {
                        self.show_toast("Measuring needs the phone's microphone", None);
                    }
                    if self.core.engine.parametric_name().is_some() && ui.small_button("Off").clicked() {
                        self.core.clear_parametric();
                    }
                });
                // the graph of the device in use only
                if let Some((_, resp, fit)) = self.core.room.lock().unwrap().clone().filter(|r| r.0 == self.core.peq_key()) {
                    room_graph(ui, &resp, &fit, &p);
                }
                let mut custom = self.core.engine.custom_bands();
                let had = custom.clone();
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Bands:").size(13.0).color(p.text_secondary));
                    if ui.selectable_label(custom.is_none(), "Standard 10").clicked() {
                        custom = None;
                    }
                    if ui.selectable_label(custom.is_some(), "Your own").on_hover_text("Any number of bands over the range you choose (presets are for the standard 10)").clicked() && custom.is_none() {
                        custom = Some(player_core::dsp::EqBands::new(15, 25.0, 16_000.0));
                    }
                });
                let mut custom_save = false;
                if let Some(c) = custom.as_mut() {
                    ui.add_enabled_ui(self.eq.on, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            let mut n = c.gains.len();
                            ui.label(RichText::new("Count").size(12.0).color(p.text_secondary));
                            let r = ui.add(egui::DragValue::new(&mut n).range(2..=31));
                            if n != c.gains.len() {
                                *c = player_core::dsp::EqBands::new(n, c.lo, c.hi);
                            }
                            custom_save |= r.drag_stopped() || (r.changed() && !r.dragged());
                            ui.label(RichText::new("from").size(12.0).color(p.text_secondary));
                            let r = ui.add(egui::DragValue::new(&mut c.lo).range(10.0..=1_000.0).speed(1.0).suffix(" Hz"));
                            custom_save |= r.drag_stopped() || (r.changed() && !r.dragged());
                            ui.label(RichText::new("to").size(12.0).color(p.text_secondary));
                            let r = ui.add(egui::DragValue::new(&mut c.hi).range(2_000.0..=22_000.0).speed(50.0).suffix(" Hz"));
                            custom_save |= r.drag_stopped() || (r.changed() && !r.dragged());
                        });
                        let n = c.gains.len() as f32;
                        let w = ((ui.available_width() - (n - 1.0) * 3.0) / n).clamp(22.0, 56.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            for (f, g) in c.freqs().into_iter().zip(c.gains.iter_mut()) {
                                ui.allocate_ui_with_layout(Vec2::new(w, 160.0), egui::Layout::top_down(egui::Align::Center), |ui| {
                                    ui.label(RichText::new(format!("{:+.0}", g)).size(10.5).color(p.text_muted));
                                    let r = guarded(ui, g, true, |ui, v| ui.add(egui::Slider::new(v, -12.0..=12.0).vertical().show_value(false).step_by(0.5)));
                                    custom_save |= r.drag_stopped() || (r.changed() && !r.dragged());
                                    let lbl = if f >= 1000.0 { format!("{:.1}k", f / 1000.0) } else { format!("{f:.0}") };
                                    ui.label(RichText::new(lbl).size(10.0).color(p.text_secondary));
                                });
                            }
                        });
                    });
                }
                if custom != had {
                    self.core.engine.set_custom_bands(custom.clone());
                    custom_save |= custom.is_none() || had.is_none();
                }
                if custom_save {
                    self.save_setting("eq_bands", &custom.as_ref().map(|c| c.to_setting()).unwrap_or_default());
                }
                let spectrum = if status.state == State::Playing { self.core.engine.spectrum() } else { [0.0; 10] };
                ui.add_enabled_ui(self.eq.on, |ui| {
                    if custom.is_none() {
                    ui.horizontal_wrapped(|ui| {
                        let w = ((ui.available_width() - 9.0 * 4.0) / 10.0).clamp(26.0, 56.0);
                        ui.spacing_mut().item_spacing.x = 4.0;
                        for (i, f) in BANDS.iter().enumerate() {
                            ui.allocate_ui_with_layout(Vec2::new(w, 170.0), egui::Layout::top_down(egui::Align::Center), |ui| {
                                // the music's level in this band, behind its slider
                                let col = ui.max_rect();
                                let h = (col.height() - 40.0) * spectrum[i];
                                let bar = Rect::from_min_max(Pos2::new(col.left() + 2.0, col.bottom() - 20.0 - h), Pos2::new(col.right() - 2.0, col.bottom() - 20.0));
                                ui.painter().rect_filled(bar, 3.0, with_alpha(p.ice, 40));
                                ui.label(RichText::new(format!("{:+.0}", self.eq.gains[i])).size(11.0).color(p.text_muted));
                                ui.spacing_mut().slider_width = 120.0;
                                let r = guarded(ui, &mut self.eq.gains[i], true, |ui, v| ui.add(egui::Slider::new(v, -12.0..=12.0).vertical().show_value(false).step_by(0.5)));
                                save |= r.drag_stopped() || (r.changed() && !r.dragged());
                                let lbl = if *f >= 1000.0 { format!("{}k", f / 1000.0) } else { format!("{f}") };
                                ui.label(RichText::new(lbl).size(11.0).color(p.text_secondary));
                            });
                        }
                    });
                    }
                    for (name, v) in [("Bass", &mut self.eq.bass), ("Treble", &mut self.eq.treble)] {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(format!("{name}:")).size(13.0).color(p.text_secondary));
                            let r = guarded(ui, v, false, |ui, v| ui.add(egui::Slider::new(v, -12.0..=12.0).step_by(0.5).suffix(" dB")));
                            save |= r.drag_stopped() || (r.changed() && !r.dragged());
                        });
                    }
                    if ui.small_button("Reset").clicked() {
                        (self.eq.gains, self.eq.bass, self.eq.treble) = ([0.0; 10], 0.0, 0.0);
                    }
                });
                ui.label(RichText::new("A limiter keeps boosts from clipping.").size(12.0).color(p.text_muted));
                if self.eq != before {
                    self.core.engine.set_eq(self.eq);
                    // a slider saves when let go; a tap (preset, checkbox, reset) saves at once
                    save |= !ui.ctx().input(|i| i.pointer.any_down());
                }
                if save {
                    self.save_setting("eq", &self.eq.to_setting());
                }
            });

            settings_fold(ui, &p, card_cr, "Shuffle & Seasonal Rules", |ui| {
                // Home Assistant's holiday switch can change it behind the UI's back
                if let Some(m) = self.ensure_lib().map(|l| l.season_mode()) {
                    self.season_mode = m;
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Holiday Tracks:").size(13.0).color(p.text_secondary));
                    for (m, lbl) in [
                        (SeasonMode::Auto, "Auto (Nov 25 – Dec 31)"),
                        (SeasonMode::AllowAll, "All Year"),
                        (SeasonMode::HideHoliday, "Hide"),
                    ] {
                        if ui.selectable_label(self.season_mode == m, lbl).clicked() {
                            new_season = Some(m);
                        }
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Skip Rest:").size(13.0).color(p.text_secondary));
                    for (hrs, lbl) in [(0i64, "Off"), (12, "12h"), (48, "2 Days"), (168, "7 Days")] {
                        if ui.selectable_label(self.skip_cooldown_hours == hrs, lbl).clicked() {
                            new_skip_hrs = Some(hrs);
                        }
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Dislike Rest:").size(13.0).color(p.text_secondary));
                    for (days, lbl) in [(7i64, "7d"), (30, "30d"), (90, "90d"), (0, "Hide Now")] {
                        if ui.selectable_label(self.dislike_cooldown_days == days, lbl).clicked() {
                            new_dislike_days = Some(days);
                        }
                    }
                });

                let (_, _, seasonal_n, cooling_n, hidden_n) = self.cached_summary;
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("{cooling_n} resting · {hidden_n} hidden · {seasonal_n} seasonal"))
                            .size(12.0)
                            .color(p.text_muted),
                    );
                    if cooling_n > 0 && ui.small_button("Clear Cooldowns").clicked() {
                        do_clear_cooldowns = true;
                    }
                    if hidden_n > 0 && ui.small_button("Unhide All").clicked() {
                        do_restore_hidden = true;
                    }
                });
            });

            if let Some(m) = new_season {
                self.season_mode = m;
                if let Some(lib) = self.ensure_lib() {
                    let _ = lib.set_season_mode(m);
                }
                self.core.bump_rev();
            }
            if let Some(hrs) = new_skip_hrs {
                self.skip_cooldown_hours = hrs;
                self.save_setting("skip_cooldown_hours", &hrs.to_string());
            }
            if let Some(days) = new_dislike_days {
                self.dislike_cooldown_days = days;
                self.save_setting("dislike_cooldown_days", &days.to_string());
            }
            if do_clear_cooldowns
                && let Ok(n) = self.core.open_lib().and_then(|l| l.clear_all_cooldowns())
            {
                self.core.bump_rev();
                self.show_toast(format!("Cleared cooldown on {n} tracks"), None);
            }
            if do_restore_hidden
                && let Ok(n) = self.core.open_lib().and_then(|l| l.restore_all_hidden())
            {
                self.core.bump_rev();
                self.show_toast(format!("Restored {n} hidden tracks"), None);
            }

            ui.add_space(10.0);

            // -----------------------------------------------------------------
            // 4. SNOWFALL ATMOSPHERE
            // -----------------------------------------------------------------
            let mut new_snow_mode = None;
            let mut new_snow_dens = None;
            let mut new_snow_spd = None;
            settings_fold(ui, &p, card_cr, "Snowfall", |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Mode:").size(13.0).color(p.text_secondary));
                    for m in [SnowMode::AlwaysOn, SnowMode::Seasonal, SnowMode::Off] {
                        if ui.selectable_label(self.snow_mode == m, m.label()).clicked() {
                            new_snow_mode = Some(m);
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Amount:").size(13.0).color(p.text_secondary));
                    for d in [SnowDensity::Subtle, SnowDensity::Classic, SnowDensity::Blizzard] {
                        if ui.selectable_label(self.snow_density == d, d.label()).clicked() {
                            new_snow_dens = Some(d);
                        }
                    }
                    ui.add_space(6.0);
                    ui.label(RichText::new("Speed:").size(13.0).color(p.text_secondary));
                    for sp in [SnowSpeed::Calm, SnowSpeed::Normal, SnowSpeed::Brisk] {
                        if ui.selectable_label(self.snow_speed == sp, sp.label()).clicked() {
                            new_snow_spd = Some(sp);
                        }
                    }
                });
            });
            if let Some(m) = new_snow_mode {
                self.snow_mode = m;
                self.save_setting("snow_mode", m.as_str());
            }
            if let Some(d) = new_snow_dens {
                self.snow_density = d;
                self.save_setting("snow_density", d.as_str());
            }
            if let Some(sp) = new_snow_spd {
                self.snow_speed = sp;
                self.save_setting("snow_speed", sp.as_str());
            }

            ui.add_space(10.0);

            // -----------------------------------------------------------------
            // 5. LIBRARY & TOOLS
            // -----------------------------------------------------------------
            let mut do_rescan = false;
            let mut do_rebuild = false;
            let mut do_export_liked = false;
            let mut do_import = None;
            let mut open_converter = false;
            settings_fold(ui, &p, card_cr, "Backup", |ui| {
                ui.label(
                    RichText::new("Settings, play counts, ratings, bookmarks and the playlist list, in one file. Passwords and logins are left out. Android also backs this up to your Google account automatically.")
                        .size(12.5)
                        .color(p.text_muted),
                );
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Back up now…").clicked() {
                        self.core.backup_or_restore("backup");
                    }
                    if ui.button("Restore from a backup…").clicked() {
                        self.core.backup_or_restore("restore");
                    }
                });
            });
            settings_fold(ui, &p, card_cr, "Listening Stats", |ui| {
                if self.cached_stats.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(60))
                    && let Some(lib) = self.ensure_lib()
                {
                    self.cached_stats = Some((Instant::now(), lib.listening_stats(player_core::library::now_unix())));
                }
                if let Some((_, st)) = &self.cached_stats {
                    let line = |plays: i64, hours: f64| format!("{plays} plays · {hours:.1} h");
                    ui.label(RichText::new(format!("Last 30 days: {}", line(st.plays_month, st.hours_month))).size(13.5).color(p.text_primary));
                    ui.label(RichText::new(format!("All time: {}", line(st.plays_all, st.hours_all))).size(13.0).color(p.text_secondary));
                    if !st.top_artists.is_empty() {
                        ui.add_space(4.0);
                        ui.label(RichText::new("Top artists this month").size(12.5).color(p.text_muted));
                        for (i, (a, n)) in st.top_artists.iter().enumerate() {
                            ui.label(RichText::new(format!("{}. {a} — {n}", i + 1)).size(13.0).color(p.text_secondary));
                        }
                    }
                    ui.label(RichText::new("Counted since this version; older plays only appear in Most Played.").size(11.5).color(p.text_muted));
                }
                // Year in review (like Last.fm's): re-read when the library changes or another year is picked
                let rev = self.core.db_rev.load(Ordering::Relaxed);
                let busy = {
                    let mut answer = self.recap_answer.lock().unwrap();
                    if let RecapAnswer::Ready(r) = &mut *answer {
                        self.cached_recap = r.take();
                        *answer = RecapAnswer::None;
                    }
                    matches!(*answer, RecapAnswer::Busy)
                };
                if !busy && self.recap_asked.is_none_or(|(r, _)| r != rev) {
                    let year = self.recap_asked.and_then(|(_, y)| y);
                    self.recap_asked = Some((rev, year));
                    self.ask_recap(ui.ctx(), year);
                }
                let mut pick: Option<i32> = None;
                if let Some((years, r)) = &self.cached_recap {
                    ui.add_space(8.0);
                    ui.label(RichText::new("Year in review").size(14.0).strong().color(p.text_primary));
                    ui.horizontal_wrapped(|ui| {
                        for &y in years {
                            if ui.selectable_label(y == r.year, y.to_string()).clicked() && y != r.year {
                                pick = Some(y);
                            }
                        }
                    });
                    let (lp, _) = r.last_year;
                    let vs = if lp > 0 {
                        let d = (r.plays - lp) as f64 / lp as f64 * 100.0;
                        format!(" ({}{d:.0}% vs {})", if d >= 0.0 { "+" } else { "" }, r.year - 1)
                    } else {
                        String::new()
                    };
                    ui.label(RichText::new(format!("{} plays{vs} · {:.0} h", r.plays, r.hours)).size(15.0).color(p.text_primary));
                    ui.label(
                        RichText::new(format!("Listened on {} days · longest streak {} days · {} new artists", r.days, r.streak, r.new_artists))
                            .size(12.5)
                            .color(p.text_secondary),
                    );
                    if let Some(f) = &r.first_song {
                        ui.label(RichText::new(format!("First song of the year: {f}")).size(12.5).color(p.text_secondary));
                    }
                    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
                    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
                    let hours: Vec<String> = (0..24).map(|h| format!("{h}:00")).collect();
                    let hour_refs: Vec<&str> = hours.iter().map(String::as_str).collect();
                    bar_strip(ui, &p, "Plays by month", &r.months, &MONTHS, 1);
                    bar_strip(ui, &p, "Plays by hour of day", &r.hours_of_day, &hour_refs, 6);
                    bar_strip(ui, &p, "Plays by day of the week", &r.weekdays, &DAYS, 1);
                    for (head, list) in [("Top songs", &r.songs), ("Top albums", &r.albums), ("Top genres", &r.genres), ("Top new artists", &r.top_new_artists)] {
                        if list.is_empty() {
                            continue;
                        }
                        ui.add_space(3.0);
                        ui.label(RichText::new(head).size(12.5).color(p.text_muted));
                        for (i, (name, n)) in list.iter().enumerate() {
                            ui.label(RichText::new(format!("{}. {name} — {n}", i + 1)).size(13.0).color(p.text_secondary));
                        }
                    }
                    if !r.artists.is_empty() {
                        ui.add_space(3.0);
                        ui.label(RichText::new("Top artists (rank last year)").size(12.5).color(p.text_muted));
                        for (i, ((name, n), last)) in r.artists.iter().zip(&r.artists_last_rank).enumerate() {
                            let was = last.map_or_else(|| "new".to_string(), |l| format!("#{l}"));
                            ui.label(RichText::new(format!("{}. {name} — {n} ({was})", i + 1)).size(13.0).color(p.text_secondary));
                        }
                    }
                    ui.label(RichText::new("This app's plays plus imported Last.fm scrobbles; scrobbles count 3.5 min unless the song is in your library.").size(11.5).color(p.text_muted));
                }
                if pick.is_some() {
                    self.recap_asked = Some((u64::MAX, pick)); // asked again at the next frame, for this year
                    ui.ctx().request_repaint();
                }
            });

            settings_fold(ui, &p, card_cr, "Internet radio", |ui| {
                // saved as lines of "name<TAB>url"
                let saved = self.ensure_lib().and_then(|l| l.get_setting("radio")).unwrap_or_default();
                let mut stations: Vec<(String, String)> =
                    saved.lines().filter_map(|l| l.split_once('\t')).map(|(n, u)| (n.to_string(), u.to_string())).collect();
                let mut changed = false;
                let mut remove = None;
                for (i, (name, url)) in stations.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.button("▶").on_hover_text(url.as_str()).clicked() {
                            self.core.notify_user_play();
                            self.core.engine.send(Cmd::Queue(vec![PathBuf::from(url)], 0));
                        }
                        ui.label(RichText::new(truncate_str(name, 34)).size(13.5).color(p.text_primary));
                        if ui.small_button("✕").on_hover_text("Remove").clicked() {
                            remove = Some(i);
                        }
                    });
                }
                if let Some(i) = remove {
                    stations.remove(i);
                    changed = true;
                }
                ui.horizontal_wrapped(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.radio_new.0).hint_text("Name").desired_width(110.0));
                    ui.add(egui::TextEdit::singleline(&mut self.radio_new.1).hint_text("Stream URL (http… or https…)").desired_width(220.0));
                    let url = self.radio_new.1.trim().to_string();
                    let ok = player_core::decode::is_url(Path::new(&url));
                    if ui.add_enabled(ok, egui::Button::new("Add")).clicked() {
                        let name = self.radio_new.0.trim();
                        let name = if name.is_empty() { url.split('/').nth(2).unwrap_or(&url).to_string() } else { name.replace('\t', " ") };
                        stations.push((name, url));
                        self.radio_new = Default::default();
                        changed = true;
                    }
                });
                ui.label(
                    RichText::new("MP3, AAC, Ogg or FLAC streams. Use the stream's own address (often ending in .mp3 or /stream), not a .pls/.m3u link.")
                        .size(11.5)
                        .color(p.text_muted),
                );
                if changed {
                    let v: Vec<String> = stations.iter().map(|(n, u)| format!("{n}\t{u}")).collect();
                    self.save_setting("radio", &v.join("\n"));
                }
            });

            settings_fold(ui, &p, card_cr, "Home Assistant", |ui| {
                ui.label(
                    RichText::new("Shows Snowbeat in Home Assistant as media_player.snowbeat (for automations), and can follow an on/off helper for holiday music. Needs a long-lived access token (your HA profile → Security). Kept in the app's private storage.")
                        .size(12.5)
                        .color(p.text_secondary),
                );
                let keys = ["ha_url", "ha_token", "ha_holiday"];
                if self.ha_form.is_none() {
                    self.ha_form = Some(keys.map(|k| self.ensure_lib().and_then(|l| l.get_setting(k)).unwrap_or_default()));
                }
                let mut save = false;
                if let Some(form) = self.ha_form.as_mut() {
                    for (i, (lbl, hint)) in [("Address", "http://homeassistant.local:8123"), ("Token", ""), ("Holiday switch", "input_boolean.holiday_music")]
                        .iter()
                        .enumerate()
                    {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(*lbl).size(12.5));
                            save |= ui.add(TextEdit::singleline(&mut form[i]).hint_text(*hint).password(i == 1).desired_width(220.0)).lost_focus();
                        });
                    }
                }
                if save && let Some(form) = self.ha_form.clone() {
                    for (k, v) in keys.iter().zip(form) {
                        self.save_setting(k, v.trim());
                    }
                }
                ui.label(RichText::new("Holiday switch on: holiday songs all year; off: none. Checked at each new song.").size(12.0).color(p.text_muted));
                if let Some(s) = self.ensure_lib().and_then(|l| l.get_setting("ha_status")).filter(|s| !s.is_empty()) {
                    ui.label(RichText::new(format!("Last update: {s}")).size(12.0).color(p.text_muted));
                }
            });
            settings_fold(ui, &p, card_cr, "Kodi", |ui| {
                ui.label(
                    RichText::new("In Kodi: Settings → Services → Control → Allow remote control via HTTP. Kodi plays its own copy of each song, found by title and artist. The password is kept in the app's private storage.")
                        .size(12.5)
                        .color(p.text_secondary),
                );
                let keys = ["kodi_host", "kodi_user", "kodi_pass"];
                if self.kodi_form.is_none() {
                    self.kodi_form = Some(keys.map(|k| self.ensure_lib().and_then(|l| l.get_setting(k)).unwrap_or_default()));
                }
                let mut save = false;
                if let Some(form) = self.kodi_form.as_mut() {
                    for (i, (lbl, hint)) in [("Address", "192.168.1.20:8080"), ("User", "kodi"), ("Password", "")].iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(*lbl).size(12.5));
                            save |= ui.add(TextEdit::singleline(&mut form[i]).hint_text(*hint).password(i == 2).desired_width(200.0)).lost_focus();
                        });
                    }
                }
                if save && let Some(form) = self.kodi_form.clone() {
                    for (k, v) in keys.iter().zip(form) {
                        self.save_setting(k, v.trim());
                    }
                }
                if self.core.kodi().is_some() {
                    ui.horizontal_wrapped(|ui| {
                        use player_core::kodi::Remote;
                        if ui.button("Continue here on Kodi").clicked() {
                            self.core.continue_on_kodi();
                        }
                        for (label, r) in [("⏮", Remote::Previous), ("⏯", Remote::PlayPause), ("⏭", Remote::Next), ("⏹", Remote::Stop)] {
                            if ui.button(label).on_hover_text("Kodi remote").clicked() {
                                self.core.kodi_job(move |k| k.remote(r).map(|_| String::new()));
                            }
                        }
                    });
                    let mut on = self.ensure_lib().and_then(|l| l.get_setting("kodi_ratings")).is_some_and(|v| v == "1");
                    if ui.checkbox(&mut on, "Copy likes and dislikes to Kodi's ratings (10 / 1)").changed() {
                        self.save_setting("kodi_ratings", if on { "1" } else { "0" });
                    }
                }
            });
            settings_fold(ui, &p, card_cr, "ListenBrainz", |ui| {
                let lib_get = |s: &mut Self, k: &str| s.ensure_lib().and_then(|l| l.get_setting(k)).unwrap_or_default();
                if lib_get(self, "lb_token").is_empty() {
                    ui.label(
                        RichText::new("Off. To connect, paste your user token from listenbrainz.org/settings.")
                            .size(12.5)
                            .color(p.text_secondary),
                    );
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("User token").size(12.5));
                        ui.add(TextEdit::singleline(&mut self.lb_form).password(true).desired_width(220.0));
                    });
                    if ui.add_enabled(!self.lb_form.trim().is_empty(), egui::Button::new("Connect")).clicked() {
                        self.core.listenbrainz_connect(std::mem::take(&mut self.lb_form));
                    }
                } else {
                    ui.label(format!("Connected as {}", lib_get(self, "lb_user")));
                    let mut on = lib_get(self, "lb_scrobble") == "1";
                    if ui.checkbox(&mut on, "Send plays as listens (same rules as Last.fm; queued while offline)").changed() {
                        self.save_setting("lb_scrobble", if on { "1" } else { "0" });
                    }
                    let waiting = self.ensure_lib().map_or(0, |l| l.lb_outbox(1000).len());
                    let status = lib_get(self, "lb_status");
                    if waiting > 0 || !status.is_empty() {
                        let s = if status.is_empty() { String::new() } else { format!(" · last try: {status}") };
                        ui.label(RichText::new(format!("{waiting} waiting to send{s}")).size(12.0).color(p.text_muted));
                    }
                    ui.horizontal(|ui| {
                        if waiting > 0 && ui.small_button("Send now").clicked() {
                            self.core.lastfm_flush();
                        }
                        if ui.small_button("Disconnect").clicked() {
                            self.save_setting("lb_token", "");
                            self.save_setting("lb_scrobble", "0");
                        }
                    });
                }
            });
            settings_fold(ui, &p, card_cr, "Last.fm", |ui| {
                let lib_get = |s: &mut Self, k: &str| s.ensure_lib().and_then(|l| l.get_setting(k)).unwrap_or_default();
                if cfg!(target_os = "android") {
                    let mut on = lib_get(self, "scrobble_apps") == "1";
                    if ui
                        .checkbox(&mut on, "Tell scrobbler apps what's playing (Simple Last.fm Scrobbler, Scrobble Droid)")
                        .on_hover_text("For scrobbling through one of those apps instead; with both on, a song may be scrobbled twice")
                        .changed()
                    {
                        self.save_setting("scrobble_apps", if on { "1" } else { "0" });
                    }
                }
                let session = lib_get(self, "lastfm_session");
                if session.is_empty() {
                    ui.label(
                        RichText::new("Off. To connect, use your own free API account from last.fm/api/account/create (key and shared secret), then your Last.fm login. The password is used once and not kept.")
                            .size(12.5)
                            .color(p.text_secondary),
                    );
                    for (i, lbl) in ["API key", "Shared secret", "User name", "Password"].iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(*lbl).size(12.5));
                            ui.add(TextEdit::singleline(&mut self.lastfm_form[i]).password(i == 1 || i == 3).desired_width(220.0));
                        });
                    }
                    let ready = self.lastfm_form.iter().all(|f| !f.trim().is_empty());
                    if ui.add_enabled(ready, egui::Button::new("Connect")).clicked() {
                        let [k, s, u, pw] = std::mem::take(&mut self.lastfm_form);
                        self.lastfm_form = [k.clone(), s.clone(), u.clone(), String::new()];
                        self.core.lastfm_connect(k, s, u, pw);
                    }
                } else {
                    ui.label(format!("Connected as {}", lib_get(self, "lastfm_user")));
                    for (key, label) in [
                        ("lastfm_scrobble", "Scrobble plays (50% or 4 minutes, songs over 30 s; queued while offline)"),
                        ("lastfm_love", "Like loves the song on Last.fm"),
                        ("lastfm_unlove", "Dislike un-loves it"),
                    ] {
                        let mut on = lib_get(self, key) == "1";
                        if ui.checkbox(&mut on, label).changed() {
                            self.save_setting(key, if on { "1" } else { "0" });
                        }
                    }
                    let waiting = self.ensure_lib().map_or(0, |l| l.lastfm_outbox(1000).len());
                    let status = lib_get(self, "lastfm_status");
                    if waiting > 0 || !status.is_empty() {
                        let s = if status.is_empty() { String::new() } else { format!(" · last try: {status}") };
                        ui.label(RichText::new(format!("{waiting} waiting to send{s}")).size(12.0).color(p.text_muted));
                    }
                    if ui
                        .small_button("Download missing covers")
                        .on_hover_text("For albums with no cover in the files or folder; saved in the app, not in your music folder")
                        .clicked()
                    {
                        self.core.lastfm_cover_scan();
                    }
                    if ui
                        .small_button("Find holiday songs from Last.fm tags")
                        .on_hover_text("Looks up each song's top tags once (a few a second) and marks ones tagged Christmas or holiday")
                        .clicked()
                    {
                        self.core.lastfm_tag_scan();
                    }
                    ui.horizontal(|ui| {
                        if waiting > 0 && ui.small_button("Send now").clicked() {
                            self.core.lastfm_flush();
                        }
                        if ui.small_button("Disconnect").clicked() {
                            self.save_setting("lastfm_session", "");
                        }
                    });
                }
            });

            settings_fold(ui, &p, card_cr, "Share on the network", |ui| {
                let lib_get = |s: &mut Self, k: &str| s.ensure_lib().and_then(|l| l.get_setting(k)).unwrap_or_default();
                ui.label(
                    RichText::new("Others on your Wi-Fi can play the music folder: TVs and other DLNA players find \"Snowbeat\" by themselves; browsers, VLC, Kodi and file managers (WebDAV: Windows \"Map network drive\", macOS \"Connect to Server\") use the address below. With a password, DLNA is off (DLNA devices can't log in).")
                        .size(12.5)
                        .color(p.text_secondary),
                );
                let mut changed = false;
                let mut on = lib_get(self, "share_on") == "1";
                if ui.checkbox(&mut on, "Share the music folder").changed() {
                    self.save_setting("share_on", if on { "1" } else { "0" });
                    changed = true;
                }
                let keys = ["share_pass", "share_port"];
                if self.share_form.is_none() {
                    self.share_form = Some(keys.map(|k| self.ensure_lib().and_then(|l| l.get_setting(k)).unwrap_or_default()));
                }
                let mut save = false;
                if let Some(form) = self.share_form.as_mut() {
                    for (i, (lbl, hint)) in [("Password", "none: anyone on the network"), ("Port", "8200")].iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(*lbl).size(12.5));
                            save |= ui.add(TextEdit::singleline(&mut form[i]).hint_text(*hint).password(i == 0).desired_width(200.0)).lost_focus();
                        });
                    }
                }
                if save && let Some(form) = self.share_form.clone() {
                    for (k, v) in keys.iter().zip(form) {
                        self.save_setting(k, v.trim());
                    }
                    changed = true;
                }
                let has_pass = !lib_get(self, "share_pass").is_empty();
                let mut write = lib_get(self, "share_write") == "1";
                if ui
                    .add_enabled(has_pass, egui::Checkbox::new(&mut write, "Others can add, rename and delete files"))
                    .on_disabled_hover_text("Needs a password")
                    .changed()
                {
                    self.save_setting("share_write", if write { "1" } else { "0" });
                    changed = true;
                }
                if changed {
                    let core = Arc::clone(&self.core);
                    std::thread::spawn(move || core.apply_share());
                }
                let status = self.core.share_status.lock().unwrap().clone();
                if !status.is_empty() {
                    ui.label(RichText::new(status).size(14.0).strong());
                }
                ui.add_space(10.0);
                ui.label(RichText::new("Copy from another share").strong());
                ui.label(
                    RichText::new("Copies a folder into your music folder, so it plays anywhere, in the car too. Find DLNA servers (another Snowbeat, a NAS, Plex, Kodi), or open a WebDAV address (Nextcloud, a NAS) or, with SMB on, a Windows or NAS share.")
                        .size(12.5)
                        .color(p.text_secondary),
                );
                self.net_share_ui(ui);
            });
            settings_fold(ui, &p, card_cr, "Library & Tools", |ui| {
                ui.label(RichText::new("Long-press on a song shows").size(13.0).strong());
                let cur = self.press_actions();
                ui.horizontal_wrapped(|ui| {
                    for (k, label) in PRESS_ACTIONS {
                        let mut on = cur.contains(&k);
                        if ui.checkbox(&mut on, label).changed() {
                            let v: Vec<&str> = PRESS_ACTIONS.iter().map(|a| a.0).filter(|x| if *x == k { on } else { cur.contains(x) }).collect();
                            self.save_setting("long_press", &v.join(","));
                        }
                    }
                });
                ui.label(RichText::new("With only \"Select several\" ticked, a long-press starts selecting right away.").size(12.0).color(p.text_muted));
                ui.add_space(8.0);
                if ui
                    .button("Measure songs (tempo, key, energy)")
                    .on_hover_text("On the phone, nothing is sent anywhere. Feeds \"Songs like this\" and Sonic Adventure")
                    .clicked()
                {
                    self.core.sonic_scan();
                }
                ui.add_space(8.0);
                let msg = self.core.scan_msg.lock().unwrap().clone();
                let (total_n, liked_n, _, _, _) = self.cached_summary;
                ui.label(
                    RichText::new(format!("{msg} · {total_n} indexed · {liked_n} liked"))
                        .size(12.5)
                        .color(p.text_muted),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Old MP3 tags in:").size(13.0).color(p.text_secondary))
                        .on_hover_text("For tags that show as \"Ãåíåðàë\": the code page they were really written in");
                    let cur = player_core::decode::TAG_CHARSET.lock().unwrap().clone();
                    let label = player_core::decode::TAG_CHARSETS.iter().find(|c| c.0 == cur).map_or("", |c| c.1);
                    let mut pick = None;
                    egui::ComboBox::from_id_salt("tag_charset").selected_text(label).show_ui(ui, |ui| {
                        for (name, label) in player_core::decode::TAG_CHARSETS {
                            if ui.selectable_label(cur == name, label).clicked() && cur != name {
                                pick = Some(name);
                            }
                        }
                    });
                    if let Some(name) = pick {
                        *player_core::decode::TAG_CHARSET.lock().unwrap() = name.to_string();
                        self.save_setting("tag_charset", name);
                        self.core.trigger_rebuild(); // reads every song's tags again
                    }
                });
                if ui
                    .button("Write star ratings into the files")
                    .on_hover_text("So other players see them (FLAC and MP3; POPM and RATING tags)")
                    .clicked()
                {
                    self.core.write_ratings();
                }
                if cfg!(target_os = "android")
                    && ui
                        .button("Import Android's playlists")
                        .on_hover_text("Playlists other music apps saved in Android, copied to Music/Playlists as M3U")
                        .clicked()
                {
                    self.core.platform_call("importSystemPlaylists", String::new());
                }
                let hidden = self.ensure_lib().map(|l| l.skip_dirs()).unwrap_or_default();
                if !hidden.is_empty() {
                    ui.label(RichText::new("Hidden folders:").size(13.0).color(p.text_secondary));
                    for d in hidden {
                        ui.horizontal_wrapped(|ui| {
                            if ui.small_button("Show").clicked()
                                && let Some(lib) = self.ensure_lib()
                                && lib.set_skip_dir(&d, false).is_ok()
                            {
                                self.core.trigger_scan();
                            }
                            ui.add(egui::Label::new(RichText::new(d.to_string_lossy()).size(12.0).color(p.text_muted)).wrap());
                        });
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Hide artists, albums and genres with fewer songs than:").size(13.0).color(p.text_secondary));
                    let cur = self.ensure_lib().and_then(|l| l.get_setting("min_group_songs")).unwrap_or_default();
                    for (n, lbl) in [("0", "Off"), ("2", "2"), ("3", "3"), ("5", "5")] {
                        if ui.selectable_label(cur == n || (cur.is_empty() && n == "0"), lbl).clicked() {
                            self.save_setting("min_group_songs", n);
                            self.core.bump_rev();
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Sort songs by:").size(13.0).color(p.text_secondary));
                    for (v, lbl) in [("title", "Title"), ("artist", "Artist"), ("album", "Album"), ("year", "Year"), ("added", "Date added"), ("length", "Length"), ("plays", "Plays")] {
                        if ui.selectable_label(self.sort_songs == v, lbl).clicked() {
                            self.sort_songs = v.into();
                            self.save_setting("sort_songs", v);
                            self.core.bump_rev();
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Sort albums by:").size(13.0).color(p.text_secondary));
                    for (v, lbl) in [("title", "Title"), ("artist", "Artist"), ("year", "Year"), ("added", "Date added")] {
                        if ui.selectable_label(self.sort_albums == v, lbl).clicked() {
                            self.sort_albums = v.into();
                            self.save_setting("sort_albums", v);
                            self.core.bump_rev();
                        }
                    }
                });
                let mut merge = self.ensure_lib().and_then(|l| l.get_setting("merge_albums")).is_some_and(|v| v == "1");
                if ui.checkbox(&mut merge, "Merge albums with the same title (compilations tagged per artist)").changed() {
                    self.save_setting("merge_albums", if merge { "1" } else { "0" });
                    self.core.bump_rev();
                }
                let mut flat = self.ensure_lib().and_then(|l| l.get_setting("folders_flat")).is_some_and(|v| v == "1");
                if ui.checkbox(&mut flat, "Folders as one flat list (instead of a tree)").changed() {
                    self.save_setting("folders_flat", if flat { "1" } else { "0" });
                    self.core.bump_rev();
                }
                let mut hide = self.ensure_lib().and_then(|l| l.get_setting("hide_unknown")).is_some_and(|v| v == "1");
                if ui.checkbox(&mut hide, "Hide \"Unknown\" artist, album and genre entries").changed() {
                    self.save_setting("hide_unknown", if hide { "1" } else { "0" });
                    self.core.bump_rev();
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Hide tracks shorter than:").size(13.0).color(p.text_secondary));
                    let cur = self.ensure_lib().and_then(|l| l.get_setting("min_track_secs")).unwrap_or_default();
                    for (secs, lbl) in [("0", "Off"), ("30", "30 s"), ("60", "1 min"), ("90", "90 s")] {
                        if ui.selectable_label(cur == secs || (cur.is_empty() && secs == "0"), lbl).clicked() {
                            self.save_setting("min_track_secs", secs);
                            self.core.bump_rev(); // lists reload
                        }
                    }
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Music folder: everything under it is scanned. Set a parent folder (e.g. /storage/emulated/0) and hide the folders you don't want; Rescan applies it.")
                        .size(12.5)
                        .color(p.text_secondary),
                );
                ui.add_sized([ui.available_width(), 30.0], TextEdit::singleline(&mut self.music_dir_edit));
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    let scanning = self.core.scanning.load(Ordering::Relaxed);
                    if ui.add_enabled(!scanning, egui::Button::new("Rescan")).clicked() {
                        do_rescan = true;
                    }
                    if ui.add_enabled(!scanning, egui::Button::new("Rebuild Tags")).clicked() {
                        do_rebuild = true;
                    }
                    // Android only shows us files it knows are audio; game music (PSF, SPC, NSF, GBS, VGM) needs all-files access
                    if self.core.has_file_picker()
                        && ui.button("Allow game music files…").on_hover_text("Android hides PSF, SPC, NSF, GBS and VGM files unless Snowbeat has all-files access").clicked()
                    {
                        self.core.platform_call("requestAllFiles", String::new());
                    }
                    if ui.button("Convert / Encode...").clicked() {
                        open_converter = true;
                    }
                    if liked_n > 0 && ui.button("Export Liked (.m3u8)").clicked() {
                        do_export_liked = true;
                    }
                    // Android can't read CSVs another app put in Music/, so there the system picker hands them over
                    if self.core.has_file_picker() {
                        if ui.button("Import Last.fm export…").on_hover_text("Pick scrobbles.csv, loved.csv, top_tracks.csv").clicked() {
                            self.core.backup_or_restore("lastfm");
                        }
                    } else if let Some(lfm) = self.core.lastfm_dir.clone()
                        && ui.button("Import Last.fm CSV").clicked()
                    {
                        do_import = Some(lfm);
                    }
                });
            });
            settings_fold(ui, &p, card_cr, "About & updates", |ui| {
                self.draw_updates(ui);
            });
            if open_converter {
                self.open_converter_screen();
            }
            if do_rescan || do_rebuild {
                let pt = PathBuf::from(self.music_dir_edit.trim());
                *self.core.music_dir.lock().unwrap() = pt;
                let saved = self.music_dir_edit.trim().to_string();
                self.save_setting("music_dir", &saved);
                let core = Arc::clone(&self.core);
                std::thread::spawn(move || core.apply_share()); // it shares the music folder: the new one from now on
                if do_rebuild {
                    self.core.trigger_rebuild();
                } else {
                    self.core.trigger_scan();
                }
            }
            if do_export_liked {
                let out_pl = self.core.music_dir.lock().unwrap().join("Liked.m3u8");
                match self.core.open_lib().and_then(|l| l.export_liked_m3u8(&out_pl)) {
                    Ok(n) => {
                        self.core.trigger_scan();
                        self.show_toast(format!("Exported {n} tracks to Liked.m3u8"), None);
                    }
                    Err(e) => self.show_toast(format!("Export failed: {e}"), None),
                }
            }
            if let Some(lfm) = do_import
                && let Ok((loved, top, seas, scr)) = self.core.open_lib().and_then(|mut l| l.import_lastfm_dir(&lfm))
            {
                self.core.bump_rev();
                (self.cached_recap, self.recap_asked) = (None, None);
                self.show_toast(format!("Imported {loved} liked, {top} plays, {seas} seasonal, {scr} scrobbles"), None);
            }
            ui.add_space(20.0);
        });
    }

    // =========================================================================
    // MENU VIEW: CONVERT / ENCODE (Opened from Top-Right `⋮` Menu)
    // =========================================================================
    fn draw_convert(&mut self, ui: &mut Ui, status: &Status) {
        let rev = self.core.db_rev.load(Ordering::Relaxed);
        if self.convert_tracks_rev != rev
            && let Some(rows) = self.ensure_lib().and_then(|l| l.tracks("all").ok())
        {
            self.convert_tracks_cache = rows;
            self.convert_tracks_rev = rev;
        }

        let p = self.pal();
        let ice = self.active_ice();
        let card_cr = self.corner(8.0);
        let fam = self.font_family();

        let active_src = self
            .convert_source
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&status.path)
            .to_string();
        let converting = self.core.converting.load(Ordering::Relaxed);

        let mut picked_src: Option<Option<String>> = None;
        let mut toggle_picker = false;
        let mut picked_fmt: Option<EncodeFormat> = None;
        let mut start_encode_src: Option<PathBuf> = None;

        ScrollArea::vertical().id_salt("convert_menu_scroll").auto_shrink([false, false]).show(ui, |ui| {
            settings_section(ui, &p, card_cr, "Source Track", |ui| {
                if active_src.is_empty() {
                    ui.label(
                        RichText::new("No track selected. Choose a track from your library below.")
                            .size(12.5)
                            .color(p.text_muted),
                    );
                } else {
                    let src_name = Path::new(&active_src)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| active_src.clone());
                    ui.label(RichText::new(truncate_str(&src_name, 54)).size(13.5).strong().color(p.text_primary));
                }

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    let picker_lbl = if self.convert_picker_open { "Hide Track List" } else { "Choose Track..." };
                    if ui.button(picker_lbl).clicked() {
                        toggle_picker = true;
                    }
                    if self.convert_source.is_some()
                        && !status.path.is_empty()
                        && self.convert_source.as_deref() != Some(status.path.as_str())
                        && ui.button("Use Playing Track").clicked()
                    {
                        picked_src = Some(None);
                    }
                });

                if self.convert_picker_open {
                    ui.add_space(6.0);
                    ui.add_sized(
                        [ui.available_width(), 24.0],
                        TextEdit::singleline(&mut self.convert_filter).hint_text("Filter tracks..."),
                    );
                    ui.add_space(4.0);

                    let needle = self.convert_filter.trim().to_ascii_lowercase();
                    let filtered: Vec<&(String, String, String)> = self
                        .convert_tracks_cache
                        .iter()
                        .filter(|(pt, t, a)| {
                            needle.is_empty()
                                || t.to_ascii_lowercase().contains(&needle)
                                || a.to_ascii_lowercase().contains(&needle)
                                || pt.to_ascii_lowercase().contains(&needle)
                        })
                        .collect();

                    let row_h = 36.0;
                    ScrollArea::vertical()
                        .id_salt("convert_track_picker")
                        .max_height(190.0)
                        .auto_shrink([false, true])
                        .show_rows(ui, row_h, filtered.len(), |ui, range| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            let w = ui.available_width();
                            for idx in range {
                                let (pt, title, artist) = filtered[idx];
                                let sel = pt == &active_src;
                                let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), Sense::click());
                                let rp = ui.painter();
                                if sel {
                                    rp.rect_filled(rect, 4.0, with_alpha(ice, 22));
                                } else if resp.hovered() {
                                    rp.rect_filled(rect, 4.0, with_alpha(p.primary, 10));
                                }
                                let label = if artist.is_empty() {
                                    title.clone()
                                } else {
                                    format!("{title} — {artist}")
                                };
                                rp.text(
                                    Pos2::new(rect.left() + 8.0, rect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    truncate_str(&label, 56),
                                    FontId::new(12.5, fam.clone()),
                                    if sel { ice } else { p.text_primary },
                                );
                                if resp.clicked() {
                                    picked_src = Some(Some(pt.clone()));
                                }
                            }
                        });
                }
            });

            ui.add_space(10.0);

            settings_section(ui, &p, card_cr, "Output Format", |ui| {
                ui.horizontal_wrapped(|ui| {
                    for &fmt in ALL_PRESETS {
                        if ui.selectable_label(self.convert_format == fmt, fmt.label()).clicked() {
                            picked_fmt = Some(fmt);
                        }
                    }
                });
            });

            ui.add_space(10.0);

            settings_section(ui, &p, card_cr, "Encode", |ui| {
                if !active_src.is_empty() {
                    let out_dir = self.core.music_dir.lock().unwrap().join("Converted");
                    let preview = output_path_for(Path::new(&active_src), &out_dir, self.convert_format);
                    ui.label(
                        RichText::new(truncate_str(&preview.to_string_lossy(), 64))
                            .size(11.5)
                            .color(p.text_muted),
                    );
                    ui.add_space(6.0);
                }

                ui.horizontal(|ui| {
                    let can_run = !converting && !active_src.is_empty();
                    if ui
                        .add_enabled(can_run, egui::Button::new(format!("Encode .{}", self.convert_format.extension())))
                        .clicked()
                    {
                        start_encode_src = Some(PathBuf::from(&active_src));
                    }
                    let cmsg = self.core.convert_msg.lock().unwrap().clone();
                    if !cmsg.is_empty() {
                        ui.label(RichText::new(truncate_str(&cmsg, 48)).size(12.0).color(p.text_secondary));
                    }
                });

                if converting {
                    ui.add_space(6.0);
                    let frac = (self.core.convert_permille.load(Ordering::Relaxed) as f32 / 1000.0).clamp(0.0, 1.0);
                    let bw = ui.available_width();
                    let (brect, _) = ui.allocate_exact_size(Vec2::new(bw, 3.0), Sense::hover());
                    ui.painter().rect_filled(brect, 1.5, p.hairline);
                    ui.painter().rect_filled(
                        Rect::from_min_size(brect.min, Vec2::new(bw * frac, 3.0)),
                        1.5,
                        ice,
                    );
                    ui.ctx().request_repaint_after(Duration::from_millis(40));
                }
            });
            ui.add_space(16.0);
        });

        if toggle_picker {
            self.convert_picker_open = !self.convert_picker_open;
        }
        if let Some(choice) = picked_src {
            self.convert_source = choice;
            self.convert_picker_open = false;
        }
        if let Some(fmt) = picked_fmt {
            self.convert_format = fmt;
            self.save_setting("encode_format", fmt.short_id());
        }
        if let Some(src_path) = start_encode_src {
            self.core.trigger_convert(src_path, self.convert_format);
        }
    }

    /// Bootup-only branded splash: faceted translucent white & glacier-blue crystal prism + clean wordmark.
    /// Disappears completely after 1.55s (or immediately on tap) leaving the running UI 100% unbranded.
    fn draw_boot_splash(&mut self, ctx: &Context, full_rect: Rect, p: &Palette) {
        if self.boot_dismissed {
            return;
        }
        let start = *self.boot_start.get_or_insert_with(Instant::now);
        let elapsed = start.elapsed().as_secs_f32();
        if elapsed >= BOOT_SPLASH_SECS || ctx.input(|i| i.pointer.any_pressed()) {
            self.boot_dismissed = true;
            return;
        }

        let fade = if elapsed < BOOT_SPLASH_SECS - 0.24 {
            1.0
        } else {
            ((BOOT_SPLASH_SECS - elapsed) / 0.24).clamp(0.0, 1.0)
        };
        let ease = fade * fade;

        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Middle,
            Id::NULL.with("snowbeat_boot_splash"),
        ));
        painter.rect_filled(full_rect, 0.0, with_alpha(p.bg_base, (252.0 * ease) as u8));

        let c = Pos2::new(full_rect.center().x, full_rect.center().y - 22.0);
        paint_crystal_emblem(&painter, c, 92.0, ease);

        let fam = self.font_family();
        painter.text(
            Pos2::new(c.x, c.y + 68.0),
            egui::Align2::CENTER_CENTER,
            "S N O W B E A T",
            FontId::new(17.0, fam),
            with_alpha(p.text_primary, (235.0 * ease) as u8),
        );

        ctx.request_repaint_after(Duration::from_millis(16));
    }
}

/// A slider that ignores touches that aren't a deliberate slide along it (#225): it keeps its value until the finger
/// has moved 6 pt, and more along the slider than across. A scroll swipe that starts on it, or a stray tap, changes
/// nothing. `vertical` for sliders that run up and down.
fn guarded<T: Copy + Send + Sync + 'static>(ui: &mut Ui, v: &mut T, vertical: bool, add: impl FnOnce(&mut Ui, &mut T) -> egui::Response) -> egui::Response {
    let mut r = add(ui, v);
    let (key, ok_key) = (r.id.with("guard"), r.id.with("guard_ok"));
    let pressing = r.is_pointer_button_down_on();
    // the slider also applies the finger's spot on the frame it lifts
    let lifting = !pressing && r.interact_pointer_pos().is_some();
    if !pressing && !lifting {
        ui.data_mut(|d| {
            d.insert_temp(key, *v); // the value before any press
            d.remove_temp::<bool>(ok_key);
        });
        return r;
    }
    let ok = if pressing {
        let moved = ui.input(|i| Some(i.pointer.interact_pos()? - i.pointer.press_origin()?)).unwrap_or_default();
        let (along, across) = if vertical { (moved.y.abs(), moved.x.abs()) } else { (moved.x.abs(), moved.y.abs()) };
        // once a slide has started it stays a slide, even if the finger then wanders
        let ok = ui.data(|d| d.get_temp::<bool>(ok_key)).unwrap_or(false) || (along >= 6.0 && along > across);
        ui.data_mut(|d| d.insert_temp(ok_key, ok));
        ok
    } else {
        ui.data_mut(|d| d.remove_temp::<bool>(ok_key).unwrap_or(false))
    };
    if !ok
        && let Some(before) = ui.data(|d| d.get_temp::<T>(key))
    {
        *v = before;
        r.flags.remove(egui::response::Flags::CHANGED);
    }
    r
}

impl eframe::App for PlayerApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
        // egui only asks for the keyboard while the focused text box is on screen, so a box the keyboard pushes out of
        // view hid the keyboard, came back into view and showed it again, every frame (#228): keep asking while it has focus
        let ctx = ui.ctx();
        let focused = ctx.memory(|m| m.focused());
        match ctx.output(|o| o.ime) {
            Some(ime) => self.last_ime = focused.map(|id| (id, ime)),
            None => match self.last_ime {
                Some((id, ime)) if focused == Some(id) => ctx.output_mut(|o| o.ime = Some(ime)),
                _ => (self.last_ime, self.ime_scrolled) = (None, None),
            },
        }
    }
}

impl PlayerApp {
    fn draw(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        fonts::install(&ctx);
        if self.applied_font.as_deref() != Some(self.font_choice.as_str()) {
            fonts::set_main(&ctx, &self.font_choice);
            self.applied_font = Some(self.font_choice.clone());
        }
        let notice = self.core.notice.lock().unwrap().take();
        if let Some(msg) = notice {
            self.show_toast(msg, None);
        }
        self.sync_theme(&ctx);
        let (now, touched) = ctx.input(|i| (i.time, !i.events.is_empty() || i.pointer.any_down()));
        if touched {
            self.last_input = now;
        }
        let idle = (now - self.last_input) as f32;

        // every frame: a later window has a context of its own
        *self.core.ui_ctx.lock().unwrap() = Some(ctx.clone());
        if self.core.trim_pending.swap(false, Ordering::Relaxed) {
            self.thumbs.clear();
            self.art = None;
            self.art_requested_path.clear(); // the cover decodes again when Now Playing is next drawn
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) || self.core.back_pending.swap(false, Ordering::Relaxed) {
            let _ = self.handle_back();
        }
        // handle_back only declines on Now Playing; a tab change later in this frame repaints, refreshing this
        self.core.ui_can_back.store(self.tab != Tab::Playing || self.drawer || self.big || self.viz_full, Ordering::Relaxed);
        let want_screen_on = match self.keep_screen.as_str() {
            "1" => true,
            "playing" => self.core.engine.status().state == State::Playing,
            _ => false,
        };
        if self.screen_on_applied != Some(want_screen_on)
            && let Some(h) = self.core.screen_on_hook.lock().unwrap().clone()
        {
            h(want_screen_on);
            self.screen_on_applied = Some(want_screen_on);
        }

        let status = self.core.engine.status();
        self.sync_caches(&ctx, &status);

        let p = self.pal();
        let full_rect = ui.available_rect_before_wrap();

        if self.viz_full {
            self.draw_viz_full(ui, &status, &p);
            return;
        }
        if self.big {
            CentralPanel::default().frame(Frame::NONE.fill(p.bg_base).inner_margin(Margin::symmetric(12, 10))).show(ui, |ui| {
                self.draw_big(ui, &status);
            });
            self.draw_press_menu(&ctx);
            if status.state == State::Playing {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
            self.snow.draw(&ctx, full_rect, self.snow_mode, self.snow_density, self.snow_speed, idle);
            return;
        }

        Panel::top("top_bar")
            .resizable(false)
            .frame(Frame::NONE.fill(p.bg_base).inner_margin(Margin::symmetric(10, 6)))
            .show(ui, |ui| {
                self.draw_top_bar(ui);
            });

        Panel::bottom("bottom_dock")
            .resizable(false)
            .frame(
                Frame::NONE
                    .fill(p.bg_panel)
                    .stroke(Stroke::new(1.0, p.hairline))
                    .inner_margin(Margin::symmetric(6, 2)),
            )
            .show(ui, |ui| {
                self.draw_toast(ui);
                self.draw_mini_player(ui, &status);
                self.draw_bottom_nav(ui);
            });
        self.draw_playlist_dialog(&ctx);
        self.draw_delete_dialog(&ctx);
        self.draw_lyrics_editor(&ctx);
        self.draw_press_menu(&ctx);
        self.draw_drawer(&ctx);
        self.draw_tag_editor(&ctx);
        self.draw_smart_editor(&ctx);

        CentralPanel::default()
            .frame(Frame::NONE.fill(p.bg_base).inner_margin(Margin::symmetric(12, 4)))
            .show(ui, |ui| {
                // a new page (tab, or a list opened inside the library) eases in over 180 ms
                let key = match self.tab {
                    Tab::Library if self.search_open => "search".to_string(), // not once per typed letter
                    Tab::Library => format!("{:?}{}", self.page, self.active_browse_node()),
                    t => format!("{t:?}"),
                };
                if self.page_anim.0 != key {
                    let first = self.page_anim.0.is_empty();
                    self.page_anim = (key, (!first && self.animations).then(Instant::now));
                }
                if let Some(t0) = self.page_anim.1 {
                    let t = (t0.elapsed().as_secs_f32() / 0.18).min(1.0);
                    if t >= 1.0 {
                        self.page_anim.1 = None;
                    } else {
                        let e = 1.0 - (1.0 - t).powi(3); // ease out
                        ui.multiply_opacity(0.25 + 0.75 * e);
                        ui.add_space((1.0 - e) * 14.0);
                        ui.ctx().request_repaint();
                    }
                }
                match self.tab {
                    Tab::Playing => self.draw_now_playing(ui, &status),
                    Tab::Library => self.draw_library(ui, &status),
                    Tab::Queue => self.draw_queue(ui, &status),
                    Tab::Settings => self.draw_settings(ui, &status),
                    Tab::Convert => self.draw_convert(ui, &status),
                }
            });

        if status.state == State::Playing || self.core.scanning.load(Ordering::Relaxed) {
            ctx.request_repaint_after(Duration::from_millis(if idle > snow::IDLE_SECS { 200 } else { 50 }));
        }

        self.draw_boot_splash(&ctx, full_rect, &p);
        self.snow.draw(&ctx, full_rect, self.snow_mode, self.snow_density, self.snow_speed, idle);
    }
}

// =============================================================================
// Visual Helpers, Frosted Glass Placeholder Art & 4x Supersampled Crystal Icon
// =============================================================================

fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

/// Maps an item title to one of 27 alphabet fast-scroll buckets (`0 = '#'`, `1..=26 = 'A'..='Z'`).
fn alpha_slot(title: &str) -> usize {
    // lists sort "The Beatles" under B, so the rail does too
    let title = title.get(..4).filter(|p| p.eq_ignore_ascii_case("the ")).map_or(title, |_| &title[4..]);
    for ch in title.chars() {
        if ch.is_ascii_alphabetic() {
            return (ch.to_ascii_uppercase() as u8 - b'A') as usize + 1;
        }
        if ch.is_ascii_digit() {
            return 0;
        }
        if ch.is_alphabetic() {
            let up = ch.to_uppercase().next().unwrap_or(ch);
            if up.is_ascii_alphabetic() {
                return (up as u8 - b'A') as usize + 1;
            }
            return 0;
        }
    }
    0
}

/// The fast-scroll label for a title: its first letter or digit, as written ("日" for 日本, "É" for Éric),
/// skipping a leading "The ".
fn section_char(title: &str) -> char {
    let title = title.get(..4).filter(|p| p.eq_ignore_ascii_case("the ")).map_or(title, |_| &title[4..]);
    title
        .chars()
        .find(|c| c.is_alphanumeric())
        .map_or('#', |c| if c.is_ascii_digit() { '#' } else { c.to_uppercase().next().unwrap_or(c) })
}

fn slot_to_alpha_char(slot: usize) -> char {
    if (1..=26).contains(&slot) {
        (b'A' + (slot - 1) as u8) as char
    } else {
        '#'
    }
}

fn char_to_alpha_slot(ch: char) -> usize {
    if ch.is_ascii_alphabetic() {
        (ch.to_ascii_uppercase() as u8 - b'A') as usize + 1
    } else {
        0
    }
}

fn decode_art_off_thread(path: &str) -> DecodedArt {
    if path.is_empty() {
        return DecodedArt {
            path: String::new(),
            image: None,
            extracted_accent: None,
            blur: None,
        };
    }
    let Some(bytes) = decode::art(Path::new(path)) else {
        return DecodedArt {
            path: path.to_string(),
            image: None,
            extracted_accent: None,
            blur: None,
        };
    };
    let Ok(img) = image::load_from_memory(&bytes) else {
        return DecodedArt {
            path: path.to_string(),
            image: None,
            extracted_accent: None,
            blur: None,
        };
    };
    let small = img.resize_exact(12, 12, image::imageops::FilterType::Triangle).to_rgba8();
    let blur = Some(ColorImage::from_rgba_unmultiplied([12, 12], small.as_raw()));
    let thumb = img.thumbnail(512, 512).to_rgba8();
    let (w, h) = (thumb.width() as usize, thumb.height() as usize);
    let raw = thumb.into_raw();
    let extracted_accent = extract_vibrant_color(&raw);
    let cimg = ColorImage::from_rgba_unmultiplied([w, h], &raw);
    DecodedArt {
        path: path.to_string(),
        image: Some(cimg),
        extracted_accent,
        blur,
    }
}

fn extract_vibrant_color(rgba: &[u8]) -> Option<Color32> {
    let mut r_sum = 0u64;
    let mut g_sum = 0u64;
    let mut b_sum = 0u64;
    let mut weight = 0u64;
    for px in rgba.as_chunks::<4>().0.iter().step_by(13) {
        let (r, g, b) = (px[0] as i32, px[1] as i32, px[2] as i32);
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let sat = max - min;
        if max > 45 && max < 245 && sat > 28 {
            let w = (sat as u64) + 8;
            r_sum += (r as u64) * w;
            g_sum += (g as u64) * w;
            b_sum += (b as u64) * w;
            weight += w;
        }
    }
    if weight == 0 {
        return None;
    }
    let boost = |v: u64| ((v / weight) as f32 * 1.12 + 28.0).clamp(90.0, 255.0) as u8;
    Some(Color32::from_rgb(boost(r_sum), boost(g_sum), boost(b_sum)))
}

/// Renders embedded/folder album art, or an understated matte frosted-glass tile with subtle diagonal
/// crystalline sheen when untagged (no vinyl bullseye circles!).
fn draw_cover_art(ui: &mut Ui, rect: Rect, art: Option<&ArtCache>, pal: &Palette, ice: Color32, rounding: f32) {
    let p = ui.painter_at(rect);
    p.rect_filled(rect, rounding, pal.bg_card);

    if let Some(tex) = art.and_then(|a| a.tex.as_ref()) {
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        p.image(tex.id(), rect, uv, Color32::WHITE);
    } else {
        // Subtle diagonal crystalline glass refraction planes + quiet centered note glyph
        p.add(Shape::convex_polygon(
            vec![
                rect.left_top(),
                Pos2::new(rect.left() + rect.width() * 0.68, rect.top()),
                Pos2::new(rect.left() + rect.width() * 0.24, rect.bottom()),
                rect.left_bottom(),
            ],
            with_alpha(ice, 9),
            Stroke::NONE,
        ));
        p.add(Shape::convex_polygon(
            vec![
                Pos2::new(rect.left() + rect.width() * 0.34, rect.top()),
                Pos2::new(rect.left() + rect.width() * 0.56, rect.top()),
                Pos2::new(rect.left() + rect.width() * 0.14, rect.bottom()),
                rect.left_bottom(),
            ],
            with_alpha(pal.primary, 7),
            Stroke::NONE,
        ));
        let glyph_s = (rect.width() * 0.22).clamp(14.0, 56.0);
        let glyph_r = Rect::from_center_size(rect.center(), Vec2::splat(glyph_s));
        paint_icon(&p, glyph_r, Icon::Note, with_alpha(pal.text_muted, 95));
    }

    p.rect_stroke(rect, rounding, Stroke::new(1.0, with_alpha(pal.primary, 18)), StrokeKind::Inside);
}

/// The long-press menu's possible entries: (setting key, label).
/// The Now Playing tempo/key label's target: "songs like this" radio.
const SONIC_RADIO: &str = "\u{1f}sonic_radio";

const PRESS_ACTIONS: [(&str, &str); 8] = [
    ("radio", "Songs like this"),
    ("adventure", "Sonic Adventure to this song"),
    ("next", "Play next"),
    ("queue", "Add to queue"),
    ("playlist", "Add to playlist"),
    ("lyrics", "Edit lyrics"),
    ("select", "Select several"),
    ("delete", "Delete…"),
];

fn settings_section(ui: &mut Ui, pal: &Palette, rounding: f32, heading: &str, body: impl FnOnce(&mut Ui)) {
    Frame::NONE
        .fill(pal.bg_card)
        .stroke(Stroke::new(1.0, pal.hairline))
        .corner_radius(rounding)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_max_width(ui.available_width());
            ui.label(RichText::new(heading).size(15.0).strong().color(pal.text_primary));
            ui.add_space(6.0);
            body(ui);
        });
}

/// The app's version (versionName in android/AndroidManifest.xml, read by build.rs).
pub const VERSION: &str = env!("SNOWBEAT_VERSION");

/// Where the update check is.
#[derive(Clone, Default)]
enum UpdateJob {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Found(player_core::update::Release),
    Downloading(u64, u64),
    /// Downloaded and checked; handed to Android's installer.
    Installing,
    Failed(String),
}

/// A Settings section as a card that opens when its heading is tapped, one at a time, so Settings reads as a short
/// list of sections (#225).
fn settings_fold(ui: &mut Ui, pal: &Palette, rounding: f32, heading: &str, body: impl FnOnce(&mut Ui)) {
    let open_id = egui::Id::unique("settings_open");
    let open = ui.data(|d| d.get_temp::<String>(open_id)).as_deref() == Some(heading);
    Frame::NONE
        .fill(pal.bg_card)
        .stroke(Stroke::new(1.0, pal.hairline))
        .corner_radius(rounding)
        .inner_margin(Margin::symmetric(14, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_max_width(ui.available_width());
            let (rect, r) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 34.0), Sense::click());
            let arrow = if open { "⏷" } else { "⏵" };
            let color = if open { pal.text_primary } else { pal.text_secondary };
            ui.painter().text(rect.left_center(), egui::Align2::LEFT_CENTER, format!("{arrow}  {heading}"), egui::FontId::proportional(15.0), color);
            if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                ui.data_mut(|d| if open { d.remove_temp::<String>(open_id); } else { d.insert_temp(open_id, heading.to_string()); });
            }
            if open {
                ui.add_space(4.0);
                body(ui);
                ui.add_space(8.0);
            }
        });
}

/// "PLAYLISTS" → "Playlists".
fn title_case(s: &str) -> String {
    let low = s.to_lowercase();
    let mut c = low.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

fn fmt_ms(ms: u64) -> String {
    let total_s = ms / 1000;
    let m = total_s / 60;
    let s = total_s % 60;
    format!("{m}:{s:02}")
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

/// 4x-supersampled RGBA crystalline prism app icon (white & pale glacier-blue faceted crystal on deep midnight glass).
pub fn generate_app_icon_rgba(size: u32) -> Vec<u8> {
    let ss = 4usize;
    let hi = size as usize * ss;
    let mut hi_buf = vec![0u8; hi * hi * 4];
    let c = (hi as f32 - 1.0) * 0.5;
    let half = hi as f32 * 0.46;
    let corner = hi as f32 * 0.22;
    let r = hi as f32 * 0.30;

    let pt_in_poly = |px: f32, py: f32, poly: &[(f32, f32)]| -> bool {
        let mut inside = false;
        let mut j = poly.len() - 1;
        for i in 0..poly.len() {
            let (xi, yi) = poly[i];
            let (xj, yj) = poly[j];
            if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi + 1e-6) + xi) {
                inside = !inside;
            }
            j = i;
        }
        inside
    };

    let blend = |px: &mut [u8], sr: u8, sg: u8, sb: u8, sa: f32| {
        let sa = sa.clamp(0.0, 1.0);
        let da = px[3] as f32 / 255.0;
        let oa = sa + da * (1.0 - sa);
        if oa > 0.0 {
            px[0] = ((sr as f32 * sa + px[0] as f32 * da * (1.0 - sa)) / oa).round() as u8;
            px[1] = ((sg as f32 * sa + px[1] as f32 * da * (1.0 - sa)) / oa).round() as u8;
            px[2] = ((sb as f32 * sa + px[2] as f32 * da * (1.0 - sa)) / oa).round() as u8;
            px[3] = (oa * 255.0).round() as u8;
        }
    };

    let top = (c, c - r);
    let up_r = (c + r * 0.76, c - r * 0.42);
    let dn_r = (c + r * 0.76, c + r * 0.42);
    let bot = (c, c + r);
    let dn_l = (c - r * 0.76, c + r * 0.42);
    let up_l = (c - r * 0.76, c - r * 0.42);
    let apex = (c + r * 0.34, c);
    let ridge_u = (c - r * 0.24, c - r * 0.38);
    let ridge_d = (c - r * 0.24, c + r * 0.38);

    let outer_hex = [top, up_r, dn_r, bot, dn_l, up_l];
    let f_top_l = [top, ridge_u, up_l];
    let f_top_r = [top, up_r, apex, ridge_u];
    let f_bot_r = [apex, up_r, dn_r, bot, ridge_d];
    let f_bot_l = [up_l, ridge_u, ridge_d, dn_l];
    let f_core = [ridge_u, apex, ridge_d];

    for y in 0..hi {
        for x in 0..hi {
            let fx = x as f32;
            let fy = y as f32;
            let dx = (fx - c).abs() - (half - corner);
            let dy = (fy - c).abs() - (half - corner);
            let sdf = dx.max(0.0).hypot(dy.max(0.0)) + dx.min(0.0).max(dy.min(0.0)) - corner;
            if sdf > 0.0 {
                continue;
            }
            let px = &mut hi_buf[(y * hi + x) * 4..(y * hi + x) * 4 + 4];
            let rad = ((fx - c).hypot(fy - c) / half).clamp(0.0, 1.0);
            blend(
                px,
                (17.0 - 7.0 * rad) as u8,
                (24.0 - 10.0 * rad) as u8,
                (37.0 - 15.0 * rad) as u8,
                1.0,
            );
            if sdf > -2.4 {
                blend(px, 185, 216, 252, 0.32);
            }
            let glow_d = (fx - c).hypot(fy - c) / (r * 1.25);
            if glow_d < 1.0 {
                blend(px, 155, 200, 250, (1.0 - glow_d) * 0.16);
            }
            if pt_in_poly(fx, fy, &outer_hex) {
                blend(px, 136, 188, 248, 0.22);
            }
            if pt_in_poly(fx, fy, &f_top_l) {
                blend(px, 246, 252, 255, 0.62);
            }
            if pt_in_poly(fx, fy, &f_top_r) {
                blend(px, 180, 218, 255, 0.42);
            }
            if pt_in_poly(fx, fy, &f_bot_r) {
                blend(px, 114, 170, 238, 0.34);
            }
            if pt_in_poly(fx, fy, &f_bot_l) {
                blend(px, 208, 232, 255, 0.36);
            }
            if pt_in_poly(fx, fy, &f_core) {
                blend(px, 255, 255, 255, 0.94);
            }
        }
    }

    // Downsample 4x -> 1x box filter
    let n = size as usize;
    let mut out = vec![0u8; n * n * 4];
    for y in 0..n {
        for x in 0..n {
            let (mut sr, mut sg, mut sb, mut sa) = (0u32, 0u32, 0u32, 0u32);
            for sy in 0..ss {
                for sx in 0..ss {
                    let p = &hi_buf[((y * ss + sy) * hi + (x * ss + sx)) * 4..];
                    sr += p[0] as u32;
                    sg += p[1] as u32;
                    sb += p[2] as u32;
                    sa += p[3] as u32;
                }
            }
            let div = (ss * ss) as u32;
            let dst = &mut out[(y * n + x) * 4..(y * n + x) * 4 + 4];
            dst[0] = (sr / div) as u8;
            dst[1] = (sg / div) as u8;
            dst[2] = (sb / div) as u8;
            dst[3] = (sa / div) as u8;
        }
    }
    out
}


const LIKED: Color32 = Color32::from_rgb(88, 204, 120);
const DISLIKED: Color32 = Color32::from_rgb(236, 96, 96);

/// A rating button's (background, icon) colours: the rating's colour on a disc of it when set, else plain.
fn rated(on: bool, col: Color32, off: Color32) -> (Color32, Color32) {
    if on { (Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 46), col) } else { (Color32::TRANSPARENT, off) }
}

/// The measurement (grey), the target (faint) and the result with the correction (ice), 20 Hz–20 kHz, ±15 dB.
fn room_graph(ui: &mut Ui, resp: &player_core::roomeq::Response, fit: &player_core::dsp::ParametricEq, p: &Palette) {
    use player_core::roomeq::{filter_db, target};
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 130.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_stroke(rect, 4.0, egui::Stroke::new(1.0, p.hairline), egui::StrokeKind::Inside);
    let at = |f: f32, db: f32| {
        egui::pos2(rect.left() + rect.width() * (f / 20.0).log2() / 1000f32.log2(), rect.center().y - rect.height() / 2.0 * (db / 15.0).clamp(-1.0, 1.0))
    };
    for f in [100.0, 1000.0, 10_000.0] {
        painter.line_segment([at(f, 15.0), at(f, -15.0)], egui::Stroke::new(1.0, p.hairline));
        painter.text(at(f, -15.0), egui::Align2::LEFT_BOTTOM, if f < 1000.0 { "100" } else if f < 10_000.0 { "1k" } else { "10k" }, FontId::proportional(10.0), p.text_muted);
    }
    let line = |pts: Vec<egui::Pos2>, c: Color32, w: f32| painter.add(egui::Shape::line(pts, egui::Stroke::new(w, c)));
    line(resp.iter().map(|&(f, _)| at(f, target(f))).collect(), p.hairline, 2.0);
    line(resp.iter().map(|&(f, db)| at(f, db)).collect(), p.text_muted, 1.0);
    line(resp.iter().map(|&(f, db)| at(f, db + fit.filters.iter().map(|x| filter_db(x, f)).sum::<f32>())).collect(), p.ice, 1.5);
    ui.label(RichText::new(format!("Measured (grey), corrected (blue) with {} filters, target (faint)", fit.filters.len())).size(11.0).color(p.text_muted));
}

#[cfg(test)]
mod page_tests {
    use super::*;

    #[test]
    fn library_pages_follow_the_setting() {
        assert_eq!(parse_pages(None), LIB_PAGES.to_vec());
        assert_eq!(parse_pages(Some("folders,all,bogus")), [LibPage::Folders, LibPage::Tracks]);
        assert_eq!(parse_pages(Some("bogus")), LIB_PAGES.to_vec());
    }
}

#[cfg(test)]
mod fast_scroll_tests {
    #[test]
    fn section_char_uses_the_first_letter_as_written() {
        let c = super::section_char;
        assert_eq!([c("The Beatles"), c("éric"), c("日本の歌"), c("2Pac"), c("...And Justice"), c("")], ['B', 'É', '日', '#', 'A', '#']);
    }
}

/// A small bar chart of counts (one series): thin bars with rounded tops, the peak labelled, the exact value on hover.
fn bar_strip(ui: &mut Ui, p: &Palette, title: &str, values: &[i64], labels: &[&str], label_every: usize) {
    ui.add_space(6.0);
    ui.label(RichText::new(title).size(12.5).color(p.text_muted));
    let (h, axis_h) = (56.0, 14.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width().min(420.0), h + axis_h), Sense::hover());
    let max = values.iter().copied().max().unwrap_or(0).max(1) as f32;
    let n = values.len().max(1) as f32;
    let slot = rect.width() / n;
    let gap = 2.0;
    let painter = ui.painter_at(rect.expand(2.0));
    let base = rect.top() + h;
    painter.line_segment([Pos2::new(rect.left(), base), Pos2::new(rect.right(), base)], Stroke::new(1.0, p.hairline));
    let peak = values.iter().enumerate().max_by_key(|(_, v)| **v).map(|(i, _)| i);
    for (i, &v) in values.iter().enumerate() {
        let x0 = rect.left() + i as f32 * slot + gap / 2.0;
        let bh = (v as f32 / max * (h - 12.0)).max(if v > 0 { 2.0 } else { 0.0 });
        let bar = Rect::from_min_max(Pos2::new(x0, base - bh), Pos2::new(x0 + slot - gap, base));
        let r = ((slot - gap) / 2.0).min(4.0) as u8;
        painter.rect_filled(bar, egui::CornerRadius { nw: r, ne: r, sw: 0, se: 0 }, p.ice);
        let label = labels.get(i).copied().unwrap_or("");
        let hit = Rect::from_min_max(Pos2::new(x0 - gap / 2.0, rect.top()), Pos2::new(x0 + slot - gap / 2.0, base));
        ui.interact(hit, ui.scope_id().with((title, i)), Sense::hover()).on_hover_text(format!("{label}: {v} plays"));
        if i % label_every.max(1) == 0 {
            painter.text(Pos2::new(x0 + (slot - gap) / 2.0, base + 2.0), egui::Align2::CENTER_TOP, label, FontId::proportional(10.0), p.text_muted);
        }
        if Some(i) == peak && v > 0 {
            painter.text(Pos2::new(x0 + (slot - gap) / 2.0, base - bh - 1.0), egui::Align2::CENTER_BOTTOM, v.to_string(), FontId::proportional(10.0), p.text_secondary);
        }
    }
}

#[cfg(test)]
mod start_page_tests {
    use super::*;

    #[test]
    fn start_page_setting_picks_the_screen() {
        assert_eq!(start_tab(""), (Tab::Playing, LibPage::Tracks));
        assert_eq!(start_tab("queue").0, Tab::Queue);
        assert_eq!(start_tab("playlists"), (Tab::Library, LibPage::Playlists));
        assert_eq!(start_tab("gone"), (Tab::Library, LibPage::Tracks));
        assert_eq!(title_case("PLAYLISTS"), "Playlists");
    }
}

#[cfg(test)]
mod import_tests {
    use super::*;

    #[test]
    fn tag_edits_are_written_into_the_file() {
        use player_core::tagwrite::{Field, TagEdit};
        let root = std::env::temp_dir().join(format!("player-ui-tags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let music = root.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let song = music.join("s.flac");
        let pcm: Vec<f32> = (0..44_100).flat_map(|i| [(i as f32 * 0.05).sin() * 0.2; 2]).collect();
        player_core::encode::encode_pcm(&pcm, 44_100, &player_core::decode::Tags::default(), &song, EncodeFormat::Flac).unwrap();
        let core = CoreContext::new(root.join("data"), music.clone(), None);
        core.write_tags(vec![(song.clone(), TagEdit { text: vec![(Field::Artist, "Written".into())], ..TagEdit::default() })]);
        let t0 = Instant::now();
        while player_core::decode::Decoder::open(&song).map(|d| d.tags.artist).unwrap_or_default() != "Written" {
            assert!(t0.elapsed() < Duration::from_secs(5), "not written");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300)); // let the rescan it starts finish
        drop(core);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tag_save_cut_off_partway_keeps_the_good_copy() {
        let root = std::env::temp_dir().join(format!("player-ui-tagcut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (music, stage) = (root.join("music"), root.join("data").join("tagwrite"));
        std::fs::create_dir_all(&music).unwrap();
        let core = CoreContext::new(root.join("data"), music.clone(), None);
        std::fs::create_dir_all(&stage).unwrap();
        // 1 was cut off, 2 is whole after all, 3 was never begun, 4 is another song by now
        for (k, ext, on_disk) in [(1, "busy", vec![1; 3]), (2, "busy", vec![1; 10]), (3, "bin", vec![1; 8]), (4, "busy", vec![2; 5])] {
            std::fs::write(music.join(format!("{k}.mp3")), on_disk).unwrap();
            std::fs::write(stage.join(format!("7-{k}.{ext}")), [1; 10]).unwrap();
            std::fs::write(stage.join(format!("7-{k}.path")), music.join(format!("{k}.mp3")).to_string_lossy().as_bytes()).unwrap();
        }
        core.files_written(0);
        assert!(stage.join("7-1.busy").exists() && !stage.join("7-3.bin").exists() && !stage.join("7-3.path").exists());
        assert_eq!(core.unfinished_tag_writes(), vec![format!("{}\t{}", music.join("1.mp3").display(), stage.join("7-1.busy").display())]);
        assert!(!stage.join("7-2.busy").exists() && !stage.join("7-4.busy").exists());
        drop(core);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn autoeq_file_loads_by_its_headphone_name_and_is_kept() {
        let root = std::env::temp_dir().join(format!("player-ui-peq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("music")).unwrap();
        let core = CoreContext::new(root.join("data"), root.join("music"), None);
        core.load_parametric("Sennheiser HD 600 ParametricEQ.txt", "Preamp: -3 dB\nFilter 1: ON PK Fc 100 Hz Gain 2 dB Q 1.0\n");
        assert_eq!(core.engine.parametric_name().as_deref(), Some("Sennheiser HD 600"));
        assert!(core.open_lib().unwrap().get_setting("peq").unwrap().starts_with("Sennheiser HD 600\nPreamp"));
        // a car tuned with REW is kept for its own Bluetooth device; others fall back to the one above
        core.set_output("bt|Corolla · AAC");
        assert_eq!(core.engine.parametric_name().as_deref(), Some("Sennheiser HD 600"), "no car file yet: the usual one");
        core.load_parametric("Corolla.txt", "Filter 1: ON PK Fc 63.0 Hz Gain -5.0 dB Q 4.00\n");
        core.set_output("bt|Space A40 · LDAC");
        assert_eq!(core.engine.parametric_name().as_deref(), Some("Sennheiser HD 600"));
        core.clear_parametric();
        assert_eq!(core.engine.parametric_name(), None, "off for the earbuds only");
        core.set_output("bt|Corolla · SBC");
        assert_eq!(core.engine.parametric_name().as_deref(), Some("Corolla"));
        core.set_output("bt|Space A40 · LDAC");
        assert_eq!(core.engine.parametric_name(), None);
        player_core::library::OUTPUT.lock().unwrap().clear();
        drop(core);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rating_phrases_say_how_long() {
        let now = 1_000_000;
        let st = |days: i64, review: bool| TrackStats { cooldown_until: now + days * 86_400, review, ..TrackStats::default() };
        assert_eq!(CoreContext::rating_phrase(1, &st(0, false), now), "Liked");
        assert_eq!(CoreContext::rating_phrase(-1, &st(30, false), now), "Resting for a month");
        assert_eq!(CoreContext::rating_phrase(-1, &st(90, false), now), "Resting for three months");
        assert_eq!(CoreContext::rating_phrase(-1, &st(7, false), now), "Resting for 7 days");
        assert_eq!(CoreContext::rating_phrase(-1, &st(0, true), now), "Hidden until you review it");
    }

    #[test]
    fn system_playlists_become_m3u_files_once() {
        let root = std::env::temp_dir().join(format!("player-sysimport-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let music = root.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let core = CoreContext::new(root.join("data"), music.clone(), None);
        let song = music.join("a.flac").to_string_lossy().into_owned();
        core.import_system_playlists(&format!("Road Trip\t{song}\nEmpty\n"));
        let pl = music.join("Playlists").join("Road Trip.m3u8");
        assert!(std::fs::read_to_string(&pl).unwrap().contains("a.flac"));
        core.import_system_playlists(&format!("Road Trip\t{song}\n"));
        assert_eq!(std::fs::read_dir(music.join("Playlists")).unwrap().count(), 1, "no duplicate");
        drop(core);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod slider_guard_tests {
    use super::guarded;
    use egui::{Event, PointerButton, Pos2, RawInput, Rect, vec2};

    /// Runs frames with these pointer events (one list per frame) over a 200 pt slider; the value after.
    fn drive(frames: &[Vec<Event>]) -> f32 {
        let ctx = egui::Context::default();
        let mut v = 5.0f32;
        let mut rect = Rect::NOTHING;
        let frame = |events: Vec<Event>, v: &mut f32, rect: &mut Rect| {
            let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0))), events, ..Default::default() };
            ctx.run_ui(input, |ui| {
                ui.spacing_mut().slider_width = 200.0;
                *rect = guarded(ui, v, false, |ui, v| ui.add(egui::Slider::new(v, 0.0..=10.0))).rect;
            })
            .textures_delta
            .clear();
        };
        frame(vec![], &mut v, &mut rect);
        for evs in frames {
            frame(evs.clone(), &mut v, &mut rect);
        }
        frame(vec![], &mut v, &mut rect);
        v
    }

    fn at(x: f32, y: f32) -> Pos2 {
        Pos2::new(x, y)
    }

    fn press(p: Pos2, down: bool) -> Event {
        Event::PointerButton { pos: p, button: PointerButton::Primary, pressed: down, modifiers: Default::default() }
    }

    #[test]
    fn swipes_across_and_taps_leave_it_alone_slides_along_move_it() {
        // the slider's track starts near x=8 and is 200 wide, centred on y≈10
        let y = 10.0;
        let swipe_down = vec![
            vec![Event::PointerMoved(at(30.0, y)), press(at(30.0, y), true)],
            vec![Event::PointerMoved(at(32.0, y + 40.0))],
            vec![Event::PointerMoved(at(33.0, y + 120.0))],
            vec![press(at(33.0, y + 120.0), false)],
        ];
        assert_eq!(drive(&swipe_down), 5.0, "a scroll swipe starting on it");
        let tap = vec![vec![Event::PointerMoved(at(30.0, y)), press(at(30.0, y), true)], vec![press(at(30.0, y), false)]];
        assert_eq!(drive(&tap), 5.0, "a stray tap");
        let slide = vec![
            vec![Event::PointerMoved(at(108.0, y)), press(at(108.0, y), true)],
            vec![Event::PointerMoved(at(150.0, y + 2.0))],
            vec![Event::PointerMoved(at(190.0, y + 3.0))],
            vec![press(at(190.0, y + 3.0), false)],
        ];
        assert!(drive(&slide) > 8.0, "a slide along it moves it");
    }
}

/// "44.1" / "48" / "96"
fn khz(rate: u32) -> String {
    let k = rate as f32 / 1000.0;
    if k.fract() == 0.0 { format!("{k:.0}") } else { format!("{k:.1}") }
}

/// The file's average bitrate from its size and length (tags and art included, so a little high for small files).
fn kbps(path: &str, dur_ms: u64) -> Option<u64> {
    if dur_ms < 1000 || path.contains("://") {
        return None;
    }
    // once per song: the line redraws every frame and a file lookup on Android's shared storage is slow
    thread_local!(static LAST: std::cell::RefCell<(String, Option<u64>)> = Default::default());
    LAST.with_borrow_mut(|(p, size)| {
        if p != path {
            *p = path.to_string();
            *size = std::fs::metadata(path).ok().map(|m| m.len());
        }
        size.map(|b| b * 8 / dur_ms)
    })
}

/// 1 mono, 2 stereo, 6 "5.1", 8 "7.1", others "N ch"; 0 = not known.
fn channels_name(n: u16) -> Option<String> {
    Some(match n {
        0 => return None,
        1 => "mono".into(),
        2 => "stereo".into(),
        3 => "3.0".into(),
        6 => "5.1".into(),
        8 => "7.1".into(),
        n => format!("{n} ch"),
    })
}

#[cfg(test)]
mod format_line_tests {
    use super::*;

    #[test]
    fn names_rates_and_channels() {
        assert_eq!(khz(44_100), "44.1");
        assert_eq!(khz(48_000), "48");
        assert_eq!(channels_name(6).as_deref(), Some("5.1"));
        assert_eq!(channels_name(0), None);
        assert_eq!(kbps("nope.mp3", 500), None);
    }
}
