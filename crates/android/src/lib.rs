//! Android entry points:
//! 1. `Java_app_carplayer_Native_*` JNI methods used by `PlaybackService` and `MainActivity`.
//! 2. `android_main(AndroidApp)` used by `MainActivity` (`android.app.NativeActivity`) to render the `egui` UI
//!    and Antigravity snowfall effect in the same process as `PlaybackService`.

#[cfg(target_os = "android")]
mod jni_glue {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    use android_activity::AndroidApp;
    use jni::EnvUnowned;
    use jni::errors::{Error, ThrowRuntimeExAndDefault};
    use jni::objects::{JClass, JFloatArray, JObject, JString};
    use jni::sys::{jboolean, jbyte, jint, jlong};
    use player_core::decode;
    use player_core::engine::{Cmd, State};
    use player_ui::{CoreContext, PlayerApp};

    static CORE: OnceLock<Arc<CoreContext>> = OnceLock::new();
    static HOOKS_SET: OnceLock<()> = OnceLock::new();
    /// Signals `PlaybackService.watch()` that playback was started from the `egui` UI so Java acquires AudioFocus
    /// and promotes `PlaybackService` to a `mediaPlayback` foreground service.
    static UI_PLAY_FLAG: AtomicBool = AtomicBool::new(false);

    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_write(prio: i32, tag: *const std::ffi::c_char, text: *const std::ffi::c_char) -> i32;
    }

    /// To logcat, tag CarPlayer, level info.
    fn log(m: &str) {
        let m = std::ffi::CString::new(m).unwrap_or_default();
        unsafe { __android_log_write(4, c"CarPlayer".as_ptr(), m.as_ptr()) };
    }

    fn install_hooks() {
        HOOKS_SET.get_or_init(|| {
            // A panic on any thread is otherwise invisible: Android discards stderr.
            std::panic::set_hook(Box::new(|p| log(&format!("panic: {p}"))));
            player_core::engine::set_log(log);
        });
    }

    fn ensure_core(files_dir: PathBuf, music_dir: PathBuf) -> &'static Arc<CoreContext> {
        install_hooks();
        CORE.get_or_init(|| {
            let lastfm = Some(music_dir.join("lastfm_export")).filter(|p| p.is_dir());
            let ctx = CoreContext::new(files_dir, music_dir, lastfm);
            ctx.set_on_play_hook(Arc::new(|| {
                UI_PLAY_FLAG.store(true, Ordering::Relaxed);
            }));
            ctx
        })
    }

    fn core() -> &'static Arc<CoreContext> {
        ensure_core(PathBuf::from("/data/user/0/app.carplayer/files"), PathBuf::from("/storage/emulated/0/Music"))
    }

    /// `init(String filesDir, String musicDir)`: once per process, before anything plays.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_init<'a>(
        mut env: EnvUnowned<'a>,
        _c: JClass<'a>,
        dir: JString<'a>,
        music: JString<'a>,
    ) {
        let pair = env
            .with_env(|env| -> Result<(String, String), Error> { Ok((dir.try_to_string(env)?, music.try_to_string(env)?)) })
            .resolve::<ThrowRuntimeExAndDefault>();
        if !pair.0.is_empty() {
            ensure_core(PathBuf::from(pair.0), PathBuf::from(pair.1));
        }
    }

    /// `rescan()`: triggers a non-blocking incremental SQLite scan (e.g. right after `READ_MEDIA_AUDIO` is granted).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_rescan<'a>(_env: EnvUnowned<'a>, _c: JClass<'a>) {
        core().trigger_scan();
    }

    /// The most songs a car list shows: Android Auto takes a list in one binder message (about 1 MB).
    const CAR_SONGS: usize = 100;

    /// `String browse(String parent)`: SQLite browse children for Android Auto (`"root"` maps to `""`).
    /// When browsing `"root"` while a song is playing, pins the playing track's Album, Artist, and Folder at the top.
    /// One item per line: `id \t title \t subtitle \t playable(1|0)`.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_browse<'a>(
        mut env: EnvUnowned<'a>,
        _c: JClass<'a>,
        parent: JString<'a>,
    ) -> JObject<'a> {
        env.with_env(|env| -> Result<JObject<'a>, Error> {
            let p = parent.try_to_string(env)?;
            let node = if p == "root" { "" } else { p.as_str() };
            let cur_path = core().engine.status().path;
            let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
            let lines = match core().open_lib().and_then(|l| {
                let mut items = l.children_with_current(node, &cur_path)?;
                // a song list starts with Shuffle (all of them, one tap, no scrolling while driving); past
                // CAR_SONGS it lists only the songs that fit best with what is playing and played lately
                let songs = items.iter().filter(|i| i.id.contains(player_core::library::TRACK)).count();
                if songs > CAR_SONGS {
                    items = l.car_picks(items, &cur_path, CAR_SONGS, player_core::library::now_unix())?;
                }
                if songs > 1 {
                    let id = format!("shuffle{}{p}", player_core::library::SEP);
                    items.insert(0, player_core::library::Item { id, title: "Shuffle".into(), subtitle: format!("{songs} songs"), playable: true });
                }
                Ok(items)
            }) {
                Ok(items) => items
                    .into_iter()
                    .map(|i| format!("{}\t{}\t{}\t{}", i.id, clean(&i.title), clean(&i.subtitle), u8::from(i.playable)))
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(e) => {
                    log(&format!("browse {node} failed: {e}"));
                    String::new()
                }
            };
            Ok(env.new_string(lines)?.into())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `String queueItems()`: window of up to 150 active queue entries around the playing index for Android Auto's
    /// MediaSession queue drawer (`index \t title \t artist` per line).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_queueItems<'a>(
        mut env: EnvUnowned<'a>,
        _c: JClass<'a>,
    ) -> JObject<'a> {
        env.with_env(|env| -> Result<JObject<'a>, Error> {
            let c = core();
            let paths = c.engine.queue();
            let cur = c.engine.status().index;
            let start = cur.saturating_sub(25);
            let end = (start + 150).min(paths.len());
            let titles_map = c.open_lib().ok().map(|l| l.all_titles_map()).unwrap_or_default();
            let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
            let mut lines = Vec::with_capacity(end.saturating_sub(start));
            for (idx, p) in paths.iter().enumerate().take(end).skip(start) {
                let ps = p.to_string_lossy();
                let (title, artist) = if let Some((t, a)) = titles_map.get(ps.as_ref()) {
                    (t.clone(), a.clone())
                } else {
                    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    (stem, String::new())
                };
                lines.push(format!("{idx}\t{}\t{}", clean(&title), clean(&artist)));
            }
            Ok(env.new_string(lines.join("\n"))?.into())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `boolean playItem(String id)`: plays a browse node, track id, `"shuffle"`, or `"search\u001f<query>"`.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_playItem<'a>(
        mut env: EnvUnowned<'a>,
        _c: JClass<'a>,
        id: JString<'a>,
    ) -> jboolean {
        let id = env.with_env(|env| id.try_to_string(env)).resolve::<ThrowRuntimeExAndDefault>();
        match core().play_item(&id) {
            Ok(ok) => ok,
            Err(e) => {
                log(&format!("playItem {id} failed: {e}"));
                false
            }
        }
    }

    /// `cmd(int c, long arg)`: 0 play, 1 pause, 2 stop, 3 next, 4 previous, 5 seek to `arg` ms, 6 jump to queue `arg`.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_cmd<'a>(_env: EnvUnowned<'a>, _c: JClass<'a>, c: jint, arg: jlong) {
        let c = match c {
            0 => Cmd::Play,
            1 => Cmd::Pause,
            2 => Cmd::Stop,
            3 => Cmd::Next,
            4 => Cmd::Prev,
            5 => Cmd::Seek(arg.max(0) as u64),
            6 => Cmd::JumpTo(arg.max(0) as usize),
            7 => Cmd::Reshuffle,
            8 => Cmd::SetRepeat(core().engine.status().repeat.cycle()),
            // seek by arg ms from here
            9 => Cmd::Seek((core().engine.status().pos_ms as i64 + arg).max(0) as u64),
            10 => return core().engine.reopen_output(arg as i32),
            _ => return,
        };
        core().engine.send(c);
    }

    /// `String waitStatus(long seq, long ms)`: blocks up to `ms` for a change past `seq`, flushes completed/skipped outcomes,
    /// and returns tab-separated: `seq state index posMs durMs path title artist album error liked uiPlay`.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_waitStatus<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, seq: jlong, ms: jlong) -> JObject<'a> {
        let c = core();
        let s = c.engine.wait(seq as u64, Duration::from_millis(ms.max(100) as u64));
        c.flush_outcomes();
        let st = match s.state {
            State::Stopped => 0,
            State::Playing => 1,
            State::Paused => 2,
        };
        // asked every second, all day: the library is only opened when the song or the library changed
        static LIKED: Mutex<(String, u64, bool)> = Mutex::new((String::new(), 0, false));
        let rev = c.db_rev.load(Ordering::Relaxed);
        let mut last = LIKED.lock().unwrap();
        if last.0 != s.path || last.1 != rev {
            let liked = !s.path.is_empty() && c.open_lib().ok().and_then(|l| l.track_stats(&s.path).ok()).is_some_and(|ts| ts.likes > 0);
            *last = (s.path.clone(), rev, liked);
        }
        let liked = last.2;
        drop(last);
        let ui_play = UI_PLAY_FLAG.swap(false, Ordering::Relaxed);
        let pause_noisy = c.pause_on_noisy.load(Ordering::Relaxed);
        let auto_hide_nav = c.auto_hide_nav.load(Ordering::Relaxed);
        let clean = |x: &str| x.replace(['\t', '\n', '\r'], " ");
        let line = format!(
            "{}\t{st}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            s.seq,
            s.index,
            s.pos_ms,
            s.dur_ms,
            clean(&s.path),
            clean(&s.tags.title),
            clean(&s.tags.artist),
            clean(&s.tags.album),
            clean(&s.error),
            u8::from(liked),
            u8::from(ui_play),
            s.queue_seq,
            u8::from(pause_noisy),
            u8::from(auto_hide_nav),
            s.rate,
        );
        env.with_env(|env| -> Result<JObject<'a>, Error> { Ok(env.new_string(line)?.into()) })
            .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `rate(int v)`: +1 likes the playing track (Car Keepers), -1 dislikes it (cooldown / Review list) and skips.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_rate<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, v: jint) -> JObject<'a> {
        env.with_env(|env| -> Result<JObject<'a>, Error> {
            // what was done, in words, for the spoken confirmation
            let said = core().rate_current(v).map(|(_, st)| CoreContext::rating_phrase(v, &st, player_core::library::now_unix())).unwrap_or_default();
            Ok(env.new_string(said)?.into())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `String undoRating()`: takes back the last 👍/👎; what was done, in words.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_undoRating<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>) -> JObject<'a> {
        env.with_env(|env| -> Result<JObject<'a>, Error> { Ok(env.new_string(core().undo_rating())?.into()) })
            .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `byte[] art(String path)`: embedded or folder cover art bytes (JPEG/PNG) for Android Auto & lock screen, or null.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_art<'a>(
        mut env: EnvUnowned<'a>,
        _c: JClass<'a>,
        path: JString<'a>,
    ) -> JObject<'a> {
        env.with_env(|env| -> Result<JObject<'a>, Error> {
            let p = path.try_to_string(env)?;
            let Some(bytes) = (!p.is_empty()).then(|| decode::art(Path::new(&p))).flatten() else {
                return Ok(JObject::null());
            };
            let arr = env.new_byte_array(bytes.len())?;
            let signed = unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<jbyte>(), bytes.len()) };
            arr.set_region(env, 0, signed)?;
            Ok(arr.into())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `setSystemInsets(int topPx, int bottomPx)`: live physical pixel insets from Android `WindowInsets`.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_setSystemInsets<'a>(
        _env: EnvUnowned<'a>,
        _c: JClass<'a>,
        top_px: jint,
        bottom_px: jint,
    ) {
        let c = core();
        c.sys_top_px.store(top_px.max(0) as u32, Ordering::Relaxed);
        c.sys_bottom_px.store(bottom_px.max(0) as u32, Ordering::Relaxed);
    }

    /// `boolean isAutoHideNav()`: whether Android's bottom navigation bar should auto-hide (immersive swipe).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_isAutoHideNav<'a>(_env: EnvUnowned<'a>, _c: JClass<'a>) -> jboolean {
        core().auto_hide_nav.load(Ordering::Relaxed)
    }

    /// `String setting(String key)`: a saved setting for the Java side, "" when unset.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_setting<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, key: JString<'a>) -> JObject<'a> {
        env.with_env(|env| -> Result<JObject<'a>, Error> {
            let k = key.try_to_string(env)?;
            let v = core().open_lib().ok().and_then(|l| l.get_setting(&k)).unwrap_or_default();
            Ok(env.new_string(v)?.into())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `void filesDeleted(int n)`: the system delete dialog's answer.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_filesDeleted<'a>(_env: EnvUnowned<'a>, _c: JClass<'a>, n: jni::sys::jint) {
        core().files_deleted(n.max(0) as usize);
    }

    /// `String backupSnapshot()`: a fresh copy of the library to save; "" if it failed.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_backupSnapshot<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>) -> JObject<'a> {
        env.with_env(|env| -> Result<JObject<'a>, Error> {
            let p = core().backup_snapshot().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            Ok(env.new_string(p)?.into())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `boolean stageRestore(String path)`: checks a picked backup and stages it for the next start; tells the user.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_stageRestore<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, path: JString<'a>) -> jboolean {
        let p = env.with_env(|env| path.try_to_string(env)).resolve::<ThrowRuntimeExAndDefault>();
        let res = core().stage_restore(std::path::Path::new(&p));
        let _ = std::fs::remove_file(&p);
        // on success MainActivity closes the app: the backup replaces the library when it next starts
        if let Err(e) = &res {
            core().notify(format!("Could not restore: {e}"));
        }
        res.is_ok()
    }

    /// `void soundFontPicked(String name, String path)`: the SoundFont the user picked, copied into the app.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_soundFontPicked<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, name: JString<'a>, path: JString<'a>) {
        env.with_env(|env| -> Result<(), Error> {
            let (name, path) = (name.try_to_string(env)?, path.try_to_string(env)?);
            core().set_soundfont(Some(std::path::PathBuf::from(path)), &name);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `void pluginPicked(String path)`: a plug-in the user picked, copied into the app's plug-ins folder.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_pluginPicked<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, path: JString<'a>) {
        env.with_env(|env| -> Result<(), Error> {
            core().add_plugin(Path::new(&path.try_to_string(env)?));
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `void textPicked(String kind, String name, String text)`: a text file the user picked (kind "peq": AutoEQ or REW).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_textPicked<'a>(
        mut env: EnvUnowned<'a>,
        _c: JClass<'a>,
        kind: JString<'a>,
        name: JString<'a>,
        text: JString<'a>,
    ) {
        env.with_env(|env| -> Result<(), Error> {
            match kind.try_to_string(env)?.as_str() {
                "peq" => core().load_parametric(&name.try_to_string(env)?, &text.try_to_string(env)?),
                "skin" => core().load_skin(&name.try_to_string(env)?, &text.try_to_string(env)?),
                _ => {}
            }
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `float[] roomSweep(int rate)`: the measuring sweep to play.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_roomSweep<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, rate: jint) -> JObject<'a> {
        env.with_env(|env| -> Result<JObject<'a>, Error> {
            let s = player_core::roomeq::sweep(rate.max(8000) as u32);
            let arr = env.new_float_array(s.len())?;
            arr.set_region(env, 0, &s)?;
            Ok(arr.into())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `void roomMeasured(float[] rec, int rate)`: the mic's recording of the sweep.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_roomMeasured<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, rec: JFloatArray<'a>, rate: jint) {
        env.with_env(|env| -> Result<(), Error> {
            let mut buf = vec![0f32; rec.len(env)?];
            rec.get_region(env, 0, &mut buf)?;
            core().room_measured(&buf, rate.max(8000) as u32);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `void setOutput(String kind)`: where the sound goes now ("bt", "wired", "speaker").
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_setOutput<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, kind: JString<'a>) {
        env.with_env(|env| -> Result<(), Error> {
            core().set_output(&kind.try_to_string(env)?);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `void setCarMode(boolean on)`: Android's car mode, which Android Auto turns on.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_setCarMode<'a>(_env: EnvUnowned<'a>, _c: JClass<'a>, on: jni::sys::jboolean) {
        core().set_car_mode(on);
    }

    /// `void filesWritten(int n)`: the result of a tag write that needed the user's permission.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_filesWritten<'a>(_env: EnvUnowned<'a>, _c: JClass<'a>, n: jni::sys::jint) {
        core().files_written(n.max(0) as usize);
    }

    /// `void setCover(String folder, String image)`: a cover picked from the gallery, copied into the app's files.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_setCover<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, folder: JString<'a>, image: JString<'a>) {
        env.with_env(|env| -> Result<(), Error> {
            let (f, i) = (folder.try_to_string(env)?, image.try_to_string(env)?);
            core().set_cover(std::path::Path::new(&f), Some(std::path::Path::new(&i)));
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `void importPlaylists(String lists)`: Android's playlists, `name\tpath…` per line.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_importPlaylists<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, lists: JString<'a>) {
        env.with_env(|env| -> Result<(), Error> {
            core().import_system_playlists(&lists.try_to_string(env)?);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `void importLastfm(String dir)`: Last.fm CSVs picked by the user, copied into `dir`.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_importLastfm<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, dir: JString<'a>) {
        env.with_env(|env| -> Result<(), Error> {
            core().import_lastfm_from(std::path::Path::new(&dir.try_to_string(env)?));
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `void setNight(boolean night)`: the system's dark mode, for the "follow day/night" theme setting.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_setNight<'a>(_env: EnvUnowned<'a>, _c: JClass<'a>, night: jni::sys::jboolean) {
        core().set_system_night(night);
    }

    /// `void notice(String text)`: a toast in the UI.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_notice<'a>(mut env: EnvUnowned<'a>, _c: JClass<'a>, text: JString<'a>) {
        env.with_env(|env| -> Result<(), Error> {
            core().notify(text.try_to_string(env)?);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
    }

    /// `void trimMemory()`: Android is short of memory; the UI frees its image caches.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_trimMemory<'a>(_env: EnvUnowned<'a>, _c: JClass<'a>) {
        core().trim_memory()
    }

    /// `void purge()`: hands memory that was freed, but kept by the allocator for later, back to Android.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_purge<'a>(_env: EnvUnowned<'a>, _c: JClass<'a>) {
        unsafe extern "C" {
            fn mallopt(param: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
        }
        const M_PURGE_ALL: std::ffi::c_int = -104;
        // SAFETY: bionic's own call, from any thread; an Android that doesn't know the option returns 0
        unsafe { mallopt(M_PURGE_ALL, 0) };
    }

    /// `boolean back()`: Android Back; true if the UI steps back, false if the activity should go to the background.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_carplayer_Native_back<'a>(_env: EnvUnowned<'a>, _c: JClass<'a>) -> jboolean {
        core().request_back()
    }

    /// Entry point invoked by `android.app.NativeActivity` (`MainActivity`) to run the Rust `egui` UI.
    #[unsafe(no_mangle)]
    pub fn android_main(app: AndroidApp) {
        static ACTIVITIES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let this = ACTIVITIES.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let data_dir = app
            .internal_data_path()
            .unwrap_or_else(|| PathBuf::from("/data/user/0/app.carplayer/files"));
        let ctx = Arc::clone(ensure_core(data_dir, PathBuf::from("/storage/emulated/0/Music")));
        let (vm_ptr, act_ptr) = (app.vm_as_ptr() as usize, app.activity_as_ptr() as usize);
        // calls `void <method>(String)` on MainActivity
        let call = move |method: &'static str, arg: String| -> Result<(), Error> {
            // SAFETY: the VM and the activity's global ref live as long as the process / NativeActivity
            let vm = unsafe { jni::JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) };
            vm.attach_current_thread(|env| -> Result<(), Error> {
                let act = unsafe { JObject::from_raw(env, act_ptr as jni::sys::jobject) };
                let s = env.new_string(arg)?;
                let name = jni::strings::JNIString::from(method);
                env.call_method(&act, &name, jni::jni_sig!("(Ljava/lang/String;)V"), &[jni::objects::JValue::Object(&s)])?;
                Ok(())
            })
        };
        // through Java: android-activity's set_window_flags hung the UI (2026-12, android-activity 0.6.1)
        ctx.set_screen_on_hook(Arc::new(move |on| {
            if let Err(e) = call("keepScreenOn", if on { "1" } else { "0" }.to_string()) {
                log(&format!("keep screen on failed: {e}"));
            }
        }));
        // deleting goes through MainActivity.requestDelete (the system's confirmation for files the app didn't create)
        ctx.set_delete_hook(Arc::new(move |paths: Vec<String>| {
            if let Err(e) = call("requestDelete", paths.join("\n")) {
                log(&format!("delete request failed: {e}"));
                core().files_deleted(0);
            }
        }));
        ctx.set_platform_hook(Arc::new(move |method, arg| {
            call(method, arg).inspect_err(|e| log(&format!("{method} failed: {e}"))).is_ok()
        }));
        ctx.set_file_hook(Arc::new(move |mode: &str| {
            if let Err(e) = call("pickBackupFile", mode.to_string()) {
                log(&format!("backup picker failed: {e}"));
            }
        }));
        log("starting egui NativeActivity UI");
        ctx.finish_tag_writes();
        ctx.hold_share_lock();
        // Each Activity runs its own UI loop and the process (and playback) outlives them; a new Activity starts
        // before Android destroys the old one (#229). The old loop ends on Android's onDestroy (vendor/winit), and
        // eframe's exit then panics looking for the window that is already gone: caught, so this thread returns and
        // onDestroy, which waits for it, completes.
        let options = eframe::NativeOptions {
            android_app: Some(app),
            ..Default::default()
        };
        let c = Arc::clone(&ctx);
        let run = std::panic::AssertUnwindSafe(move || eframe::run_native("Snowbeat", options, Box::new(move |_cc| Ok(Box::new(PlayerApp::new(c))))));
        match std::panic::catch_unwind(run) {
            Ok(Err(e)) => log(&format!("eframe exited: {e}")),
            Err(_) => log("eframe ended in a panic (logged above)"),
            Ok(Ok(())) => {}
        }
        // the Activity these hooks call into is gone; if a new one has started already, they are that one's
        if ACTIVITIES.load(std::sync::atomic::Ordering::SeqCst) == this {
            ctx.set_screen_on_hook(Arc::new(|_| {}));
            ctx.set_delete_hook(Arc::new(|_| {}));
            ctx.set_platform_hook(Arc::new(|_, _| false));
            ctx.set_file_hook(Arc::new(|_| {}));
        }
        log("UI closed with its Activity");
    }
}
