//! The library database (SQLite): every playable file under the music folder with its tags, so the app opens and
//! browses at once instead of walking the folder (15 s for 3,657 files on the Pixel), plus the browse tree,
//! skip/dislike cooldowns, Car Keepers / Quiet Favorites scoring, and seasonal holiday filtering on top.
//!
//! Browse nodes are strings so Android Auto and the phone/desktop UI can hand them back:
//! `keepers`, `quiet`, `season`, `review`, `artists`, `albums`, `genres`, `folders`, `recent`, `all`,
//! `artist␟<name>`, `album␟<artist>␟<album>`, `genre␟<g>`, `folder␟<dir>`, `search␟<query>`,
//! and (play only) `voice␟<focus>␟<artist>␟<album>␟<title>␟<genre>␟<text>` from Android's voice search.
//! A track's id is `<node>␞<path>`: playing it queues that node's tracks from that one.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};

use crate::decode::Decoder;

/// Separates a node's kind from its values (ASCII unit separator: never in a tag or path).
pub const SEP: char = '\u{1f}';
/// Separates a track's node from its path (ASCII record separator).
pub const TRACK: char = '\u{1e}';

const DAY_SECS: i64 = 86_400;

/// Holiday title keywords from plan §5.
const HOLIDAY_KEYWORDS: &[&str] = &[
    "jingle",
    "santa",
    "noel",
    "sleigh",
    "mistletoe",
    "christmas",
    "xmas",
    "frosty",
    "rudolph",
    "silent night",
    "winter wonderland",
    "deck the halls",
    "hark the herald",
    "o holy night",
    "bethlehem",
    "wenceslas",
    "nutcracker",
    "feliz navidad",
    "silver bells",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SeasonMode {
    /// Allow holiday tracks only inside Nov 25 – Dec 31.
    #[default]
    Auto,
    /// Allow holiday tracks all year.
    AllowAll,
    /// Exclude holiday tracks even in Nov/Dec.
    HideHoliday,
}

impl SeasonMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::AllowAll => "allow",
            Self::HideHoliday => "hide",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "allow" => Self::AllowAll,
            "hide" => Self::HideHoliday,
            _ => Self::Auto,
        }
    }

    pub fn allows_holiday_at(self, unix_secs: i64) -> bool {
        match self {
            Self::Auto => is_holiday_window(unix_secs),
            Self::AllowAll => true,
            Self::HideHoliday => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub playable: bool,
}

/// What to play for an item.
#[derive(Debug, PartialEq)]
pub struct Play {
    pub paths: Vec<PathBuf>,
    pub index: usize,
    pub shuffle: bool,
    /// Album ReplayGain (the album is played in order), else track gain.
    pub album: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ListeningStats {
    pub plays_month: i64,
    pub hours_month: f64,
    pub plays_all: i64,
    pub hours_all: f64,
    /// (artist, plays) over the last 30 days.
    pub top_artists: Vec<(String, i64)>,
}

/// A year of listening (local time), like Last.fm's year in review: this app's plays plus imported Last.fm scrobbles.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct YearRecap {
    pub year: i32,
    pub plays: i64,
    pub hours: f64,
    /// Days with at least one play.
    pub days: i64,
    /// Most days in a row with a play.
    pub streak: i64,
    /// Top fives as (name, plays): songs are "Title — Artist".
    pub songs: Vec<(String, i64)>,
    pub artists: Vec<(String, i64)>,
    /// Each top artist's rank the year before (1-based), if they were in its top 50.
    pub artists_last_rank: Vec<Option<usize>>,
    pub albums: Vec<(String, i64)>,
    pub genres: Vec<(String, i64)>,
    /// Artists first heard this year: how many, and the five most played.
    pub new_artists: i64,
    pub top_new_artists: Vec<(String, i64)>,
    /// Plays per month (Jan..Dec), per hour of day (0..23) and per weekday (Sun..Sat).
    pub months: [i64; 12],
    pub hours_of_day: [i64; 24],
    pub weekdays: [i64; 7],
    /// The first song of the year.
    pub first_song: Option<String>,
    /// The year before: plays and hours.
    pub last_year: (i64, f64),
}

/// Per-track rating, cooldown, and seasonal status.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackStats {
    pub likes: i64,
    pub dislikes: i64,
    pub plays: i64,
    pub started: i64,
    pub early_skips: i64,
    pub cooldown_until: i64,
    pub review: bool,
    /// `Some(true)` forced holiday, `Some(false)` forced non-holiday, `None` auto-detected.
    pub holiday_override: Option<bool>,
    pub is_holiday: bool,
    pub score: f64,
}

/// Rich track row for UI lists and queue display.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackRow {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub genre: String,
    pub year: u32,
    pub track: u32,
    pub dur_ms: u64,
    pub likes: i64,
    pub dislikes: i64,
    pub plays: i64,
    pub cooldown_until: i64,
    pub review: bool,
    pub is_holiday: bool,
}

/// Direct browse-tree target `(node_id, label)` links for a playing track so tapping cover art, title,
/// artist, album, folder, or genre jumps straight into that group's songs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackLinks {
    pub album: Option<(String, String)>,
    pub artist: Option<(String, String)>,
    pub folder: Option<(String, String)>,
    pub genre: Option<(String, String)>,
    /// Plays an Instant Mix seeded by this track (a `mix` id, played rather than opened).
    pub mix: Option<(String, String)>,
    /// "Add to playlist": one `addpl` id per editable playlist file, then `newpl` for a new one.
    pub add_to: Vec<(String, String)>,
    /// The song's star rating, 0 = none.
    pub stars: u8,
    /// The EQ preset picked for this song or its folder: (key, preset name).
    pub eq_for: Option<(String, String)>,
    /// Every EQ preset name (built-in, then yours), for picking one.
    pub eq_presets: Vec<String>,
}

impl TrackLinks {
    /// Primary group for tapping cover art or song title: the track's Album if tagged, else its Folder.
    pub fn primary_group(&self) -> Option<&(String, String)> {
        self.album.as_ref().or(self.folder.as_ref()).or(self.artist.as_ref())
    }
}

/// The car profile is on (Android Auto): driving mode applies whatever its own setting says.
pub static IN_CAR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Where the sound goes now ("bt", "wired" or "speaker"; empty if not known), for per-device EQ presets.
pub static OUTPUT: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// A song's score in SQL (the same as [`TrackStats::score`]): 👍×3 + completion×2 − 👎×2 − early-skip patterns.
const SCORE_SQL: &str = "(COALESCE(s.likes, 0) * 3.0 + CASE WHEN COALESCE(s.started, 0) > 0 THEN 2.0 * s.plays / s.started ELSE 0 END
    - COALESCE(s.dislikes, 0) * 2.0 - COALESCE(s.early_skips, 0) / 3)";

/// A smart playlist's rules; 0 / empty means "any". Out-of-season and hidden songs are always left out.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SmartRules {
    pub min_stars: u8,
    /// Score at least this (`None` = any).
    pub min_score: Option<f32>,
    /// Not played in this many days (never played counts).
    pub unplayed_days: u32,
    /// Added in the last this many days.
    pub added_days: u32,
    /// Played at least this many times.
    pub min_plays: u32,
    /// Genre containing this.
    pub genre: String,
    /// At most this many songs (best score first).
    pub limit: u32,
}

impl SmartRules {
    /// "stars=4;score=3;unplayed=30;added=60;plays=5;genre=rock;limit=100".
    pub fn to_setting(&self) -> String {
        let mut p = Vec::new();
        let mut num = |k: &str, v: u32| {
            if v > 0 {
                p.push(format!("{k}={v}"));
            }
        };
        num("stars", self.min_stars as u32);
        num("unplayed", self.unplayed_days);
        num("added", self.added_days);
        num("plays", self.min_plays);
        num("limit", self.limit);
        if let Some(s) = self.min_score {
            p.push(format!("score={s}"));
        }
        if !self.genre.is_empty() {
            p.push(format!("genre={}", self.genre.replace([';', '\t', '\n'], " ")));
        }
        p.join(";")
    }

    pub fn parse(s: &str) -> Self {
        let mut r = SmartRules::default();
        for (k, v) in s.split(';').filter_map(|kv| kv.split_once('=')) {
            let n = || v.trim().parse::<u32>().unwrap_or(0);
            match k.trim() {
                "stars" => r.min_stars = n().min(5) as u8,
                "unplayed" => r.unplayed_days = n(),
                "added" => r.added_days = n(),
                "plays" => r.min_plays = n(),
                "limit" => r.limit = n(),
                "score" => r.min_score = v.trim().parse().ok(),
                "genre" => r.genre = v.trim().to_string(),
                _ => {}
            }
        }
        r
    }

    /// The rules in words, for the list's subtitle.
    pub fn describe(&self) -> String {
        let mut p = Vec::new();
        if self.min_stars > 0 {
            p.push(format!("{}★ and up", self.min_stars));
        }
        if let Some(s) = self.min_score {
            p.push(format!("score {s}+"));
        }
        if self.unplayed_days > 0 {
            p.push(format!("not played in {} days", self.unplayed_days));
        }
        if self.added_days > 0 {
            p.push(format!("added in the last {} days", self.added_days));
        }
        if self.min_plays > 0 {
            p.push(format!("played {}+ times", self.min_plays));
        }
        if !self.genre.is_empty() {
            p.push(format!("genre \"{}\"", self.genre));
        }
        if self.limit > 0 {
            p.push(format!("top {}", self.limit));
        }
        if p.is_empty() { "Every song in season".into() } else { p.join(", ") }
    }
}

/// "On Bluetooth" etc. for an [`OUTPUT`] kind.
pub fn output_label(kind: &str) -> &'static str {
    match kind {
        "bt" => "On Bluetooth",
        "wired" => "On wired headphones",
        "speaker" => "On the phone speaker",
        _ => "On this output",
    }
}

pub struct Library {
    db: Connection,
}

/// Album artist, else artist: what albums and the Artists list group by.
const WHO: &str = "COALESCE(NULLIF(t.album_artist, ''), t.artist)";

pub fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Checks whether a UTC/local Unix timestamp falls in the Christmas/Holiday window (Nov 25 ..= Dec 31).
pub fn is_holiday_window(unix_secs: i64) -> bool {
    // Civil date conversion (Howard Hinnant's algorithm) so we need no chrono dependency.
    let z = unix_secs.div_euclid(DAY_SECS) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (month == 11 && day >= 25) || month == 12
}

/// Auto-detects holiday tracks by genre, folder, or title keywords (plan §5).
pub fn detect_holiday(genre: &str, folder: &str, title: &str, album: &str) -> bool {
    let g = genre.to_ascii_lowercase();
    if g.contains("christmas") || g.contains("holiday") || g.contains("xmas") {
        return true;
    }
    let f = folder.to_ascii_lowercase();
    if f.split(['/', '\\']).any(|seg| seg == "holiday" || seg == "christmas" || seg == "xmas") {
        return true;
    }
    let hay = format!("{} {}", title.to_ascii_lowercase(), album.to_ascii_lowercase());
    HOLIDAY_KEYWORDS.iter().any(|kw| hay.contains(kw))
}

/// Settings that sign in somewhere: left out of backups, which people keep in shared places.
/// `share_on` too: sharing switched on by a backup without its password would be open to anyone.
const LOGINS: &str = "'share_pass', 'share_on', 'kodi_pass', 'ha_token', 'lastfm_key', 'lastfm_secret', 'lastfm_session', 'lb_token'";

impl Library {
    /// Before the backup `new` replaces the library `old`: this device's logins, which backups don't have, go along.
    pub fn keep_logins(old: &Path, new: &Path) -> Result<(), String> {
        let e = |e: rusqlite::Error| e.to_string();
        let db = Connection::open(old).map_err(e)?;
        db.execute("ATTACH ?1 AS new", [new.to_string_lossy()]).map_err(e)?;
        db.execute(&format!("INSERT OR IGNORE INTO new.settings(key, val) SELECT key, val FROM main.settings WHERE key IN ({LOGINS})"), []).map_err(e)?;
        Ok(())
    }

    /// Writes a consistent copy of the library (settings, stats, playlists index, bookmarks, markers), without its
    /// logins, to `out`.
    pub fn backup_to(&self, out: &Path) -> Result<(), String> {
        // the backup already there goes only once the new one is complete
        let part = PathBuf::from(format!("{}.part", out.display()));
        let _ = std::fs::remove_file(&part);
        let res = self.db.execute("VACUUM INTO ?1", [part.to_string_lossy()]).map_err(|e| e.to_string());
        // secure_delete: else the text stays in the file's free space
        let strip = || Connection::open(&part)?.execute_batch(&format!("PRAGMA secure_delete = ON; DELETE FROM settings WHERE key IN ({LOGINS});"));
        let res = res.and_then(|_| strip().map_err(|e| e.to_string()));
        let res = res.and_then(|_| std::fs::rename(&part, out).map_err(|e| e.to_string()));
        if res.is_err() {
            let _ = std::fs::remove_file(&part);
        }
        res
    }

    /// Checks that `path` is a Snowbeat library (a backup to restore), without changing it.
    pub fn check_backup(path: &Path) -> Result<(), String> {
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| e.to_string())?;
        let n: i64 = db
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('tracks', 'settings', 'stats')", [], |r| r.get(0))
            .map_err(|_| "not a Snowbeat backup".to_string())?;
        if n != 3 {
            return Err("not a Snowbeat backup".into());
        }
        let sound = db.query_row("PRAGMA quick_check(1)", [], |r| r.get::<_, String>(0));
        if sound.is_ok_and(|s| s == "ok") { Ok(()) } else { Err("the backup is damaged".into()) }
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        static SCHEMA_READY: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
            std::sync::OnceLock::new();

        let db = Connection::open(path).map_err(|e| e.to_string())?;
        // Configure busy_timeout FIRST so concurrent background scans never cause instant SQLITE_BUSY errors.
        db.busy_timeout(std::time::Duration::from_secs(5)).map_err(|e| e.to_string())?;
        // for each connection, unlike the journal mode: safe with WAL, and without it every write waits for the disk
        let _ = db.pragma_update(None, "synchronous", "NORMAL");

        let ready_set = SCHEMA_READY.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
        let needs_init = !ready_set.lock().unwrap().contains(path);
        if needs_init {
            // WAL: the scan writes while browsing reads, each on its own connection.
            db.pragma_update(None, "journal_mode", "WAL").map_err(|e| e.to_string())?;
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS tracks(
                    path TEXT PRIMARY KEY, folder TEXT NOT NULL, mtime INTEGER NOT NULL, size INTEGER NOT NULL,
                    title TEXT NOT NULL, artist TEXT NOT NULL, album TEXT NOT NULL, album_artist TEXT NOT NULL,
                    genre TEXT NOT NULL, year INTEGER NOT NULL, track INTEGER NOT NULL, disc INTEGER NOT NULL,
                    dur_ms INTEGER NOT NULL, auto_holiday INTEGER NOT NULL DEFAULT 0, composer TEXT NOT NULL DEFAULT '', lyrics TEXT NOT NULL DEFAULT '');
                 CREATE TABLE IF NOT EXISTS stats(
                    path TEXT PRIMARY KEY,
                    likes INTEGER NOT NULL DEFAULT 0,
                    dislikes INTEGER NOT NULL DEFAULT 0,
                    plays INTEGER NOT NULL DEFAULT 0,
                    started INTEGER NOT NULL DEFAULT 0,
                    early_skips INTEGER NOT NULL DEFAULT 0,
                    cooldown_until INTEGER NOT NULL DEFAULT 0,
                    review INTEGER NOT NULL DEFAULT 0,
                    holiday_override INTEGER NOT NULL DEFAULT 0,
                    last_played INTEGER NOT NULL DEFAULT 0,
                    last_dislike INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE IF NOT EXISTS settings(
                    key TEXT PRIMARY KEY,
                    val TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS playlists(
                    path TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    mtime INTEGER NOT NULL);
                 CREATE TABLE IF NOT EXISTS plays_log(
                    path TEXT NOT NULL,
                    at INTEGER NOT NULL,
                    ms INTEGER NOT NULL);
                 CREATE INDEX IF NOT EXISTS plays_log_at ON plays_log(at);
                 CREATE INDEX IF NOT EXISTS plays_log_path ON plays_log(path);
                 CREATE INDEX IF NOT EXISTS tracks_title_ci ON tracks(lower(trim(title)));
                 CREATE TABLE IF NOT EXISTS bookmarks(
                    id INTEGER PRIMARY KEY,
                    path TEXT NOT NULL,
                    pos_ms INTEGER NOT NULL,
                    created INTEGER NOT NULL);
                 CREATE INDEX IF NOT EXISTS bookmarks_path ON bookmarks(path);
                 CREATE TABLE IF NOT EXISTS lyrics_edit(path TEXT PRIMARY KEY, text TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS loudness_checked(path TEXT PRIMARY KEY);
                 CREATE TABLE IF NOT EXISTS art_override(folder TEXT PRIMARY KEY, image TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS lastfm_bio(artist TEXT PRIMARY KEY, bio TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS sonic(path TEXT PRIMARY KEY, bpm REAL NOT NULL, key INTEGER NOT NULL,
                    energy REAL NOT NULL, bright REAL NOT NULL);
                 CREATE TABLE IF NOT EXISTS lastfm_tags(path TEXT PRIMARY KEY, tags TEXT NOT NULL, holiday INTEGER NOT NULL);
                 CREATE TABLE IF NOT EXISTS lastfm_outbox(id INTEGER PRIMARY KEY, kind TEXT NOT NULL, artist TEXT NOT NULL,
                    title TEXT NOT NULL, album TEXT NOT NULL, at INTEGER NOT NULL, dur INTEGER NOT NULL);
                 CREATE TABLE IF NOT EXISTS lb_outbox(id INTEGER PRIMARY KEY, kind TEXT NOT NULL, artist TEXT NOT NULL,
                    title TEXT NOT NULL, album TEXT NOT NULL, at INTEGER NOT NULL, dur INTEGER NOT NULL);
                 CREATE TABLE IF NOT EXISTS saved_queues(name TEXT PRIMARY KEY, paths TEXT NOT NULL, idx INTEGER NOT NULL,
                    pos_ms INTEGER NOT NULL, at INTEGER NOT NULL);
                 CREATE TABLE IF NOT EXISTS scrobbles(
                    at INTEGER NOT NULL,
                    artist TEXT NOT NULL,
                    track TEXT NOT NULL,
                    album TEXT NOT NULL,
                    ms INTEGER NOT NULL,
                    genre TEXT NOT NULL);
                 CREATE INDEX IF NOT EXISTS scrobbles_at ON scrobbles(at);
                 CREATE TABLE IF NOT EXISTS file_hash(
                    path TEXT PRIMARY KEY,
                    size INTEGER NOT NULL,
                    mtime INTEGER NOT NULL,
                    sha256 TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS markers(
                    path TEXT PRIMARY KEY,
                    start_ms INTEGER NOT NULL,
                    end_ms INTEGER NOT NULL);
                 CREATE TABLE IF NOT EXISTS resume(
                    path TEXT PRIMARY KEY,
                    pos_ms INTEGER NOT NULL);",
            )
            .map_err(|e| e.to_string())?;
            let has_col: bool = db
                .prepare("SELECT 1 FROM pragma_table_info('tracks') WHERE name = 'auto_holiday'")
                .and_then(|mut q| q.exists([]))
                .unwrap_or(false);
            if !has_col {
                let _ = db.execute("ALTER TABLE tracks ADD COLUMN auto_holiday INTEGER NOT NULL DEFAULT 0", []);
            }
            let has_composer: bool = db
                .prepare("SELECT 1 FROM pragma_table_info('tracks') WHERE name = 'composer'")
                .and_then(|mut q| q.exists([]))
                .unwrap_or(false);
            if !has_composer {
                let _ = db.execute("ALTER TABLE tracks ADD COLUMN composer TEXT NOT NULL DEFAULT ''", []);
                // older rows never read the composer tag: the next scan re-reads every file once
                let _ = db.execute("UPDATE tracks SET mtime = -1", []);
            }
            let has_credits: bool = db
                .prepare("SELECT 1 FROM sqlite_master WHERE name = 'credits'")
                .and_then(|mut q| q.exists([]))
                .unwrap_or(false);
            if !has_credits {
                // each artist/genre/composer named in a multi-value tag, for the lists: filled by one full re-scan
                let _ = db.execute_batch(
                    "CREATE TABLE credits(path TEXT NOT NULL, kind TEXT NOT NULL, name TEXT NOT NULL, PRIMARY KEY(path, kind, name));
                     CREATE INDEX credits_name ON credits(kind, name);
                     UPDATE tracks SET mtime = -1;",
                );
            }
            let has_imported: bool = db
                .prepare("SELECT 1 FROM sqlite_master WHERE name = 'rating_imported'")
                .and_then(|mut q| q.exists([]))
                .unwrap_or(false);
            if !has_imported {
                // ratings other players left in the tags: one full re-scan reads them
                let _ = db.execute("CREATE TABLE rating_imported(path TEXT PRIMARY KEY)", []);
                let _ = db.execute("UPDATE tracks SET mtime = -1", []);
            }
            let has_stars: bool = db
                .prepare("SELECT 1 FROM pragma_table_info('stats') WHERE name = 'stars'")
                .and_then(|mut q| q.exists([]))
                .unwrap_or(false);
            if !has_stars {
                let _ = db.execute("ALTER TABLE stats ADD COLUMN stars INTEGER NOT NULL DEFAULT 0", []);
            }
            let has_gain: bool = db
                .prepare("SELECT 1 FROM pragma_table_info('stats') WHERE name = 'user_db'")
                .and_then(|mut q| q.exists([]))
                .unwrap_or(false);
            if !has_gain {
                // per-song volume offset, and the loudness scan's gain for files without ReplayGain tags
                let _ = db.execute_batch(
                    "ALTER TABLE stats ADD COLUMN user_db REAL NOT NULL DEFAULT 0;
                     ALTER TABLE stats ADD COLUMN scanned_db REAL;",
                );
            }
            let has_speed: bool = db
                .prepare("SELECT 1 FROM pragma_table_info('stats') WHERE name = 'speed'")
                .and_then(|mut q| q.exists([]))
                .unwrap_or(false);
            if !has_speed {
                let _ = db.execute_batch("ALTER TABLE stats ADD COLUMN speed REAL NOT NULL DEFAULT 0;");
            }
            let has_lyrics: bool = db
                .prepare("SELECT 1 FROM pragma_table_info('tracks') WHERE name = 'lyrics'")
                .and_then(|mut q| q.exists([]))
                .unwrap_or(false);
            if !has_lyrics {
                // lyrics tags, for searching inside lyrics: likewise read by one full re-scan
                let _ = db.execute("ALTER TABLE tracks ADD COLUMN lyrics TEXT NOT NULL DEFAULT ''", []);
                let _ = db.execute("UPDATE tracks SET mtime = -1", []);
            }
            // stereo raw AAC files were listed at half their length (and some are called .mp3): read once more
            if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).is_ok_and(|v| v < 1) {
                let _ = db.execute_batch("UPDATE tracks SET mtime = -1 WHERE path LIKE '%.aac' OR path LIKE '%.mp3'; PRAGMA user_version = 1;");
            }
            ready_set.lock().unwrap().insert(path.to_path_buf());
        }
        Ok(Library { db })
    }

    /// Reads all settings in a single query for sub-millisecond cold startup.
    pub fn all_settings(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        if let Ok(mut q) = self.db.prepare("SELECT key, val FROM settings")
            && let Ok(rows) = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            for row in rows.flatten() {
                out.insert(row.0, row.1);
            }
        }
        out
    }

    pub fn get_setting(&self, key: &str) -> Option<String> {
        self.db.query_row("SELECT val FROM settings WHERE key = ?1", [key], |r| r.get(0)).optional().ok().flatten()
    }

    pub fn set_setting(&self, key: &str, val: &str) -> Result<(), String> {
        self.db.execute("INSERT OR REPLACE INTO settings(key, val) VALUES(?1, ?2)", params![key, val]).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Several settings in one write to the disk.
    pub fn set_settings(&self, all: &[(&str, &str)]) -> Result<(), String> {
        let e = |e: rusqlite::Error| e.to_string();
        let tx = self.db.unchecked_transaction().map_err(e)?;
        for (k, v) in all {
            self.set_setting(k, v)?;
        }
        tx.commit().map_err(e)
    }

    pub fn season_mode(&self) -> SeasonMode {
        self.get_setting("season_mode").map(|s| SeasonMode::parse(&s)).unwrap_or_default()
    }

    pub fn set_season_mode(&self, mode: SeasonMode) -> Result<(), String> {
        self.set_setting("season_mode", mode.as_str())
    }

    /// Brings the database in line with the files under `root`: directory traversal and tag decoding happen completely
    /// outside SQLite write transactions, and zero write locks are taken when no files changed.
    /// Folders the user hid from the library (setting `skip_dirs`, one path per line); scans leave them out.
    pub fn skip_dirs(&self) -> Vec<PathBuf> {
        self.get_setting("skip_dirs").unwrap_or_default().lines().filter(|l| !l.is_empty()).map(PathBuf::from).collect()
    }

    /// Hides `dir` (and everything under it) from the next scan on, or shows it again.
    pub fn set_skip_dir(&self, dir: &Path, hidden: bool) -> Result<(), String> {
        let mut dirs = self.skip_dirs();
        dirs.retain(|d| d != dir);
        if hidden {
            dirs.push(dir.to_path_buf());
        }
        let joined = dirs.iter().map(|d| d.to_string_lossy()).collect::<Vec<_>>().join("\n");
        self.set_setting("skip_dirs", &joined)
    }

    pub fn update(&mut self, root: &Path) -> Result<usize, String> {
        let e = |e: rusqlite::Error| e.to_string();
        let known: HashMap<String, (i64, i64)> = {
            let mut q = self.db.prepare("SELECT path, mtime, size FROM tracks").map_err(e)?;
            q.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))).map_err(e)?.collect::<Result<_, _>>().map_err(e)?
        };
        let known_pls: HashMap<String, i64> = {
            let mut q = self.db.prepare("SELECT path, mtime FROM playlists").map_err(e)?;
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?.collect::<Result<_, _>>().map_err(e)?
        };

        // Single-pass FUSE walk with zero SQLite lock held!
        let crate::ScannedFiles {
            audio: mut disk_audio,
            playlists: mut disk_pls,
            unread,
        } = crate::scan_all(root);
        // a card that's out or a permission not given yet must not empty the library
        if unread.iter().any(|d| d == root) {
            return Err(format!("can't read {}", root.display()));
        }
        let not_read = |p: &str| unread.iter().any(|d| Path::new(p).starts_with(d));
        disk_pls.extend(known_pls.iter().filter(|(p, _)| not_read(p)).map(|(p, m)| (PathBuf::from(p), *m)));
        let skip = self.skip_dirs();
        disk_audio.retain(|(p, ..)| !skip.iter().any(|d| p.starts_with(d)));

        let mut seen = std::collections::HashSet::with_capacity(disk_audio.len());
        let mut to_probe: Vec<(PathBuf, String, i64, i64)> = Vec::new();
        for (p, mtime, size) in disk_audio {
            let key = p.to_string_lossy().into_owned();
            seen.insert(key.clone());
            if known.get(&key) != Some(&(mtime, size)) {
                to_probe.push((p, key, mtime, size));
            }
        }
        let gone: Vec<String> = known.keys().filter(|k| !seen.contains(*k) && !not_read(k)).cloned().collect();

        // Moved or renamed: ratings, play counts, bookmarks and the rest go with the song. Before any tag is read, as
        // stars in tags would count as this device's own, and as a scan cut short would find the song known next time.
        let mut by_size: HashMap<i64, Vec<(&Path, &String, i64)>> = HashMap::new();
        for (p, key, mtime, size) in to_probe.iter().filter(|(_, key, ..)| !known.contains_key(key)) {
            by_size.entry(*size).or_default().push((p, key, *mtime));
        }
        let moved: Vec<(&String, &String)> = gone
            .iter()
            .filter_map(|g| {
                let (mtime, size) = known[g];
                let same_size = by_size.get(&size)?;
                let only = |same: &dyn Fn(&(&Path, &String, i64)) -> bool| {
                    let mut to = same_size.iter().filter(|n| same(n));
                    to.next().filter(|_| to.next().is_none()).map(|n| n.1)
                };
                // the name first: the songs of a CUE sheet all have the sheet's size and time
                let to = only(&|n| n.0.file_name() == Path::new(g).file_name()).or_else(|| only(&|n| n.2 == mtime))?;
                (!Path::new(g).exists()).then_some((g, to))
            })
            .collect();
        if !moved.is_empty() {
            let tables: Vec<String> = {
                let mut q = self
                    .db
                    .prepare(
                        "SELECT m.name FROM sqlite_master m JOIN pragma_table_info(m.name) c ON c.name = 'path'
                         WHERE m.type = 'table' AND m.name NOT IN ('tracks', 'credits', 'playlists')",
                    )
                    .map_err(e)?;
                q.query_map([], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?
            };
            let tx = self.db.transaction().map_err(e)?;
            for (from, to) in moved {
                for t in &tables {
                    tx.execute(&format!("UPDATE OR IGNORE {t} SET path = ?2 WHERE path = ?1"), [from, to]).map_err(e)?;
                }
            }
            tx.commit().map_err(e)?;
        }

        let mut changed = 0usize;
        // Decode tags in batches of 80 OUTSIDE any SQLite write lock, then commit each batch in < 5 ms.
        for chunk in to_probe.chunks(80) {
            let mut rows = Vec::with_capacity(chunk.len());
            for (p, key, mtime, size) in chunk {
                let Ok(d) = Decoder::open(p) else { continue };
                let folder = p.parent().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                let dur = d.frames.map_or(0, |f| f * 1000 / d.rate.max(1) as u64) as i64;
                let hol = i64::from(detect_holiday(&d.tags.genre, &folder, &d.tags.title, &d.tags.album));
                rows.push((key.clone(), folder, *mtime, *size, d.tags, dur, hol));
            }
            let rated: Vec<(String, u8)> = rows.iter().filter(|r| r.4.rating > 0).map(|r| (r.0.clone(), r.4.rating)).collect();
            // before the songs: once those are known, their ratings aren't looked at again
            self.import_tag_ratings(&rated)?;
            if !rows.is_empty() {
                let tx = self.db.transaction().map_err(e)?;
                for (key, folder, mtime, size, t, dur, hol) in rows {
                    tx.execute(
                        "INSERT OR REPLACE INTO tracks(path,folder,mtime,size,title,artist,album,album_artist,genre,year,track,disc,dur_ms,auto_holiday,composer,lyrics)
                         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                        params![key, folder, mtime, size, t.title, t.artist, t.album, t.album_artist, t.genre, t.year, t.track, t.disc, dur, hol, t.composer, t.lyrics],
                    )
                    .map_err(e)?;
                    tx.execute("DELETE FROM credits WHERE path = ?1", [&key]).map_err(e)?;
                    let who = if t.album_artist.is_empty() { &t.artist } else { &t.album_artist };
                    let mut artists = split_names(who, false);
                    let featured = split_names(&t.artist, false);
                    if featured.len() > 1 {
                        artists.extend(featured);
                    }
                    let credits = [("artist", artists), ("genre", split_names(&t.genre, true)), ("composer", split_names(&t.composer, false))];
                    for (kind, names) in credits {
                        for n in names {
                            if kind != "composer" || !n.is_empty() {
                                tx.execute("INSERT OR IGNORE INTO credits(path, kind, name) VALUES(?1, ?2, ?3)", params![key, kind, n]).map_err(e)?;
                            }
                        }
                    }
                    changed += 1;
                }
                tx.commit().map_err(e)?;
            }
        }

        if !gone.is_empty() {
            let tx = self.db.transaction().map_err(e)?;
            for g in &gone {
                tx.execute("DELETE FROM tracks WHERE path = ?1", [g]).map_err(e)?;
                tx.execute("DELETE FROM credits WHERE path = ?1", [g]).map_err(e)?;
                changed += 1;
            }
            tx.commit().map_err(e)?;
        }

        // Only open a write transaction for playlists if the playlist set or mtimes actually changed!
        let pls_unchanged = disk_pls.len() == known_pls.len()
            && disk_pls
                .iter()
                .all(|(pl, mt)| known_pls.get(pl.to_string_lossy().as_ref()) == Some(mt));
        if !pls_unchanged {
            let tx = self.db.transaction().map_err(e)?;
            tx.execute("DELETE FROM playlists", []).map_err(e)?;
            for (pl, mtime) in disk_pls {
                let name = pl
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Playlist".into());
                let key = pl.to_string_lossy().into_owned();
                tx.execute(
                    "INSERT OR REPLACE INTO playlists(path, name, mtime) VALUES(?1, ?2, ?3)",
                    params![key, name, mtime],
                )
                .map_err(e)?;
            }
            tx.commit().map_err(e)?;
        }
        if changed > 0 {
            // a rescanned song keeps what its Last.fm tags said
            self.db
                .execute("UPDATE tracks SET auto_holiday = 1 WHERE auto_holiday = 0 AND path IN (SELECT path FROM lastfm_tags WHERE holiday = 1)", [])
                .map_err(e)?;
        }

        Ok(changed)
    }

    /// One song of an album, artist, folder or folder-tree list item, for its cover.
    pub fn cover_sample(&self, id: &str) -> Option<String> {
        let (kind, rest) = id.split_once(SEP)?;
        let one = |sql: &str, args: &[&str]| self.db.query_row(sql, rusqlite::params_from_iter(args), |r| r.get::<_, Option<String>>(0)).ok().flatten();
        match kind {
            "album" => {
                let (who, album) = rest.split_once(SEP)?;
                one(&format!("SELECT MIN(t.path) FROM tracks t WHERE t.album = ?1 AND {WHO} = ?2"), &[album, who])
            }
            // shortcut: the first song by path, even if it has no cover; pick one that has art if that's often blank
            "artist" => one(&format!("SELECT MIN(t.path) FROM tracks t WHERE t.artist = ?1 OR {WHO} = ?1"), &[rest]),
            "folder" => one("SELECT MIN(path) FROM tracks WHERE folder = ?1", &[rest]),
            "dir" => one(
                "SELECT MIN(path) FROM tracks WHERE folder = ?1 OR substr(folder, 1, length(?1) + 1) IN (?1 || '/', ?1 || '\\')",
                &[rest],
            ),
            _ => None,
        }
    }

    /// An artist's Last.fm bio, if fetched ("" = Last.fm has none).
    pub fn artist_bio(&self, artist: &str) -> Option<String> {
        self.db.query_row("SELECT bio FROM lastfm_bio WHERE artist = ?1", [artist], |r| r.get(0)).ok()
    }

    pub fn set_artist_bio(&self, artist: &str, bio: &str) -> Result<(), String> {
        self.db.execute("INSERT OR REPLACE INTO lastfm_bio(artist, bio) VALUES(?1, ?2)", [artist, bio]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Songs whose Last.fm tags haven't been fetched yet: (path, artist, title).
    pub fn lastfm_tags_todo(&self) -> Vec<(String, String, String)> {
        let sql = format!("SELECT t.path, {WHO}, t.title FROM tracks t WHERE t.title != '' AND {WHO} != '' AND t.path NOT IN (SELECT path FROM lastfm_tags) ORDER BY t.path");
        let Ok(mut q) = self.db.prepare(&sql) else { return Vec::new() };
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    /// Keeps a song's Last.fm tags (most-used first); if the top five call it a holiday song, it becomes one.
    pub fn save_lastfm_tags(&self, path: &str, tags: &[String]) -> Result<bool, String> {
        const HOLIDAY: [&str; 6] = ["christmas", "xmas", "holiday", "navidad", "weihnacht", "noel"];
        let hol = tags.iter().take(5).any(|t| {
            let t = t.to_lowercase();
            HOLIDAY.iter().any(|h| t.contains(h))
        });
        let e = |e: rusqlite::Error| e.to_string();
        self.db
            .execute("INSERT OR REPLACE INTO lastfm_tags(path, tags, holiday) VALUES(?1, ?2, ?3)", params![path, tags.join(";"), i64::from(hol)])
            .map_err(e)?;
        if hol {
            self.db.execute("UPDATE tracks SET auto_holiday = 1 WHERE path = ?1", [path]).map_err(e)?;
        }
        Ok(hol)
    }

    /// Forces a full tag & duration rebuild of every playable file under `root`.
    pub fn force_rebuild(&mut self, root: &Path) -> Result<usize, String> {
        // every file looks changed, so all are read again; nothing is dropped, in case the folder can't be read now
        self.db.execute("UPDATE tracks SET mtime = -1", []).map_err(|e| e.to_string())?;
        self.update(root)
    }

    /// Single-query map of `path -> (title, artist)` so large queues (3,000+ songs) resolve in < 2 ms without N+1 SQL queries.
    pub fn all_titles_map(&self) -> HashMap<String, (String, String)> {
        let mut out = HashMap::new();
        if let Ok(mut q) = self.db.prepare("SELECT path, title, artist FROM tracks")
            && let Ok(rows) = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
        {
            for row in rows.flatten() {
                out.insert(row.0, (row.1, row.2));
            }
        }
        out
    }

    pub fn add_bookmark(&self, path: &str, pos_ms: u64) -> Result<(), String> {
        self.db
            .execute("INSERT INTO bookmarks(path, pos_ms, created) VALUES(?1, ?2, ?3)", params![path, pos_ms as i64, now_unix()])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn delete_bookmark(&self, id: i64) -> Result<(), String> {
        self.db.execute("DELETE FROM bookmarks WHERE id = ?1", [id]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// One bookmark: (song path, position ms).
    pub fn bookmark(&self, id: i64) -> Option<(String, u64)> {
        self.db.query_row("SELECT path, pos_ms FROM bookmarks WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64))).ok()
    }

    /// Bookmarks as (id, position ms) for one song, or for every song with `None`, as (id, path, position).
    pub fn bookmarks(&self, path: Option<&str>) -> Vec<(i64, String, u64)> {
        let sql = "SELECT id, path, pos_ms FROM bookmarks WHERE ?1 IS NULL OR path = ?1 ORDER BY created DESC, id DESC";
        self.db
            .prepare(sql)
            .and_then(|mut q| q.query_map([path], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u64)))?.collect())
            .unwrap_or_default()
    }

    /// Playlist files the app can rewrite (`.m3u`/`.m3u8`), as (path, name).
    pub fn editable_playlists(&self) -> Vec<(String, String)> {
        self.db
            .prepare("SELECT path, name FROM playlists ORDER BY name COLLATE NOCASE")
            .and_then(|mut q| q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>())
            .unwrap_or_default()
            .into_iter()
            .filter(|(p, _)| is_editable_playlist(Path::new(p)))
            .collect()
    }

    /// The songs of a playlist file, in its order.
    pub fn playlist_paths(&self, pl: &Path) -> Result<Vec<PathBuf>, String> {
        Ok(self.resolve_playlist_tracks(pl)?.into_iter().map(|t| PathBuf::from(t.0)).collect())
    }

    /// Writes a playlist file (`.m3u8` format) and lists it. `paths` replaces the songs it had on this device;
    /// entries that aren't (stream URLs, songs not copied over yet) stay as written: the song slots of the old file
    /// take `paths` in order, the rest keep their line, and any extra songs go at the end.
    pub fn save_playlist(&self, pl: &Path, paths: &[PathBuf]) -> Result<(), String> {
        if !is_editable_playlist(pl) {
            return Err("only .m3u and .m3u8 playlists can be edited".into());
        }
        let rows: Vec<crate::playlist::M3uLine> = paths
            .iter()
            .map(|p| {
                let (title, artist, ms) = self
                    .db
                    .query_row("SELECT title, artist, dur_ms FROM tracks WHERE path = ?1", [p.to_string_lossy()], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?.max(0) as u64))
                    })
                    .unwrap_or_else(|_| (p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(), String::new(), 0));
                crate::playlist::M3uLine::Song(p.clone(), title, artist, ms)
            })
            .collect();
        let mut songs = rows.into_iter();
        let mut lines: Vec<crate::playlist::M3uLine> = crate::playlist::playlist_entries(pl, &self.by_filename()?)?
            .into_iter()
            .filter_map(|(raw, p)| if p.is_some() { songs.next() } else { Some(crate::playlist::M3uLine::Raw(raw)) })
            .collect();
        lines.extend(songs);
        if let Some(parent) = pl.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        crate::playlist::write_m3u8_lines(pl, &lines)?;
        let name = pl.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        // mtime -1: the next scan sees a change and re-lists playlists from disk
        self.db
            .execute("INSERT OR REPLACE INTO playlists(path, name, mtime) VALUES(?1, ?2, -1)", params![pl.to_string_lossy(), name])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Creates `<music root>/Playlists/<name>.m3u8` holding these songs; returns its path.
    pub fn create_playlist(&self, music_root: &Path, name: &str, paths: &[PathBuf]) -> Result<PathBuf, String> {
        let pl = music_root.join("Playlists").join(format!("{}.m3u8", safe_file_name(name)?));
        if pl.exists() {
            return Err(format!("a playlist called {name} already exists"));
        }
        self.save_playlist(&pl, paths)?;
        Ok(pl)
    }

    pub fn add_to_playlist<P: AsRef<Path>>(&self, pl: &Path, songs: &[P]) -> Result<(), String> {
        let mut paths = self.playlist_paths(pl)?;
        paths.extend(songs.iter().map(|s| s.as_ref().to_path_buf()));
        self.save_playlist(pl, &paths)
    }

    /// Renames a playlist file in its folder; returns the new path.
    pub fn rename_playlist(&self, pl: &Path, name: &str) -> Result<PathBuf, String> {
        let ext = pl.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_else(|| "m3u8".into());
        let to = pl.with_file_name(format!("{}.{ext}", safe_file_name(name)?));
        // storage that ignores case has "Rock" already when "rock" is renamed to it
        if to.exists() && std::fs::canonicalize(&to).ok() != std::fs::canonicalize(pl).ok() {
            return Err(format!("a playlist called {name} already exists"));
        }
        std::fs::rename(pl, &to).map_err(|e| e.to_string())?;
        self.db
            .execute(
                "UPDATE playlists SET path = ?2, name = ?3, mtime = -1 WHERE path = ?1",
                params![pl.to_string_lossy(), to.to_string_lossy(), name.trim()],
            )
            .map_err(|e| e.to_string())?;
        Ok(to)
    }

    pub fn delete_playlist(&self, pl: &Path) -> Result<(), String> {
        if !is_editable_playlist(pl) {
            return Err("only .m3u and .m3u8 playlists can be deleted here".into());
        }
        std::fs::remove_file(pl).map_err(|e| e.to_string())?;
        self.db.execute("DELETE FROM playlists WHERE path = ?1", [pl.to_string_lossy()]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// A song's saved start and end markers, ms (0 = none for that end).
    pub fn markers(&self, path: &str) -> (u64, u64) {
        self.db
            .query_row("SELECT start_ms, end_ms FROM markers WHERE path = ?1", [path], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .map_or((0, 0), |(a, b)| (a.max(0) as u64, b.max(0) as u64))
    }

    /// Saves a song's start and end markers; (0, 0) removes them.
    pub fn set_markers(&self, path: &str, start_ms: u64, end_ms: u64) -> Result<(), String> {
        if start_ms == 0 && end_ms == 0 {
            self.db.execute("DELETE FROM markers WHERE path = ?1", [path])
        } else {
            self.db.execute("INSERT OR REPLACE INTO markers(path, start_ms, end_ms) VALUES(?1, ?2, ?3)", params![path, start_ms as i64, end_ms as i64])
        }
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    /// Where a long track (audiobook, mix) was left, if it was.
    pub fn resume_pos(&self, path: &str) -> Option<u64> {
        self.db.query_row("SELECT pos_ms FROM resume WHERE path = ?1", [path], |r| r.get::<_, i64>(0)).ok().map(|v| v.max(0) as u64)
    }

    /// Remembers (or with `None`, forgets) where a long track was left.
    pub fn set_resume_pos(&self, path: &str, pos_ms: Option<u64>) -> Result<(), String> {
        match pos_ms {
            Some(p) => self.db.execute("INSERT OR REPLACE INTO resume(path, pos_ms) VALUES(?1, ?2)", params![path, p as i64]),
            None => self.db.execute("DELETE FROM resume WHERE path = ?1", [path]),
        }
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    /// The summed length of these files (ones not in the library count as 0).
    pub fn total_ms(&self, paths: &[PathBuf]) -> u64 {
        let Ok(mut q) = self.db.prepare("SELECT path, dur_ms FROM tracks") else { return 0 };
        let Ok(rows) = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) else { return 0 };
        let dur: HashMap<String, i64> = rows.flatten().collect();
        paths.iter().filter_map(|p| dur.get(p.to_string_lossy().as_ref())).map(|&d| d.max(0) as u64).sum()
    }

    pub fn skip_cooldown_hours(&self) -> i64 {
        self.get_setting("skip_cooldown_hours")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(48)
    }

    pub fn dislike_cooldown_days(&self) -> i64 {
        self.get_setting("dislike_cooldown_days")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(30)
    }

    pub fn clear_all_cooldowns(&self) -> Result<usize, String> {
        self.db
            .execute("UPDATE stats SET cooldown_until = 0 WHERE cooldown_until > 0", [])
            .map_err(|e| e.to_string())
    }

    pub fn restore_all_hidden(&self) -> Result<usize, String> {
        self.db
            .execute("UPDATE stats SET review = 0, dislikes = 0, cooldown_until = 0 WHERE review != 0", [])
            .map_err(|e| e.to_string())
    }

    pub fn export_liked_m3u8(&self, out_path: &Path) -> Result<usize, String> {
        let mut q = self
            .db
            .prepare(
                "SELECT t.path, t.title, t.artist, t.dur_ms
                 FROM tracks t JOIN stats s ON s.path = t.path
                 WHERE s.likes > 0 AND s.review = 0
                 ORDER BY s.likes DESC, COALESCE(s.plays, 0) DESC, t.title COLLATE NOCASE",
            )
            .map_err(|e| e.to_string())?;
        let rows = q
            .query_map([], |r| {
                Ok((
                    PathBuf::from(r.get::<_, String>(0)?),
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?.max(0) as u64,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        if let Some(parent) = out_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        crate::playlist::write_m3u8(out_path, &rows)?;
        Ok(rows.len())
    }

    /// Rates `path`: `+1` = 👍 (Car Keepers, clears cooldown/review), `-1` = 👎 (30d → 90d → Review list),
    /// `0` = clear cooldown/review (e.g. "Keep" from Review list). Returns updated [`TrackStats`].
    /// The rating columns of a song as they are now, so a rating can be taken back ([`Self::restore_rating`]).
    pub fn rating_snapshot(&self, path: &str) -> Option<[i64; 6]> {
        self.ensure_stats(path).ok()?;
        self.db
            .query_row(
                "SELECT likes, dislikes, cooldown_until, review, last_dislike, early_skips FROM stats WHERE path = ?1",
                [path],
                |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?]),
            )
            .ok()
    }

    pub fn restore_rating(&self, path: &str, s: [i64; 6]) -> Result<(), String> {
        self.db
            .execute(
                "UPDATE stats SET likes = ?2, dislikes = ?3, cooldown_until = ?4, review = ?5, last_dislike = ?6, early_skips = ?7 WHERE path = ?1",
                params![path, s[0], s[1], s[2], s[3], s[4], s[5]],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn rate(&self, path: &str, v: i32) -> Result<TrackStats, String> {
        self.rate_at(path, v, now_unix())
    }

    pub fn rate_at(&self, path: &str, v: i32, now: i64) -> Result<TrackStats, String> {
        self.ensure_stats(path)?;
        let (mut likes, mut dislikes, last_dislike): (i64, i64, i64) = self
            .db
            .query_row(
                "SELECT likes, dislikes, last_dislike FROM stats WHERE path = ?1",
                [path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| e.to_string())?;

        // Plan §4: dislikes older than a year expire, because tastes change.
        if dislikes > 0 && last_dislike > 0 && now - last_dislike > 365 * DAY_SECS {
            dislikes = 0;
        }

        if v > 0 {
            likes = (likes + 1).max(1);
            self.db
                .execute(
                    "UPDATE stats SET likes = ?2, early_skips = 0, cooldown_until = 0, review = 0 WHERE path = ?1",
                    params![path, likes],
                )
                .map_err(|e| e.to_string())?;
        } else if v < 0 {
            dislikes += 1;
            let base_days = self.dislike_cooldown_days();
            let (cooldown, review) = if base_days <= 0 {
                (0, 1)
            } else {
                match dislikes {
                    1 => (now + base_days * DAY_SECS, 0),
                    2 => (now + (base_days * 3) * DAY_SECS, 0),
                    _ => (0, 1),
                }
            };
            self.db
                .execute(
                    "UPDATE stats SET dislikes = ?2, cooldown_until = ?3, review = ?4, last_dislike = ?5 WHERE path = ?1",
                    params![path, dislikes, cooldown, review, now],
                )
                .map_err(|e| e.to_string())?;
        } else {
            self.db
                .execute("UPDATE stats SET dislikes = 0, cooldown_until = 0, review = 0 WHERE path = ?1", [path])
                .map_err(|e| e.to_string())?;
        }
        self.track_stats(path)
    }

    /// Marks or unmarks a track as holiday (`Some(true)` = holiday, `Some(false)` = not holiday, `None` = auto).
    /// When rescuing an out-of-season track after a 👎 ("Mark as holiday instead?"), also clears any dislike/cooldown.
    pub fn set_holiday_override(&self, path: &str, ov: Option<bool>, forgive_dislike: bool) -> Result<TrackStats, String> {
        self.ensure_stats(path)?;
        let code = match ov {
            Some(true) => 1,
            Some(false) => -1,
            None => 0,
        };
        if forgive_dislike {
            self.db
                .execute(
                    "UPDATE stats SET holiday_override = ?2, dislikes = MAX(0, dislikes - 1), cooldown_until = 0, review = 0 WHERE path = ?1",
                    params![path, code],
                )
                .map_err(|e| e.to_string())?;
        } else {
            self.db
                .execute("UPDATE stats SET holiday_override = ?2 WHERE path = ?1", params![path, code])
                .map_err(|e| e.to_string())?;
        }
        self.track_stats(path)
    }

    /// Records what happened when a track finished or was skipped (plan §4):
    /// - Played >= 50% or >= 4 min: +1 play, +1 started.
    /// - Skipped in first 10 s: +1 early_skip, +1 started, 2-day mood rest.
    /// - Mood skip (< 50%, after 10 s): 2-day mood rest, excluded from completion_rate (`started` unchanged).
    pub fn record_outcome(&self, path: &str, played_ms: u64, dur_ms: u64, manual_skip: bool) -> Result<(), String> {
        self.record_outcome_at(path, played_ms, dur_ms, manual_skip, now_unix())
    }

    pub fn record_outcome_at(&self, path: &str, played_ms: u64, dur_ms: u64, manual_skip: bool, now: i64) -> Result<(), String> {
        if path.is_empty() {
            return Ok(());
        }
        self.ensure_stats(path)?;
        let half = if dur_ms > 0 { dur_ms / 2 } else { 30_000 };
        if played_ms >= 240_000 || (dur_ms > 0 && played_ms >= half) || (!manual_skip && played_ms >= 15_000) {
            self.db
                .execute(
                    "UPDATE stats SET plays = plays + 1, started = started + 1, last_played = ?2 WHERE path = ?1",
                    params![path, now],
                )
                .map_err(|e| e.to_string())?;
            self.db
                .execute("INSERT INTO plays_log(path, at, ms) VALUES(?1, ?2, ?3)", params![path, now, played_ms as i64])
                .map_err(|e| e.to_string())?;
            // Last.fm and ListenBrainz take songs over 30 s, stamped with when they started
            for (on, table) in [("lastfm_scrobble", "lastfm_outbox"), ("lb_scrobble", "lb_outbox")] {
                if self.get_setting(on).as_deref() != Some("1") {
                    continue;
                }
                self.db
                    .execute(
                        &format!(
                            "INSERT INTO {table}(kind, artist, title, album, at, dur)
                             SELECT 'scrobble', {WHO}, t.title, t.album, ?2, t.dur_ms / 1000 FROM tracks t
                             WHERE t.path = ?1 AND t.dur_ms > 30000 AND t.title != '' AND {WHO} != ''"
                        ),
                        params![path, now - (played_ms / 1000) as i64],
                    )
                    .map_err(|e| e.to_string())?;
            }
        } else if manual_skip && played_ms >= 1_500 {
            let skip_hrs = self.skip_cooldown_hours();
            let rest = if skip_hrs > 0 { now + skip_hrs * 3600 } else { 0 };
            if played_ms < 10_000 {
                self.db
                    .execute(
                        "UPDATE stats SET early_skips = early_skips + 1, started = started + 1, cooldown_until = MAX(cooldown_until, ?2) WHERE path = ?1 AND likes = 0",
                        params![path, rest],
                    )
                    .map_err(|e| e.to_string())?;
            } else if rest > 0 {
                self.db
                    .execute(
                        "UPDATE stats SET cooldown_until = MAX(cooldown_until, ?2) WHERE path = ?1 AND likes = 0",
                        params![path, rest],
                    )
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    fn ensure_stats(&self, path: &str) -> Result<(), String> {
        self.db.execute("INSERT OR IGNORE INTO stats(path) VALUES(?1)", [path]).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn track_stats(&self, path: &str) -> Result<TrackStats, String> {
        let auto_hol: i64 = self.db.query_row("SELECT auto_holiday FROM tracks WHERE path = ?1", [path], |r| r.get(0)).unwrap_or(0);
        let row = self
            .db
            .query_row(
                "SELECT likes, dislikes, plays, started, early_skips, cooldown_until, review, holiday_override FROM stats WHERE path = ?1",
                [path],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let (likes, dislikes, plays, started, early_skips, cooldown_until, rev, ov) = row.unwrap_or((0, 0, 0, 0, 0, 0, 0, 0));
        let holiday_override = match ov {
            1 => Some(true),
            -1 => Some(false),
            _ => None,
        };
        let is_holiday = holiday_override.unwrap_or(auto_hol != 0);
        let completion = if started > 0 { plays as f64 / started as f64 } else { 0.0 };
        let early_patterns = (early_skips / 3) as f64;
        let score = likes as f64 * 3.0 + completion * 2.0 - dislikes as f64 * 2.0 - early_patterns;
        Ok(TrackStats {
            likes,
            dislikes,
            plays,
            started,
            early_skips,
            cooldown_until,
            review: rev != 0,
            holiday_override,
            is_holiday,
            score,
        })
    }

    pub fn track_row(&self, path: &str) -> Option<TrackRow> {
        self.db
            .query_row(
                "SELECT t.path, t.title, t.artist, t.album, t.genre, t.year, t.track, t.dur_ms,
                        COALESCE(s.likes, 0), COALESCE(s.dislikes, 0), COALESCE(s.plays, 0),
                        COALESCE(s.cooldown_until, 0), COALESCE(s.review, 0),
                        CASE WHEN COALESCE(s.holiday_override, 0) = 1 THEN 1
                             WHEN COALESCE(s.holiday_override, 0) = -1 THEN 0
                             ELSE t.auto_holiday END
                 FROM tracks t LEFT JOIN stats s ON s.path = t.path
                 WHERE t.path = ?1",
                [path],
                |r| {
                    Ok(TrackRow {
                        path: r.get(0)?,
                        title: r.get(1)?,
                        artist: r.get(2)?,
                        album: r.get(3)?,
                        genre: r.get(4)?,
                        year: r.get::<_, i64>(5)?.max(0) as u32,
                        track: r.get::<_, i64>(6)?.max(0) as u32,
                        dur_ms: r.get::<_, i64>(7)?.max(0) as u64,
                        likes: r.get(8)?,
                        dislikes: r.get(9)?,
                        plays: r.get(10)?,
                        cooldown_until: r.get(11)?,
                        review: r.get::<_, i64>(12)? != 0,
                        is_holiday: r.get::<_, i64>(13)? != 0,
                    })
                },
            )
            .ok()
    }

    /// Imports Last.fm CSV exports (`loved.csv`, `top_tracks.csv`, `seasonal_candidates.csv`) from `dir`,
    /// matching `(artist, track)` case-insensitively against local tracks. Returns `(loved, top, seasonal)` matched counts.
    /// Imports a Last.fm export folder: loved, top tracks, seasonal candidates and every scrobble.
    /// Returns (loved, top, seasonal, scrobbles).
    pub fn import_lastfm_dir(&mut self, dir: &Path) -> Result<(usize, usize, usize, usize), String> {
        let mut by_key: HashMap<(String, String), Vec<String>> = HashMap::new();
        let mut by_title: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut q = self.db.prepare("SELECT path, artist, title FROM tracks").map_err(|e| e.to_string())?;
            let rows = q
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
                .map_err(|e| e.to_string())?;
            for row in rows.flatten() {
                let (p, a, t) = (row.0, row.1.trim().to_ascii_lowercase(), row.2.trim().to_ascii_lowercase());
                by_key.entry((a, t.clone())).or_default().push(p.clone());
                by_title.entry(t).or_default().push(p);
            }
        }
        let lookup = |artist: &str, track: &str| -> Vec<String> {
            let a = artist.trim().to_ascii_lowercase();
            let t = track.trim().to_ascii_lowercase();
            if let Some(v) = by_key.get(&(a.clone(), t.clone())) {
                return v.clone();
            }
            // Also handle "Artist - Title" rows common in Monstercat/YouTube scrobbles
            if let Some((_, stripped)) = t.split_once(" - ")
                && let Some(v) = by_title.get(stripped.trim())
            {
                return v.clone();
            }
            Vec::new()
        };

        let tx = self.db.transaction().map_err(|e| e.to_string())?;
        let (mut n_loved, mut n_top, mut n_season) = (0usize, 0usize, 0usize);

        if let Ok(csv) = std::fs::read_to_string(dir.join("loved.csv")) {
            for line in csv.lines().skip(1) {
                let cols = parse_csv_line(line);
                if cols.len() >= 2 {
                    for p in lookup(&cols[0], &cols[1]) {
                        tx.execute("INSERT OR IGNORE INTO stats(path) VALUES(?1)", [&p]).map_err(|e| e.to_string())?;
                        tx.execute("UPDATE stats SET likes = MAX(likes, 1) WHERE path = ?1", [&p]).map_err(|e| e.to_string())?;
                        n_loved += 1;
                    }
                }
            }
        }

        if let Ok(csv) = std::fs::read_to_string(dir.join("top_tracks.csv")) {
            for line in csv.lines().skip(1) {
                let cols = parse_csv_line(line);
                if cols.len() >= 3
                    && let Ok(pc) = cols[2].trim().parse::<i64>()
                {
                    for p in lookup(&cols[0], &cols[1]) {
                        tx.execute("INSERT OR IGNORE INTO stats(path) VALUES(?1)", [&p]).map_err(|e| e.to_string())?;
                        tx.execute("UPDATE stats SET plays = MAX(plays, ?2), started = MAX(started, ?2) WHERE path = ?1", params![p, pc])
                            .map_err(|e| e.to_string())?;
                        n_top += 1;
                    }
                }
            }
        }

        if let Ok(csv) = std::fs::read_to_string(dir.join("seasonal_candidates.csv")) {
            for line in csv.lines().skip(1) {
                let cols = parse_csv_line(line);
                if cols.len() >= 4
                    && cols[3].trim().parse::<f64>().is_ok_and(|sh| sh >= 0.8)
                {
                    for p in lookup(&cols[0], &cols[1]) {
                        tx.execute("INSERT OR IGNORE INTO stats(path) VALUES(?1)", [&p]).map_err(|e| e.to_string())?;
                        tx.execute("UPDATE stats SET holiday_override = CASE WHEN holiday_override = 0 THEN 1 ELSE holiday_override END WHERE path = ?1", [&p])
                            .map_err(|e| e.to_string())?;
                        n_season += 1;
                    }
                }
            }
        }

        // every scrobble with its time, for the year in review; a fresh export replaces the last import
        let mut n_scrobbles = 0usize;
        if let Ok(csv) = std::fs::read_to_string(dir.join("scrobbles.csv")) {
            tx.execute("DELETE FROM scrobbles", []).map_err(|e| e.to_string())?;
            let mut known: HashMap<(String, String), (i64, String)> = HashMap::new();
            {
                let mut q = tx.prepare("SELECT lower(trim(artist)), lower(trim(title)), dur_ms, genre FROM tracks").map_err(|e| e.to_string())?;
                let rows = q.query_map([], |r| Ok(((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?)))).map_err(|e| e.to_string())?;
                known.extend(rows.flatten());
            }
            let mut ins = tx
                .prepare("INSERT INTO scrobbles(at, artist, track, album, ms, genre) VALUES(?1, ?2, ?3, ?4, ?5, ?6)")
                .map_err(|e| e.to_string())?;
            for line in csv.lines().skip(1) {
                let c = parse_csv_line(line);
                let Some(at) = c.first().and_then(|u| parse_utc(u)) else { continue };
                let (artist, track, album) = (c.get(1).cloned().unwrap_or_default(), c.get(2).cloned().unwrap_or_default(), c.get(3).cloned().unwrap_or_default());
                // the song's length and genre when it's in the library; otherwise Last.fm's usual 3.5 min guess
                let (ms, genre) = known
                    .get(&(artist.trim().to_lowercase(), track.trim().to_lowercase()))
                    .cloned()
                    .unwrap_or((210_000, String::new()));
                ins.execute(params![at, artist, track, album, ms, genre]).map_err(|e| e.to_string())?;
                n_scrobbles += 1;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok((n_loved, n_top, n_season, n_scrobbles))
    }

    /// Looks up the Album, Artist, Folder, and Genre browse nodes for `path` (falls back to `fallback_tags` or live
    /// file probe if the file has not been indexed in SQLite yet).
    pub fn links_for_path(&self, path: &str) -> Option<TrackLinks> {
        self.links_for_path_with_tags(path, None)
    }

    /// Non-blocking version of [`Self::links_for_path`] for the UI render loop: uses `fallback_tags` (from `Engine::status`)
    /// instead of probing the audio file on disk when the track is not yet in SQLite.
    pub fn links_for_path_with_tags(&self, path: &str, fallback_tags: Option<&crate::decode::Tags>) -> Option<TrackLinks> {
        if path.is_empty() {
            return None;
        }
        let from_db: Option<(String, String, String, String)> = self
            .db
            .query_row(
                &format!("SELECT t.album, {WHO}, t.folder, t.genre FROM tracks t WHERE t.path = ?1"),
                [path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .ok();

        let (album, who, folder, genre) = if let Some(t) = from_db {
            t
        } else if let Some(tg) = fallback_tags {
            let p = Path::new(path);
            let folder = p.parent().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            let who = if tg.album_artist.is_empty() {
                tg.artist.clone()
            } else {
                tg.album_artist.clone()
            };
            (tg.album.clone(), who, folder, tg.genre.clone())
        } else {
            let p = Path::new(path);
            let folder = p.parent().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            if let Some(d) = (!crate::decode::is_url(p)).then(|| Decoder::open(p).ok()).flatten() {
                let who = if d.tags.album_artist.is_empty() {
                    d.tags.artist
                } else {
                    d.tags.album_artist
                };
                (d.tags.album, who, folder, d.tags.genre)
            } else {
                (String::new(), String::new(), folder, String::new())
            }
        };

        let folder_name = Path::new(&folder)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| folder.clone());

        Some(TrackLinks {
            album: (!album.is_empty()).then(|| (format!("album{SEP}{who}{SEP}{album}"), album)),
            // the first of several names, matching the split Artists/Genres lists
            artist: (!who.is_empty()).then(|| split_names(&who, false).swap_remove(0)).map(|a| (format!("artist{SEP}{a}"), a)),
            folder: (!folder.is_empty()).then(|| (format!("folder{SEP}{folder}"), folder_name)),
            genre: (!genre.is_empty()).then(|| split_names(&genre, true).swap_remove(0)).map(|g| (format!("genre{SEP}{g}"), g)),
            mix: Some((format!("mix{SEP}{path}"), "Instant Mix".into())),
            add_to: self
                .editable_playlists()
                .into_iter()
                .map(|(pl, name)| (format!("addpl{SEP}{pl}{SEP}{path}"), name))
                .chain([(format!("newpl{SEP}{path}"), "New playlist…".into())])
                .collect(),
            stars: self.stars(path),
            eq_for: self.eq_for(path),
            eq_presets: crate::dsp::PRESETS
                .iter()
                .map(|p| p.0.to_string())
                .chain(crate::dsp::parse_presets(&self.get_setting("eq_presets").unwrap_or_default()).into_iter().map(|p| p.0))
                .collect(),
        })
    }

    /// The items under a browse node ("" is the root).
    pub fn children(&self, node: &str) -> Result<Vec<Item>, String> {
        self.children_with_current(node, "")
    }

    /// Like [`Self::children`], and when `node` is root `""` and `current_path` is non-empty, pins 1-tap
    /// drill-down items for the currently playing track's Album, Artist, and Folder at the top (for Android Auto).
    pub fn children_with_current(&self, node: &str, current_path: &str) -> Result<Vec<Item>, String> {
        let dir = |id: &str, title: &str, sub: &str| Item { id: id.into(), title: title.into(), subtitle: sub.into(), playable: false };
        let (kind, rest) = node.split_once(SEP).unwrap_or((node, ""));
        let hide_unknown = self.get_setting("hide_unknown").is_some_and(|v| v == "1");
        // "Hide small artists/albums/genres": fewer songs than this and the entry is left out
        let min_songs = self.get_setting("min_group_songs").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        let list = |sql: &str, kind: &str, args: &[&str]| -> Result<Vec<Item>, String> {
            let mut q = self.db.prepare(sql).map_err(|e| e.to_string())?;
            let rows = q
                .query_map(rusqlite::params_from_iter(args), |r| {
                    let (a, b, n): (String, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
                    Ok((a, b, n))
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for row in rows {
                let (a, b, n) = row.map_err(|e| e.to_string())?;
                if matches!(kind, "artist" | "album" | "album_any" | "genre") && ((hide_unknown && a.is_empty()) || n < min_songs) {
                    continue; // the "Unknown Artist/Album/Genre" entry, or a small one
                }
                let songs = format!("{n} song{}", if n == 1 { "" } else { "s" });
                out.push(match kind {
                    "artist" => Item { id: format!("artist{SEP}{a}"), title: or_unknown(&a, "artist"), subtitle: songs, playable: false },
                    "album" => Item { id: format!("album{SEP}{b}{SEP}{a}"), title: or_unknown(&a, "album"), subtitle: or_unknown(&b, "artist"), playable: false },
                    "album_any" => Item { id: format!("album_any{SEP}{a}"), title: or_unknown(&a, "album"), subtitle: or_unknown(&b, "artist"), playable: false },
                    "genre" => Item { id: format!("genre{SEP}{a}"), title: or_unknown(&a, "genre"), subtitle: songs, playable: false },
                    "year" => Item { id: format!("year{SEP}{a}"), title: a, subtitle: songs, playable: false },
                    "composer" => Item { id: format!("composer{SEP}{a}"), title: a, subtitle: songs, playable: false },
                    _ => Item { id: format!("folder{SEP}{a}"), title: b, subtitle: songs, playable: false },
                });
            }
            Ok(out)
        };
        let albums = format!("SELECT t.album, {WHO} AS w, COUNT(*) FROM tracks t");
        Ok(match kind {
            "" => {
                let liked_n: i64 = self.db.query_row("SELECT COUNT(*) FROM stats WHERE likes > 0 AND review = 0", [], |r| r.get(0)).unwrap_or(0);
                let review_n: i64 = self.db.query_row("SELECT COUNT(*) FROM stats WHERE review != 0", [], |r| r.get(0)).unwrap_or(0);
                let pl_n: i64 = self.db.query_row("SELECT COUNT(*) FROM playlists", [], |r| r.get(0)).unwrap_or(0);
                let mut root_items = Vec::new();
                if let Some(links) = self.links_for_path(current_path) {
                    if let Some((id, alb)) = links.album {
                        root_items.push(dir(&id, &alb, "Current album"));
                    }
                    if let Some((id, art)) = links.artist {
                        root_items.push(dir(&id, &art, "Current artist"));
                    }
                    if let Some((id, fld)) = links.folder {
                        root_items.push(dir(&id, &fld, "Current folder"));
                    }
                }
                root_items.extend([
                    Item { id: "shuffle".into(), title: "Shuffle".into(), subtitle: String::new(), playable: true },
                    Item { id: "shuffle_albums".into(), title: "Shuffle Albums".into(), subtitle: "Whole albums, in order".into(), playable: true },
                    dir("all", "Tracks", ""),
                    dir("albums", "Albums", ""),
                    dir("artists", "Artists", ""),
                    dir("folders", "Folders", ""),
                    dir("genres", "Genres", ""),
                    dir("keepers", "Liked", &format!("{liked_n} tracks")),
                    dir("recent", "Recently Added", ""),
                ]);
                if pl_n > 0 {
                    root_items.push(dir("playlists", "Playlists", &format!("{pl_n} files")));
                }
                if review_n > 0 {
                    root_items.push(dir("review", "Hidden", &format!("{review_n} tracks")));
                }
                root_items
            }
            "playlists" => {
                let mut q = self
                    .db
                    .prepare("SELECT path, name FROM playlists ORDER BY name COLLATE NOCASE")
                    .map_err(|e| e.to_string())?;
                let rows = q
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| e.to_string())?;
                let mut out = Vec::new();
                for row in rows {
                    let (pt, nm) = row.map_err(|e| e.to_string())?;
                    let ext = Path::new(&pt)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|s| s.to_ascii_uppercase())
                        .unwrap_or_else(|| "PLAYLIST".into());
                    out.push(Item {
                        id: format!("playlist{SEP}{pt}"),
                        title: nm,
                        subtitle: format!("{ext} playlist"),
                        playable: false,
                    });
                }
                out
            }
            "artists" => list(
                &format!("SELECT c.name AS w, '', COUNT(*) FROM credits c WHERE c.kind = 'artist' GROUP BY w ORDER BY w = '', {} COLLATE NOCASE", no_the("w")),
                "artist",
                &[],
            )?,
            "albums" => {
                let order = match self.get_setting("sort_albums").as_deref() {
                    Some("artist") => format!("w = '', {} COLLATE NOCASE, MAX(t.year), t.album COLLATE NOCASE", no_the("w")),
                    Some("year") => "MAX(t.year) DESC, t.album COLLATE NOCASE".to_string(),
                    Some("added") => "MAX(t.mtime) DESC".to_string(),
                    _ => format!("t.album = '', {} COLLATE NOCASE", no_the("t.album")),
                };
                if self.get_setting("merge_albums").as_deref() == Some("1") {
                    // one entry per album title, whoever the artists are (compilations tagged per track)
                    let merged = format!(
                        "SELECT t.album, CASE WHEN COUNT(DISTINCT {WHO}) > 1 THEN 'Various artists' ELSE MAX({WHO}) END AS w, COUNT(*) FROM tracks t GROUP BY t.album ORDER BY {order}"
                    );
                    list(&merged, "album_any", &[])?
                } else {
                    list(&format!("{albums} GROUP BY t.album, w ORDER BY {order}"), "album", &[])?
                }
            }
            "artist" => {
                let by = "t.path IN (SELECT path FROM credits WHERE kind = 'artist' AND name = ?1)";
                let mut albs = list(&format!("{albums} WHERE {by} GROUP BY t.album, w ORDER BY MAX(t.year), t.album COLLATE NOCASE"), "album", &[rest])?;
                let total_songs: i64 = self.db.query_row(&format!("SELECT COUNT(*) FROM tracks t WHERE {by}"), [rest], |r| r.get(0)).unwrap_or(0);
                if albs.len() <= 1 {
                    // Single-album or untagged-album artist: show all their songs directly so 1 click reaches the tracks!
                    self.track_items(&format!("artist_all{SEP}{rest}"))?
                } else {
                    albs.insert(
                        0,
                        Item {
                            id: format!("artist_all{SEP}{rest}"),
                            title: "All Tracks".into(),
                            subtitle: format!("{total_songs} songs"),
                            playable: false,
                        },
                    );
                    albs
                }
            }
            // artists and albums whose names hold every word, then the matching tracks
            "search" => {
                let fixed = self.fix_search(rest);
                let node = &format!("search{SEP}{fixed}");
                let words: Vec<String> = fixed.split_whitespace().map(|w| format!("%{w}%")).collect();
                let args: Vec<&str> = words.iter().map(String::as_str).collect();
                let like = |col: &str| (1..=args.len()).map(|i| format!("{col} LIKE ?{i}")).collect::<Vec<_>>().join(" AND ");
                if args.is_empty() {
                    Vec::new()
                } else {
                    let mut out = list(
                        &format!("SELECT {WHO} AS w, '', COUNT(*) FROM tracks t WHERE {} GROUP BY w ORDER BY w COLLATE NOCASE LIMIT 20", like(WHO)),
                        "artist",
                        &args,
                    )?;
                    out.iter_mut().for_each(|i| i.subtitle = format!("Artist · {}", i.subtitle));
                    let mut albs = list(
                        &format!("{albums} WHERE t.album != '' AND {} GROUP BY t.album, w ORDER BY t.album COLLATE NOCASE LIMIT 30", like("t.album")),
                        "album",
                        &args,
                    )?;
                    albs.iter_mut().for_each(|i| i.subtitle = format!("Album · {}", i.subtitle));
                    out.extend(albs);
                    out.extend(self.track_items(node)?);
                    out
                }
            }
            "recent_albums" => list(&format!("{albums} GROUP BY t.album, w ORDER BY MAX(t.mtime) DESC LIMIT 100"), "album", &[])?,
            "years" => list("SELECT CAST(t.year AS TEXT), '', COUNT(*) FROM tracks t WHERE t.year > 0 GROUP BY t.year ORDER BY t.year DESC", "year", &[])?,
            "bookmarks" => self
                .bookmarks(None)
                .into_iter()
                .map(|(id, path, pos)| {
                    let title = self
                        .db
                        .query_row("SELECT title FROM tracks WHERE path = ?1", [&path], |r| r.get::<_, String>(0))
                        .unwrap_or_else(|_| Path::new(&path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
                    let at = format!("{}:{:02}", pos / 60_000, pos / 1000 % 60);
                    Item { id: format!("bm{SEP}{id}"), title, subtitle: format!("Bookmark at {at}"), playable: true }
                })
                .collect(),
            "composers" => list(
                "SELECT c.name, '', COUNT(*) FROM credits c WHERE c.kind = 'composer' GROUP BY c.name ORDER BY c.name COLLATE NOCASE",
                "composer",
                &[],
            )?,
            "genres" => list(
                "SELECT c.name, '', COUNT(*) FROM credits c WHERE c.kind = 'genre' GROUP BY c.name ORDER BY c.name = '', c.name COLLATE NOCASE",
                "genre",
                &[],
            )?,
            // folders named by their path under the music root, so "Disc 1" folders stay distinguishable
            "folders" if self.get_setting("folders_flat").as_deref() == Some("1") => {
                let mut f = list("SELECT t.folder, t.folder, COUNT(*) FROM tracks t GROUP BY t.folder ORDER BY t.folder COLLATE NOCASE", "folder", &[])?;
                let root = common_prefix(f.iter().map(|i| i.title.as_str()));
                f.iter_mut().for_each(|i| i.title = i.title[root..].trim_start_matches(['/', '\\']).to_string());
                f
            }
            "folders" => self.folder_tree(None)?,
            "dir" => self.folder_tree(Some(rest))?,
            _ => self.track_items(node)?,
        })
    }

    /// A node's tracks as playable items.
    fn track_items(&self, node: &str) -> Result<Vec<Item>, String> {
        let items = self.track_items_plain(node)?;
        Ok(if node == "duplicates" { self.label_duplicates(items) } else { items })
    }

    fn track_items_plain(&self, node: &str) -> Result<Vec<Item>, String> {
        let numbers = self.album_numbers(node);
        Ok(self
            .tracks(node)?
            .into_iter()
            .map(|(path, title, artist)| {
                let title = match numbers.get(&path) {
                    Some(n) => format!("{n}. {title}"),
                    None => title,
                };
                Item { id: format!("{node}{TRACK}{path}"), title, subtitle: or_unknown(&artist, "artist"), playable: true }
            })
            .collect())
    }

    /// Hashes the same-size copies in the Duplicates list that aren't hashed yet (slow: run it off the UI thread).
    /// Returns how many files it hashed.
    pub fn hash_duplicates(&self) -> usize {
        let Ok(items) = self.track_items_plain("duplicates") else { return 0 };
        let (_, meta, same) = self.dup_meta(&items);
        (0..items.len()).filter(|&i| same[i] && self.sha256_of(&meta[i].0, meta[i].1, meta[i].2, false).is_none()).filter(|&i| self.sha256_of(&meta[i].0, meta[i].1, meta[i].2, true).is_some()).count()
    }

    /// Per item: (title, artist) key, (path, size, mtime), and whether another copy has the same size.
    fn dup_meta(&self, items: &[Item]) -> (Vec<(String, String)>, Vec<(String, u64, i64)>, Vec<bool>) {
        let path_of = |i: &Item| i.id.split_once(TRACK).map(|(_, p)| p.to_string()).unwrap_or_default();
        let meta: Vec<(String, u64, i64)> = items
            .iter()
            .map(|i| {
                let p = path_of(i);
                let m = std::fs::metadata(&p).ok();
                let mtime = m.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
                (p, m.map_or(0, |m| m.len()), mtime)
            })
            .collect();
        let keys: Vec<(String, String)> = items.iter().map(|i| (i.title.to_lowercase(), i.subtitle.to_lowercase())).collect();
        let same = (0..items.len()).map(|i| (0..items.len()).any(|j| j != i && keys[j] == keys[i] && meta[j].1 == meta[i].1)).collect();
        (keys, meta, same)
    }

    /// Duplicates: says which copies are the very same file (equal SHA-256) and where each one is.
    /// Only same-size copies can be identical; their hashes come from `hash_duplicates` (cached until a file changes).
    fn label_duplicates(&self, mut items: Vec<Item>) -> Vec<Item> {
        let (keys, meta, same) = self.dup_meta(&items);
        let hashes: Vec<Option<String>> =
            (0..items.len()).map(|i| if same[i] { self.sha256_of(&meta[i].0, meta[i].1, meta[i].2, false) } else { None }).collect();
        for i in 0..items.len() {
            let twin = hashes[i].is_some() && (0..items.len()).any(|j| j != i && keys[j] == keys[i] && hashes[j] == hashes[i]);
            let folder = Path::new(&meta[i].0).parent().and_then(|f| f.file_name()).map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            let what = if twin {
                "identical file"
            } else if same[i] && hashes[i].is_none() {
                "same size, checking…"
            } else {
                "different file"
            };
            items[i].subtitle = format!("{} · {what} · {folder}", items[i].subtitle);
        }
        items
    }

    /// A file's SHA-256 (hex), from the cache while its size and mtime are unchanged; `compute` reads the file on a miss.
    fn sha256_of(&self, path: &str, size: u64, mtime: i64, compute: bool) -> Option<String> {
        use sha2::Digest;
        let cached: Option<String> = self
            .db
            .query_row("SELECT sha256 FROM file_hash WHERE path = ?1 AND size = ?2 AND mtime = ?3", params![path, size as i64, mtime], |r| r.get(0))
            .ok();
        if cached.is_some() || !compute {
            return cached;
        }
        let mut f = std::fs::File::open(path).ok()?;
        let mut h = sha2::Sha256::new();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = std::io::Read::read(&mut f, &mut buf).ok()?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let _ = self.db.execute(
            "INSERT OR REPLACE INTO file_hash(path, size, mtime, sha256) VALUES(?1, ?2, ?3, ?4)",
            params![path, size as i64, mtime, hex],
        );
        Some(hex)
    }

    /// One level of the folder tree: the subfolders of `dir` (each with the songs under it), then the songs in `dir`
    /// itself. `None` starts at the folder all music shares.
    fn folder_tree(&self, dir: Option<&str>) -> Result<Vec<Item>, String> {
        let mut q = self.db.prepare("SELECT folder, COUNT(*) FROM tracks GROUP BY folder").map_err(|e| e.to_string())?;
        let folders: Vec<(String, i64)> = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())?.collect::<Result<_, _>>().map_err(|e| e.to_string())?;
        let base = match dir {
            Some(d) => d.to_string(),
            None => {
                let first = folders.first().map_or("", |f| f.0.as_str());
                first[..common_prefix(folders.iter().map(|f| f.0.as_str()))].to_string()
            }
        };
        let mut subs: std::collections::BTreeMap<String, i64> = Default::default();
        let mut own = false;
        for (f, n) in &folders {
            if *f == base {
                own = true;
            } else if let Some(rest) = f.strip_prefix(base.as_str()).and_then(|r| r.strip_prefix(['/', '\\'])) {
                let end = base.len() + 1 + rest.find(['/', '\\']).unwrap_or(rest.len());
                *subs.entry(f[..end].to_string()).or_default() += n;
            }
        }
        let mut out: Vec<Item> = subs
            .into_iter()
            .map(|(d, n)| Item {
                title: d[base.len() + 1..].to_string(),
                id: format!("dir{SEP}{d}"),
                subtitle: format!("{n} song{}", if n == 1 { "" } else { "s" }),
                playable: false,
            })
            .collect();
        out.sort_by_key(|i| i.title.to_lowercase());
        if own {
            out.extend(self.track_items(&format!("folder{SEP}{base}"))?);
        }
        Ok(out)
    }

    /// In an album view, each track's number as shown: "3", or "2-03" when the album has several discs.
    fn album_numbers(&self, node: &str) -> HashMap<String, String> {
        let (album, who) = if let Some(rest) = node.strip_prefix("album_any").and_then(|r| r.strip_prefix(SEP)) {
            (rest, None)
        } else if let Some(rest) = node.strip_prefix("album").and_then(|r| r.strip_prefix(SEP)) {
            let (who, album) = rest.split_once(SEP).unwrap_or(("", rest));
            (album, Some(who))
        } else {
            return HashMap::new();
        };
        let who_filter = if who.is_some() { format!("{WHO} = ?2") } else { "?2 IS NULL".to_string() };
        let Ok(mut q) = self.db.prepare(&format!("SELECT t.path, t.disc, t.track FROM tracks t WHERE t.album = ?1 AND {who_filter}")) else {
            return HashMap::new();
        };
        let Ok(rows) = q.query_map(rusqlite::params![album, who], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))) else {
            return HashMap::new();
        };
        let rows: Vec<_> = rows.flatten().filter(|r| r.2 > 0).collect();
        let discs = rows.iter().map(|r| r.1.max(1)).max().unwrap_or(1) > 1;
        rows.into_iter()
            .map(|(p, d, t)| (p, if discs { format!("{}-{t:02}", d.max(1)) } else { t.to_string() }))
            .collect()
    }

    /// A node's tracks in play order: (path, title, artist).
    pub fn tracks(&self, node: &str) -> Result<Vec<(String, String, String)>, String> {
        self.tracks_at(node, now_unix())
    }

    pub fn tracks_at(&self, node: &str, now: i64) -> Result<Vec<(String, String, String)>, String> {
        let (kind, rest) = node.split_once(SEP).unwrap_or((node, ""));
        let in_album = "t.disc, t.track, t.path";
        let is_hol_expr = "CASE WHEN COALESCE(s.holiday_override, 0) = 1 THEN 1 WHEN COALESCE(s.holiday_override, 0) = -1 THEN 0 ELSE t.auto_holiday END";
        let allow_hol = self.season_mode().allows_holiday_at(now);
        let active_rotation = format!(
            "COALESCE(s.review, 0) = 0 AND COALESCE(s.cooldown_until, 0) <= {now} AND ({allow} OR ({is_hol_expr}) = 0)",
            allow = if allow_hol { "1" } else { "0" }
        );
        let season_only = format!("COALESCE(s.review, 0) = 0 AND ({allow} OR ({is_hol_expr}) = 0)", allow = if allow_hol { "1" } else { "0" });

        let (filter, order, args): (String, String, Vec<String>) = match kind {
            "album" => {
                let (who, album) = rest.split_once(SEP).unwrap_or(("", rest));
                (format!("t.album = ?1 AND {WHO} = ?2"), in_album.into(), vec![album.into(), who.into()])
            }
            "album_any" => ("t.album = ?1".into(), in_album.into(), vec![rest.into()]),
            "artist" | "artist_all" => (
                "t.path IN (SELECT path FROM credits WHERE kind = 'artist' AND name = ?1)".into(),
                format!("t.year, t.album, {in_album}"),
                vec![rest.into()],
            ),
            "genre" => (
                "t.path IN (SELECT path FROM credits WHERE kind = 'genre' AND name = ?1)".into(),
                format!("{WHO}, t.album, {in_album}"),
                vec![rest.into()],
            ),
            "folder" => ("t.folder = ?1".into(), "t.path".into(), vec![rest.into()]),
            // a folder and everything under it
            "dir" => (
                "(t.folder = ?1 OR substr(t.folder, 1, length(?1) + 1) IN (?1 || '/', ?1 || '\\'))".into(),
                "t.path".into(),
                vec![rest.into()],
            ),
            // songs added in the last 60 days that haven't been played yet; playing one files it away
            "inbox" => (
                format!("t.mtime >= {} AND COALESCE(s.plays, 0) = 0 AND COALESCE(s.started, 0) = 0", now - 60 * 86_400),
                "t.mtime DESC, t.album, t.path".into(),
                vec![],
            ),
            // newly added songs show even while they're cooling down after a skip
            "recent" => (season_only, "t.mtime DESC, t.path LIMIT 200".into(), vec![]),
            "shuffle" => {
                // driving mode: only songs that have earned their place (the same score as TrackStats::score)
                let driving = self.get_setting("driving_mode").as_deref() == Some("1") || IN_CAR.load(std::sync::atomic::Ordering::Relaxed);
                let safe = if driving {
                    format!(" AND {SCORE_SQL} >= 0")
                } else {
                    String::new()
                };
                (format!("{active_rotation}{safe}"), format!("{WHO} COLLATE NOCASE, t.album, {in_album}"), vec![])
            }
            "all" => {
                let order = match self.get_setting("sort_songs").as_deref() {
                    Some("artist") => format!("{WHO} = '', {} COLLATE NOCASE, t.album COLLATE NOCASE, {in_album}", no_the(WHO)),
                    Some("album") => format!("t.album = '', t.album COLLATE NOCASE, {in_album}"),
                    Some("added") => "t.mtime DESC, t.path".to_string(),
                    Some("year") => format!("t.year DESC, t.album COLLATE NOCASE, {in_album}"),
                    Some("length") => "t.dur_ms DESC, t.path".to_string(),
                    Some("plays") => "COALESCE(s.plays, 0) DESC, t.title COLLATE NOCASE".to_string(),
                    _ => format!("t.title = '', t.title COLLATE NOCASE, {WHO} COLLATE NOCASE, t.album COLLATE NOCASE, {in_album}"),
                };
                (season_only, order, vec![])
            }
            "smart" => {
                let Some(r) = self.smart_lists().into_iter().find(|l| l.0 == rest).map(|l| l.1) else { return Ok(Vec::new()) };
                let mut f = vec![season_only.clone()];
                if r.min_stars > 0 {
                    f.push(format!("COALESCE(s.stars, 0) >= {}", r.min_stars));
                }
                if let Some(sc) = r.min_score.filter(|s| s.is_finite()) {
                    f.push(format!("{SCORE_SQL} >= {sc}"));
                }
                if r.unplayed_days > 0 {
                    f.push(format!("COALESCE(s.last_played, 0) < {}", now - r.unplayed_days as i64 * 86_400));
                }
                if r.added_days > 0 {
                    f.push(format!("t.mtime >= {}", now - r.added_days as i64 * 86_400));
                }
                if r.min_plays > 0 {
                    f.push(format!("COALESCE(s.plays, 0) >= {}", r.min_plays));
                }
                let mut args = Vec::new();
                if !r.genre.is_empty() {
                    f.push("t.path IN (SELECT path FROM credits WHERE kind = 'genre' AND name LIKE ?1)".into());
                    args.push(format!("%{}%", r.genre));
                }
                let limit = if r.limit > 0 { format!(" LIMIT {}", r.limit) } else { String::new() };
                (f.join(" AND "), format!("{SCORE_SQL} DESC, {WHO} COLLATE NOCASE, t.album, {in_album}{limit}"), args)
            }
            "rated" => (
                "COALESCE(s.stars, 0) > 0".into(),
                format!("s.stars DESC, COALESCE(s.plays, 0) DESC, {WHO} COLLATE NOCASE, t.title COLLATE NOCASE"),
                vec![],
            ),
            "keepers" => (
                format!("COALESCE(s.likes, 0) > 0 AND {active_rotation}"),
                format!("s.likes DESC, COALESCE(s.plays, 0) DESC, {WHO} COLLATE NOCASE, t.title COLLATE NOCASE"),
                vec![],
            ),
            "quiet" => (
                format!("COALESCE(s.plays, 0) > 0 AND COALESCE(s.dislikes, 0) = 0 AND {active_rotation}"),
                format!(
                    "(COALESCE(s.likes,0)*3.0 + (CAST(COALESCE(s.plays,0) AS REAL)/MAX(1, COALESCE(s.started,1)))*2.0 - COALESCE(s.early_skips,0)/3) DESC, COALESCE(s.plays,0) DESC, {WHO} COLLATE NOCASE LIMIT 200"
                ),
                vec![],
            ),
            "season" => (
                format!("({is_hol_expr}) = 1 AND COALESCE(s.review, 0) = 0"),
                format!("{WHO} COLLATE NOCASE, t.album, {in_album}"),
                vec![],
            ),
            "played" => (
                "COALESCE(s.last_played, 0) > 0".into(),
                "s.last_played DESC LIMIT 200".into(),
                vec![],
            ),
            // the same song twice: same title and artist (ignoring case), lengths within 3 s
            "duplicates" => (
                "t.title <> '' AND EXISTS (SELECT 1 FROM tracks d WHERE lower(trim(d.title)) = lower(trim(t.title)) AND d.path <> t.path
                 AND lower(trim(d.artist)) = lower(trim(t.artist)) AND abs(d.dur_ms - t.dur_ms) <= 3000)"
                    .into(),
                "t.title COLLATE NOCASE, t.artist COLLATE NOCASE, t.path".into(),
                vec![],
            ),
            "never" => (
                format!("COALESCE(s.plays, 0) = 0 AND COALESCE(s.started, 0) = 0 AND {season_only}"),
                format!("{WHO} COLLATE NOCASE, t.album, {in_album}"),
                vec![],
            ),
            "composer" => ("t.path IN (SELECT path FROM credits WHERE kind = 'composer' AND name = ?1)".into(), format!("t.album COLLATE NOCASE, {in_album}"), vec![rest.into()]),
            "year" => ("t.year = ?1".into(), format!("{WHO} COLLATE NOCASE, t.album, {in_album}"), vec![rest.into()]),
            "most_month" => {
                let since = now - 30 * 86_400;
                (
                    format!("t.path IN (SELECT path FROM plays_log WHERE at >= {since})"),
                    format!("(SELECT COUNT(*) FROM plays_log p WHERE p.path = t.path AND p.at >= {since}) DESC, s.last_played DESC LIMIT 200"),
                    vec![],
                )
            }
            "most" => (
                "COALESCE(s.plays, 0) > 0".into(),
                format!("s.plays DESC, s.last_played DESC, {WHO} COLLATE NOCASE LIMIT 200"),
                vec![],
            ),
            // what you play around this hour on this kind of day (weekday / weekend), from plays and Last.fm scrobbles
            "timeofday" => {
                let loc = |col: &str, f: &str| format!("strftime('{f}', {col}, 'unixepoch', 'localtime')");
                let cond = format!(
                    "((CAST({h} AS INTEGER) - CAST({hn} AS INTEGER) + 24) % 24) IN (0, 1, 23) AND ({w} IN ('0', '6')) = ({wn} IN ('0', '6'))",
                    h = loc("at", "%H"),
                    hn = loc(&now.to_string(), "%H"),
                    w = loc("at", "%w"),
                    wn = loc(&now.to_string(), "%w"),
                );
                self.fill_hits(&cond)?;
                (format!("t.path IN (SELECT path FROM hits) AND {active_rotation}"), "(SELECT n FROM hits h WHERE h.path = t.path) DESC, t.path LIMIT 100".into(), vec![])
            }
            // songs you played within half an hour of this one, most often first
            "with" => {
                let seed = rest.replace('\'', "''");
                self.fill_hits(&format!(
                    "x.path <> '{seed}' AND EXISTS (SELECT 1 FROM plays_log q WHERE q.path = '{seed}' AND abs(q.at - x.at) < 1800)"
                ))?;
                (format!("t.path IN (SELECT path FROM hits) AND {season_only}"), "(SELECT n FROM hits h WHERE h.path = t.path) DESC, t.path LIMIT 100".into(), vec![])
            }
            // played on this date in earlier years
            "onthisday" => {
                let md = |col: &str| format!("strftime('%m-%d', {col}, 'unixepoch', 'localtime')");
                self.fill_hits(&format!("{} = {} AND at < {}", md("at"), md(&now.to_string()), now - 300 * 86_400))?;
                (format!("t.path IN (SELECT path FROM hits) AND {season_only}"), "(SELECT n FROM hits h WHERE h.path = t.path) DESC, t.path LIMIT 100".into(), vec![])
            }
            "review" => ("COALESCE(s.review, 0) != 0".into(), format!("s.last_dislike DESC, {WHO} COLLATE NOCASE, t.title COLLATE NOCASE"), vec![]),
            "playlist" => return self.resolve_playlist_tracks(Path::new(rest)),
            "search" => {
                // every word somewhere in title, artist or album: "adele skyfall" finds Skyfall by Adele
                let words: Vec<String> = self.fix_search(rest).split_whitespace().map(|w| format!("%{w}%")).collect();
                if words.is_empty() {
                    return Ok(Vec::new());
                }
                let f = (1..=words.len())
                    .map(|i| format!("(t.title || ' ' || t.artist || ' ' || t.album || ' ' || t.album_artist || ' ' || t.lyrics) LIKE ?{i}"))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                (f, format!("{WHO} COLLATE NOCASE, t.album, {in_album} LIMIT 200"), words)
            }
            _ => return Ok(Vec::new()),
        };
        // "Hide short tracks" (jingles, intros, voice memos)
        let min_ms = self.get_setting("min_track_secs").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0).max(0) * 1000;
        let filter = if min_ms > 0 { format!("({filter}) AND t.dur_ms >= {min_ms}") } else { filter };
        // seasonal rules on the big lists too (an artist, genre or folder), unless the list is all holiday songs
        // (a Christmas genre or folder still plays); albums and playlists you open play as they are
        if !allow_hol && matches!(kind, "artist" | "artist_all" | "genre" | "folder" | "dir") {
            let in_season = self.run_tracks(&format!("({filter}) AND ({is_hol_expr}) = 0"), &order, &args)?;
            if !in_season.is_empty() {
                return Ok(in_season);
            }
        }
        self.run_tracks(&filter, &order, &args)
    }

    fn run_tracks(&self, filter: &str, order: &str, args: &[String]) -> Result<Vec<(String, String, String)>, String> {
        let sql = format!("SELECT t.path, t.title, t.artist FROM tracks t LEFT JOIN stats s ON s.path = t.path WHERE {filter} ORDER BY {order}");
        let mut q = self.db.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = q.query_map(rusqlite::params_from_iter(args.iter()), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
    }

    /// Typo tolerance: when no song matches every word, each word found nowhere in the library is swapped for the
    /// closest library word (one edit for short words, two for longer), so "adlee skyfll" searches "adele skyfall".
    fn fix_search(&self, q: &str) -> String {
        let words: Vec<String> = q.split_whitespace().map(str::to_lowercase).collect();
        if words.is_empty() {
            return q.into();
        }
        let hay = "lower(t.title || ' ' || t.artist || ' ' || t.album || ' ' || t.album_artist)";
        let cond = (1..=words.len()).map(|i| format!("lower({hay} || ' ' || t.lyrics) LIKE ?{i}")).collect::<Vec<_>>().join(" AND ");
        let pats: Vec<String> = words.iter().map(|w| format!("%{w}%")).collect();
        let found = self
            .db
            .query_row(&format!("SELECT EXISTS(SELECT 1 FROM tracks t WHERE {cond})"), rusqlite::params_from_iter(&pats), |r| r.get::<_, bool>(0))
            .unwrap_or(true);
        if found {
            return q.into();
        }
        let mut vocab = std::collections::HashSet::new();
        if let Ok(mut st) = self.db.prepare(&format!("SELECT {hay} FROM tracks t"))
            && let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0))
        {
            for line in rows.flatten() {
                vocab.extend(line.split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() >= 2).map(str::to_string));
            }
        }
        words
            .iter()
            .map(|w| {
                let n = w.chars().count();
                if n < 3 || vocab.iter().any(|v| v.contains(w.as_str())) {
                    return w.clone();
                }
                let max = if n <= 4 { 1 } else { 2 };
                vocab
                    .iter()
                    .filter(|v| v.chars().count().abs_diff(n) <= max)
                    .map(|v| (edit_distance(w, v), v))
                    .filter(|(d, _)| *d <= max)
                    .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)))
                    .map_or_else(|| w.clone(), |(_, v)| v.clone())
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Every song's volume notes (offset, scanned gain), for [`crate::decode::GAIN_NOTES`].
    pub fn gain_notes(&self) -> Vec<(PathBuf, crate::decode::GainNote)> {
        let Ok(mut q) = self.db.prepare("SELECT path, user_db, scanned_db, speed FROM stats WHERE user_db != 0 OR scanned_db IS NOT NULL OR speed != 0") else {
            return Vec::new();
        };
        q.query_map([], |r| {
            let note = crate::decode::GainNote {
                user_db: r.get::<_, f64>(1)? as f32,
                scanned_db: r.get::<_, Option<f64>>(2)?.map(|v| v as f32),
                speed: r.get::<_, f64>(3)? as f32,
            };
            Ok((PathBuf::from(r.get::<_, String>(0)?), note))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// Songs not yet measured by [`crate::sonic::analyze`] (internet streams left out).
    pub fn sonic_todo(&self) -> Vec<String> {
        let sql = "SELECT path FROM tracks WHERE path NOT IN (SELECT path FROM sonic) AND path NOT LIKE 'http%' ORDER BY path";
        let Ok(mut q) = self.db.prepare(sql) else { return Vec::new() };
        q.query_map([], |r| r.get(0)).map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    /// Keeps a song's measurements; None marks it as unmeasurable so it isn't tried again.
    pub fn save_sonic(&self, path: &str, f: Option<&crate::sonic::Features>) -> Result<(), String> {
        let f = f.copied().unwrap_or(crate::sonic::Features { bpm: 0.0, key: 0, energy: 0.0, bright: 0.0 });
        self.db
            .execute(
                "INSERT OR REPLACE INTO sonic(path, bpm, key, energy, bright) VALUES(?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![path, f.bpm, f.key, f.energy, f.bright],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Every measured song still in the library.
    pub fn sonic_all(&self) -> Vec<(String, crate::sonic::Features)> {
        let sql = "SELECT s.path, s.bpm, s.key, s.energy, s.bright FROM sonic s JOIN tracks t ON t.path = s.path WHERE s.bpm > 0";
        let Ok(mut q) = self.db.prepare(sql) else { return Vec::new() };
        q.query_map([], |r| Ok((r.get(0)?, crate::sonic::Features { bpm: r.get(1)?, key: r.get(2)?, energy: r.get(3)?, bright: r.get(4)? })))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    pub fn sonic_of(&self, path: &str) -> Option<crate::sonic::Features> {
        self.db
            .query_row("SELECT bpm, key, energy, bright FROM sonic WHERE path = ?1 AND bpm > 0", [path], |r| {
                Ok(crate::sonic::Features { bpm: r.get(0)?, key: r.get(1)?, energy: r.get(2)?, bright: r.get(3)? })
            })
            .ok()
    }

    /// "Sounds like" radio: the seed, then the `n` measured songs that sound most like it.
    pub fn sonic_radio(&self, seed: &str, n: usize) -> Vec<String> {
        let Some(s) = self.sonic_of(seed) else { return Vec::new() };
        let mut all: Vec<(f32, String)> =
            self.sonic_all().into_iter().filter(|(p, _)| p != seed).map(|(p, f)| (crate::sonic::distance(&s, &f), p)).collect();
        all.sort_by(|a, b| a.0.total_cmp(&b.0));
        std::iter::once(seed.to_string()).chain(all.into_iter().take(n).map(|x| x.1)).collect()
    }

    /// Sonic Adventure: `steps` songs from `from` to `to`, each one a little more like `to` and less like `from`.
    pub fn sonic_adventure(&self, from: &str, to: &str, steps: usize) -> Vec<String> {
        let (Some(a), Some(b)) = (self.sonic_of(from), self.sonic_of(to)) else { return Vec::new() };
        let mut pool: Vec<(String, crate::sonic::Features)> = self.sonic_all().into_iter().filter(|(p, _)| p != from && p != to).collect();
        let mut out = vec![from.to_string()];
        for i in 1..steps.saturating_sub(1) {
            let t = i as f32 / (steps - 1) as f32;
            // squared: the lowest is then the song that far along the way (unsquared, half-way was a tie for all between)
            let cost = |f: &crate::sonic::Features| (1.0 - t) * crate::sonic::distance(&a, f).powi(2) + t * crate::sonic::distance(&b, f).powi(2);
            let Some(best) = (0..pool.len()).min_by(|&x, &y| cost(&pool[x].1).total_cmp(&cost(&pool[y].1))) else { break };
            out.push(pool.swap_remove(best).0);
        }
        out.push(to.to_string());
        out
    }

    /// One song from each album folder that has no hand-picked cover: (folder, artist, album, song path).
    pub fn album_folders_without_override(&self) -> Vec<(String, String, String, String)> {
        let sql = format!(
            "SELECT t.folder, {WHO}, t.album, MIN(t.path) FROM tracks t WHERE t.album != '' AND {WHO} != ''
             AND t.folder NOT IN (SELECT folder FROM art_override) GROUP BY t.folder ORDER BY t.folder"
        );
        let Ok(mut q) = self.db.prepare(&sql) else { return Vec::new() };
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    /// Covers picked by hand, for [`crate::decode::ART_OVERRIDES`].
    pub fn art_overrides(&self) -> Vec<(PathBuf, PathBuf)> {
        let Ok(mut q) = self.db.prepare("SELECT folder, image FROM art_override") else { return Vec::new() };
        q.query_map([], |r| Ok((PathBuf::from(r.get::<_, String>(0)?), PathBuf::from(r.get::<_, String>(1)?))))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    /// Uses `image` as the cover for every song in `folder`; `None` goes back to the songs' own covers.
    pub fn set_art_override(&self, folder: &Path, image: Option<&Path>) -> Result<(), String> {
        let e = |e: rusqlite::Error| e.to_string();
        let f = folder.to_string_lossy();
        let mut map = crate::decode::ART_OVERRIDES.lock().unwrap();
        if let Some(old) = map.remove(folder) {
            let _ = std::fs::remove_file(old); // the app's own copy
        }
        match image {
            Some(img) => {
                self.db.execute("INSERT OR REPLACE INTO art_override(folder, image) VALUES(?1, ?2)", [f.as_ref(), &img.to_string_lossy()]).map_err(e)?;
                map.insert(folder.to_path_buf(), img.to_path_buf());
            }
            None => _ = self.db.execute("DELETE FROM art_override WHERE folder = ?1", [f.as_ref()]).map_err(e)?,
        }
        Ok(())
    }

    /// Songs the loudness scan hasn't looked at yet.
    pub fn loudness_todo(&self) -> Vec<String> {
        let Ok(mut q) = self.db.prepare("SELECT path FROM tracks WHERE path NOT IN (SELECT path FROM loudness_checked) ORDER BY path") else {
            return Vec::new();
        };
        q.query_map([], |r| r.get(0)).map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    /// Records the loudness scan's result for a song: its gain, or `None` (tagged already, or unreadable).
    pub fn save_scanned_gain(&self, path: &str, db: Option<f32>) -> Result<(), String> {
        let e = |e: rusqlite::Error| e.to_string();
        self.db.execute("INSERT OR IGNORE INTO loudness_checked(path) VALUES(?1)", [path]).map_err(e)?;
        if let Some(db) = db {
            self.ensure_stats(path)?;
            self.db.execute("UPDATE stats SET scanned_db = ?2 WHERE path = ?1", params![path, db as f64]).map_err(e)?;
            crate::decode::GAIN_NOTES.lock().unwrap().entry(PathBuf::from(path)).or_default().scanned_db = Some(db);
        }
        Ok(())
    }

    /// Sets "volume for this song" in dB (0 = as is), and updates the in-memory notes the player reads.
    pub fn set_user_gain(&self, path: &str, db: f32) -> Result<(), String> {
        let db = db.clamp(-12.0, 12.0);
        self.ensure_stats(path)?;
        self.db.execute("UPDATE stats SET user_db = ?2 WHERE path = ?1", params![path, db as f64]).map_err(|e| e.to_string())?;
        crate::decode::GAIN_NOTES.lock().unwrap().entry(PathBuf::from(path)).or_default().user_db = db;
        Ok(())
    }

    /// Sets "speed for this song" (0 = the player's speed), and updates the in-memory notes the player reads.
    pub fn set_song_speed(&self, path: &str, speed: f32) -> Result<(), String> {
        let speed = if speed > 0.0 { speed.clamp(0.5, 2.0) } else { 0.0 };
        self.ensure_stats(path)?;
        self.db.execute("UPDATE stats SET speed = ?2 WHERE path = ?1", params![path, speed as f64]).map_err(|e| e.to_string())?;
        crate::decode::GAIN_NOTES.lock().unwrap().entry(PathBuf::from(path)).or_default().speed = speed;
        Ok(())
    }

    /// Queues a like (love) or dislike (unlove) for Last.fm, if those are switched on.
    pub fn queue_love(&self, path: &str, on: bool) -> Result<(), String> {
        let want = if on { "lastfm_love" } else { "lastfm_unlove" };
        if self.get_setting(want).as_deref() != Some("1") {
            return Ok(());
        }
        self.db
            .execute(
                &format!(
                    "INSERT INTO lastfm_outbox(kind, artist, title, album, at, dur)
                     SELECT ?2, {WHO}, t.title, t.album, 0, 0 FROM tracks t WHERE t.path = ?1 AND t.title != '' AND {WHO} != ''"
                ),
                params![path, if on { "love" } else { "unlove" }],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// What's waiting to go to Last.fm, oldest first.
    pub fn lastfm_outbox(&self, limit: usize) -> Vec<crate::lastfm::Pending> {
        self.outbox("lastfm_outbox", limit)
    }

    /// What's waiting to go to ListenBrainz, oldest first.
    pub fn lb_outbox(&self, limit: usize) -> Vec<crate::lastfm::Pending> {
        self.outbox("lb_outbox", limit)
    }

    fn outbox(&self, table: &str, limit: usize) -> Vec<crate::lastfm::Pending> {
        let Ok(mut q) = self.db.prepare(&format!("SELECT id, kind, artist, title, album, at, dur FROM {table} ORDER BY id LIMIT ?1")) else {
            return Vec::new();
        };
        q.query_map([limit as i64], |r| {
            Ok(crate::lastfm::Pending { id: r.get(0)?, kind: r.get(1)?, artist: r.get(2)?, title: r.get(3)?, album: r.get(4)?, at: r.get(5)?, dur_s: r.get(6)? })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// Takes sent items out of the outbox.
    pub fn lastfm_sent(&self, ids: &[i64]) -> Result<(), String> {
        self.sent("lastfm_outbox", ids)
    }

    /// Takes sent items out of the ListenBrainz outbox.
    pub fn lb_sent(&self, ids: &[i64]) -> Result<(), String> {
        self.sent("lb_outbox", ids)
    }

    fn sent(&self, table: &str, ids: &[i64]) -> Result<(), String> {
        for id in ids {
            self.db.execute(&format!("DELETE FROM {table} WHERE id = ?1"), [id]).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// The EQ preset picked for this song, else its folder, else the output in use: `(key, preset name)`, from the
    /// "eq_for" setting (one `song:<path>`, `folder:<dir>` or `device:<kind>`, a tab, and the preset's name per line).
    pub fn eq_for(&self, path: &str) -> Option<(String, String)> {
        let map = self.get_setting("eq_for").unwrap_or_default();
        let folder = Path::new(path).parent().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        let find = |key: &str| map.lines().find_map(|l| l.split_once('\t').filter(|(k, _)| *k == key).map(|(_, v)| (key.to_string(), v.to_string())));
        let device = OUTPUT.lock().unwrap().clone();
        find(&format!("song:{path}"))
            .or_else(|| find(&format!("folder:{folder}")))
            .or_else(|| (!device.is_empty()).then(|| find(&format!("device:{device}"))).flatten())
    }

    /// Picks (or with `None` clears) the EQ preset for a key ("song:<path>" or "folder:<dir>").
    pub fn set_eq_for(&self, key: &str, preset: Option<&str>) -> Result<(), String> {
        let map = self.get_setting("eq_for").unwrap_or_default();
        let mut lines: Vec<&str> = map.lines().filter(|l| l.split_once('\t').is_none_or(|(k, _)| k != key)).collect();
        let new = preset.map(|p| format!("{key}\t{p}"));
        lines.extend(new.as_deref());
        self.set_setting("eq_for", &lines.join("\n"))
    }

    /// The EQ for a song: its (or its folder's) preset's bands on top of your own EQ, or your own EQ.
    pub fn eq_settings_for(&self, path: &str) -> crate::dsp::EqSettings {
        let mine = crate::dsp::EqSettings::parse(&self.get_setting("eq").unwrap_or_default());
        let gains = self.eq_for(path).and_then(|(_, name)| {
            let user = crate::dsp::parse_presets(&self.get_setting("eq_presets").unwrap_or_default());
            user.into_iter().find(|p| p.0 == name).map(|p| p.1).or_else(|| crate::dsp::PRESETS.iter().find(|p| p.0 == name).map(|p| p.1))
        });
        match gains {
            Some(gains) => crate::dsp::EqSettings { on: true, gains, ..mine },
            None => mine,
        }
    }

    /// Saved smart playlists, by name (setting "smart_lists": a name, a tab and the rules per line).
    pub fn smart_lists(&self) -> Vec<(String, SmartRules)> {
        let raw = self.get_setting("smart_lists").unwrap_or_default();
        raw.lines().filter_map(|l| l.split_once('\t')).map(|(n, r)| (n.to_string(), SmartRules::parse(r))).collect()
    }

    /// Saves (or with `None` deletes) a smart playlist.
    pub fn set_smart_list(&self, name: &str, rules: Option<&SmartRules>) -> Result<(), String> {
        let name = name.replace(['\t', '\n'], " ");
        let mut lists: Vec<String> =
            self.smart_lists().into_iter().filter(|l| l.0 != name).map(|(n, r)| format!("{n}\t{}", r.to_setting())).collect();
        if let Some(r) = rules {
            lists.push(format!("{name}\t{}", r.to_setting()));
        }
        self.set_setting("smart_lists", &lists.join("\n"))
    }

    /// Every song with stars: path and stars.
    pub fn rated_songs(&self) -> Vec<(String, u8)> {
        let Ok(mut q) = self.db.prepare("SELECT s.path, s.stars FROM stats s JOIN tracks t ON t.path = s.path WHERE s.stars > 0") else {
            return Vec::new();
        };
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    /// The song's 1–5 star rating, 0 = unrated.
    pub fn stars(&self, path: &str) -> u8 {
        self.db.query_row("SELECT stars FROM stats WHERE path = ?1", [path], |r| r.get(0)).unwrap_or(0)
    }

    /// Sets 0–5 stars. 4 or 5 also 👍 an unliked song, so it joins Liked and plays more often.
    pub fn set_stars(&self, path: &str, n: u8) -> Result<(), String> {
        self.ensure_stats(path)?;
        self.db.execute("UPDATE stats SET stars = ?2 WHERE path = ?1", params![path, n.min(5)]).map_err(|e| e.to_string())?;
        if n >= 4 && self.track_stats(path)?.likes == 0 {
            self.rate(path, 1)?;
        }
        Ok(())
    }

    /// Stars found in tags, once per song and only if it has no 👍/👎 here yet: 4–5 ★ is 👍, 1 ★ is 👎.
    fn import_tag_ratings(&self, rated: &[(String, u8)]) -> Result<(), String> {
        for (path, stars) in rated {
            let fresh = self.db.execute("INSERT OR IGNORE INTO rating_imported(path) VALUES(?1)", [path]).map_err(|e| e.to_string())? > 0;
            let unrated = self
                .db
                .query_row("SELECT likes = 0 AND dislikes = 0 FROM stats WHERE path = ?1", [path], |r| r.get::<_, bool>(0))
                .unwrap_or(true);
            if fresh && self.stars(path) == 0 {
                self.ensure_stats(path)?;
                self.db.execute("UPDATE stats SET stars = ?2 WHERE path = ?1", params![path, stars]).map_err(|e| e.to_string())?;
            }
            if fresh && unrated {
                match stars {
                    4.. => _ = self.rate(path, 1)?,
                    1 => _ = self.rate(path, -1)?,
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Saves (or overwrites) a named queue with its place: the song index and position in it.
    pub fn save_queue(&self, name: &str, paths: &[PathBuf], idx: usize, pos_ms: u64) -> Result<(), String> {
        let joined = paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("\n");
        self.db
            .execute(
                "INSERT OR REPLACE INTO saved_queues(name, paths, idx, pos_ms, at) VALUES(?1, ?2, ?3, ?4, ?5)",
                params![name.trim(), joined, idx as i64, pos_ms as i64, now_unix()],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Saved queues, most recently saved first: name and song count.
    pub fn saved_queues(&self) -> Vec<(String, usize)> {
        let Ok(mut q) = self.db.prepare("SELECT name, paths FROM saved_queues ORDER BY at DESC, name") else { return Vec::new() };
        q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?.lines().count())))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    /// A saved queue's songs, index and position.
    pub fn load_queue(&self, name: &str) -> Option<(Vec<PathBuf>, usize, u64)> {
        self.db
            .query_row("SELECT paths, idx, pos_ms FROM saved_queues WHERE name = ?1", [name], |r| {
                Ok((r.get::<_, String>(0)?.lines().map(PathBuf::from).collect(), r.get::<_, i64>(1)? as usize, r.get::<_, i64>(2)? as u64))
            })
            .ok()
    }

    pub fn delete_saved_queue(&self, name: &str) -> Result<(), String> {
        self.db.execute("DELETE FROM saved_queues WHERE name = ?1", [name]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Lyrics the user typed or corrected for a song, which win over its .lrc and tags.
    pub fn edited_lyrics(&self, path: &str) -> Option<String> {
        self.db.query_row("SELECT text FROM lyrics_edit WHERE path = ?1", [path], |r| r.get(0)).ok()
    }

    /// Saves edited lyrics (empty text removes the edit). Also writes them to `song.lrc` so other apps see them,
    /// when Android lets us create that file; true if the .lrc was written.
    pub fn save_lyrics(&self, path: &str, text: &str) -> Result<bool, String> {
        let e = |e: rusqlite::Error| e.to_string();
        if text.trim().is_empty() {
            self.db.execute("DELETE FROM lyrics_edit WHERE path = ?1", [path]).map_err(e)?;
            return Ok(false);
        }
        self.db.execute("INSERT OR REPLACE INTO lyrics_edit(path, text) VALUES(?1, ?2)", [path, text]).map_err(e)?;
        self.db.execute("UPDATE tracks SET lyrics = ?2 WHERE path = ?1", [path, text]).map_err(e)?;
        Ok(crate::lyrics::beside(Path::new(path), "lrc").is_some_and(|p| std::fs::write(p, text).is_ok()))
    }

    /// Fills the temp table `hits(path, n)`: how often each track was played (our log plus Last.fm scrobbles matched by
    /// title and artist) at times where `cond` holds; `cond` sees the play as `x` (`x.path`, `x.at`).
    fn fill_hits(&self, cond: &str) -> Result<(), String> {
        let sql = format!(
            "CREATE TEMP TABLE IF NOT EXISTS hits(path TEXT PRIMARY KEY, n INTEGER NOT NULL);
             DELETE FROM hits;
             INSERT INTO hits SELECT path, COUNT(*) FROM (
                SELECT path, at FROM plays_log
                UNION ALL
                SELECT t.path, s.at FROM scrobbles s JOIN tracks t
                  ON lower(trim(t.title)) = lower(trim(s.track)) AND lower(trim(t.artist)) = lower(trim(s.artist))
             ) x WHERE {cond} GROUP BY path;"
        );
        self.db.execute_batch(&sql).map_err(|e| e.to_string())
    }

    /// What playing an item means: a track plays its node's list from that track; `shuffle` shuffles everything;
    /// a browsable node (Android Auto's play button on an album) plays it from the top.
    pub fn play(&self, id: &str) -> Result<Option<Play>, String> {
        self.play_at(id, now_unix())
    }

    pub fn play_at(&self, id: &str, now: i64) -> Result<Option<Play>, String> {
        if let Some(q) = id.strip_prefix("voice").and_then(|r| r.strip_prefix(SEP)) {
            return self.voice_play(&crate::voice::Query::parse(q), now);
        }
        if id == "shuffle_albums" {
            return self.shuffle_albums(now);
        }
        if let Some(bm) = id.strip_prefix("bm").and_then(|r| r.strip_prefix(SEP)) {
            // the bookmarked song in its folder; the caller seeks to the spot
            let Some((path, _)) = bm.parse().ok().and_then(|i| self.bookmark(i)) else { return Ok(None) };
            let folder = Path::new(&path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            return self.play_at(&format!("folder{SEP}{folder}{TRACK}{path}"), now).map(|p| p.or_else(|| Some(Play { paths: vec![path.into()], index: 0, shuffle: false, album: false })));
        }
        // a list's Shuffle item (Android Auto): that list's songs, shuffled
        if let Some(node) = id.strip_prefix("shuffle").and_then(|r| r.strip_prefix(SEP)) {
            return Ok(self.play_at(node, now)?.map(|p| Play { shuffle: true, index: 0, ..p }));
        }
        if let Some(seed) = id.strip_prefix("mix").and_then(|r| r.strip_prefix(SEP)) {
            return self.instant_mix(seed, now);
        }
        // the endless queue: an instant mix to follow `seed`, without playing `seed` again
        if let Some(seed) = id.strip_prefix("mixnext").and_then(|r| r.strip_prefix(SEP)) {
            let mix = self.instant_mix(seed, now)?.map(|mut p| {
                p.paths.retain(|x| x.as_os_str() != seed);
                p.index = 0;
                p
            });
            return Ok(mix.filter(|p| !p.paths.is_empty()));
        }
        let (node, path) = id.split_once(TRACK).unwrap_or((id, ""));
        let mut paths: Vec<PathBuf> = self.tracks_at(node, now)?.into_iter().map(|t| PathBuf::from(t.0)).collect();
        if paths.is_empty() && node == "shuffle" {
            // Fallback: if every track is currently on temporary cooldown, still play from `"all"` rather than failing silently.
            paths = self.tracks_at("all", now)?.into_iter().map(|t| PathBuf::from(t.0)).collect();
        }
        if paths.is_empty() {
            return Ok(None);
        }
        let index = paths.iter().position(|p| p.as_os_str() == path).unwrap_or(0);
        Ok(Some(Play { paths, index, shuffle: node == "shuffle", album: node.starts_with("album") }))
    }

    /// Instant Mix: the seed song, then a shuffle of rotation songs by the same artist or in the same genre (topped
    /// up with songs from within 5 years if that's under 25), at most 100.
    fn instant_mix(&self, seed: &str, now: i64) -> Result<Option<Play>, String> {
        let tags: HashMap<String, (String, String, i64)> = {
            let mut q = self.db.prepare(&format!("SELECT t.path, {WHO}, t.genre, t.year FROM tracks t")).map_err(|e| e.to_string())?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))).map_err(|e| e.to_string())?;
            rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
        };
        let Some((who, genre, year)) = tags.get(seed).cloned() else { return Ok(None) };
        let pool: Vec<String> = self.tracks_at("shuffle", now)?.into_iter().map(|t| t.0).filter(|p| p != seed).collect();
        let close = |p: &String| tags.get(p).is_some_and(|(w, g, _)| (!who.is_empty() && *w == who) || (!genre.is_empty() && g.eq_ignore_ascii_case(&genre)));
        let mut mix: Vec<String> = pool.iter().filter(|p| close(p)).cloned().collect();
        if mix.len() < 25 && year > 0 {
            mix.extend(pool.iter().filter(|p| !close(p) && tags.get(*p).is_some_and(|t| t.2 > 0 && (t.2 - year).abs() <= 5)).cloned());
        }
        crate::shuffle(&mut mix);
        mix.truncate(99);
        let paths: Vec<PathBuf> = std::iter::once(seed.to_string()).chain(mix).map(PathBuf::from).collect();
        Ok(Some(Play { paths, index: 0, shuffle: false, album: false }))
    }

    /// The `n` songs of a long list that fit best with what is playing and what played lately, best first; in the
    /// holiday window holiday and other songs take turns (half and half while both last). Other items stay in front. Android Auto takes a list in one binder
    /// message (about 1 MB, a few thousand songs).
    pub fn car_picks(&self, items: Vec<Item>, current_path: &str, n: usize, now: i64) -> Result<Vec<Item>, String> {
        let (mut songs, mut out): (Vec<Item>, Vec<Item>) = items.into_iter().partition(|i| i.id.contains(TRACK));
        if songs.len() <= n {
            out.extend(songs);
            return Ok(out);
        }
        let tags: HashMap<String, (String, String, bool)> = {
            let mut q = self
                .db
                .prepare(&format!(
                    "SELECT t.path, {WHO}, lower(t.genre), CASE WHEN COALESCE(s.holiday_override, 0) = 1 THEN 1
                         WHEN COALESCE(s.holiday_override, 0) = -1 THEN 0 ELSE t.auto_holiday END
                     FROM tracks t LEFT JOIN stats s ON s.path = t.path"
                ))
                .map_err(|e| e.to_string())?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? == 1)))).map_err(|e| e.to_string())?;
            rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
        };
        let season = is_holiday_window(now);
        let liked: HashSet<String> = {
            let mut q = self.db.prepare("SELECT path FROM stats WHERE likes > 0").map_err(|e| e.to_string())?;
            let rows = q.query_map([], |r| r.get(0)).map_err(|e| e.to_string())?;
            rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
        };
        let recent: Vec<String> = {
            let mut q = self.db.prepare("SELECT path FROM plays_log ORDER BY at DESC LIMIT 50").map_err(|e| e.to_string())?;
            let rows = q.query_map([], |r| r.get(0)).map_err(|e| e.to_string())?;
            rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
        };
        let (cur_who, cur_genre, _) = tags.get(current_path).cloned().unwrap_or_default();
        let recent_who: HashSet<&str> = recent.iter().filter_map(|p| tags.get(p)).map(|t| t.0.as_str()).filter(|w| !w.is_empty()).collect();
        let recent_genre: HashSet<&str> = recent.iter().filter_map(|p| tags.get(p)).map(|t| t.1.as_str()).filter(|g| !g.is_empty()).collect();
        let score = |i: &Item| {
            let path = i.id.split_once(TRACK).map_or("", |x| x.1);
            let (who, genre) = tags.get(path).map(|t| (t.0.as_str(), t.1.as_str())).unwrap_or_default();
            let hit = |a: &str, b: &str| !a.is_empty() && a == b;
            4 * u32::from(hit(who, &cur_who)) + 2 * u32::from(hit(genre, &cur_genre))
                + u32::from(recent_who.contains(who)) + u32::from(recent_genre.contains(genre)) + u32::from(liked.contains(path))
        };
        // a stable sort: equal scores keep the list's own order
        songs.sort_by_cached_key(|i| std::cmp::Reverse(score(i)));
        if season {
            let is_hol = |i: &Item| i.id.split_once(TRACK).and_then(|x| tags.get(x.1)).is_some_and(|t| t.2);
            let (hol, other): (Vec<Item>, Vec<Item>) = songs.into_iter().partition(is_hol);
            let (mut hol, mut other) = (hol.into_iter(), other.into_iter());
            songs = Vec::with_capacity(n);
            while songs.len() < n {
                let (a, b) = (hol.next(), other.next());
                if a.is_none() && b.is_none() {
                    break;
                }
                songs.extend(a.into_iter().chain(b));
            }
        }
        songs.truncate(n);
        out.extend(songs);
        Ok(out)
    }

    /// Album shuffle: the rotation's albums in random order, each one's songs in album order.
    fn shuffle_albums(&self, now: i64) -> Result<Option<Play>, String> {
        let album_of: HashMap<String, (String, String)> = {
            let mut q = self.db.prepare(&format!("SELECT t.path, t.album, {WHO} FROM tracks t")).map_err(|e| e.to_string())?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))).map_err(|e| e.to_string())?;
            rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
        };
        // tracks_at("shuffle") comes sorted by artist, album, disc, track, so each album is one run
        let mut albums: Vec<Vec<PathBuf>> = Vec::new();
        let mut last = None;
        for (p, _, _) in self.tracks_at("shuffle", now)? {
            let key = album_of.get(&p).cloned();
            if key.is_none() || key != last {
                albums.push(Vec::new());
            }
            albums.last_mut().unwrap().push(PathBuf::from(p));
            last = key;
        }
        crate::shuffle(&mut albums);
        let paths: Vec<PathBuf> = albums.into_iter().flatten().collect();
        Ok((!paths.is_empty()).then_some(Play { paths, index: 0, shuffle: false, album: true }))
    }

    /// A voice request: an asked-for song plays first and the shuffled rotation follows it; an album plays in order;
    /// an artist or genre shuffles. Cooldowns don't hide what was asked for by name. `None` when nothing matches.
    fn voice_play(&self, q: &crate::voice::Query, now: i64) -> Result<Option<Play>, String> {
        use crate::voice::{Pick, Row, pick};
        if q.is_empty() {
            return self.play_at("shuffle", now);
        }
        let mut paths = Vec::new();
        let mut rows = Vec::new();
        let sql = format!(
            "SELECT t.path, t.title, t.artist, t.album, t.album_artist, t.genre FROM tracks t ORDER BY {WHO} COLLATE NOCASE, t.album COLLATE NOCASE, t.disc, t.track, t.path"
        );
        let mut st = self.db.prepare(&sql).map_err(|e| e.to_string())?;
        let mut it = st.query([]).map_err(|e| e.to_string())?;
        while let Some(r) = it.next().map_err(|e| e.to_string())? {
            paths.push(PathBuf::from(r.get::<_, String>(0).map_err(|e| e.to_string())?));
            let g = |i| r.get::<_, String>(i).map_err(|e| e.to_string());
            rows.push(Row { title: g(1)?, artist: g(2)?, album: g(3)?, album_artist: g(4)?, genre: g(5)? });
        }
        let lists: Vec<(String, String)> = {
            let mut st = self.db.prepare("SELECT path, name FROM playlists ORDER BY name").map_err(|e| e.to_string())?;
            let it = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())?;
            it.collect::<Result<_, _>>().map_err(|e| e.to_string())?
        };
        let names: Vec<String> = lists.iter().map(|l| l.1.clone()).collect();
        Ok(match pick(&rows, &names, q) {
            // "play something upbeat": nothing is called that, so it's a mood, from the songs' measured sound
            Pick::Nothing => crate::voice::mood_of(&q.text).and_then(|m| {
                let measured = self.sonic_all();
                let mut paths: Vec<PathBuf> = if measured.is_empty() {
                    // songs not measured yet (Library & Tools): go by genre
                    rows.iter().zip(&paths).filter(|(r, _)| crate::voice::mood_genre(&r.genre, m)).map(|(_, p)| p.clone()).collect()
                } else {
                    crate::voice::mood_pick(&measured, m).into_iter().map(PathBuf::from).collect()
                };
                crate::shuffle(&mut paths);
                paths.truncate(100);
                (!paths.is_empty()).then_some(Play { paths, index: 0, shuffle: false, album: false })
            }),
            Pick::Playlist(j) => return self.play_at(&format!("playlist{SEP}{}", lists[j].0), now),
            Pick::Tracks { rows, shuffle, album } => {
                Some(Play { paths: rows.into_iter().map(|i| paths[i].clone()).collect(), index: 0, shuffle, album })
            }
            Pick::Song(i) => {
                let song = paths[i].clone();
                let mut rest: Vec<PathBuf> =
                    self.tracks_at("shuffle", now)?.into_iter().map(|t| PathBuf::from(t.0)).filter(|p| *p != song).collect();
                crate::shuffle(&mut rest);
                rest.insert(0, song);
                Some(Play { paths: rest, index: 0, shuffle: false, album: false })
            }
        })
    }

    pub fn count(&self) -> Result<i64, String> {
        self.db.query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get(0)).map_err(|e| e.to_string())
    }

    /// Lowercased file name → library paths: how a PC playlist's entries find their songs here.
    fn by_filename(&self) -> Result<crate::playlist::ByName, String> {
        let mut q = self.db.prepare("SELECT path FROM tracks").map_err(|e| e.to_string())?;
        let rows = q.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
        let mut by_fname = crate::playlist::ByName::new();
        for p in rows.flatten() {
            if let Some(fname) = Path::new(&p).file_name().and_then(|n| n.to_str()) {
                by_fname.entry(fname.to_ascii_lowercase()).or_default().push(p.clone());
            }
        }
        Ok(by_fname)
    }

    fn resolve_playlist_tracks(&self, playlist_path: &Path) -> Result<Vec<(String, String, String)>, String> {
        let mut by_fname = crate::playlist::ByName::new();
        let mut by_path: HashMap<String, (String, String)> = HashMap::new();
        {
            let mut q = self.db.prepare("SELECT path, title, artist FROM tracks").map_err(|e| e.to_string())?;
            let rows = q
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
                .map_err(|e| e.to_string())?;
            for row in rows.flatten() {
                if let Some(fname) = Path::new(&row.0).file_name().and_then(|n| n.to_str()) {
                    by_fname.entry(fname.to_ascii_lowercase()).or_default().push(row.0.clone());
                }
                by_path.insert(row.0, (row.1, row.2));
            }
        }
        let resolved = crate::playlist::parse_playlist(playlist_path, &by_fname)?;
        let mut out = Vec::with_capacity(resolved.len());
        for p in resolved {
            let ps = p.to_string_lossy().into_owned();
            if let Some((t, a)) = by_path.get(&ps) {
                out.push((ps, t.clone(), a.clone()));
            } else {
                let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| ps.clone());
                out.push((ps, stem, String::new()));
            }
        }
        Ok(out)
    }

    /// Summary counts `(total_tracks, liked_keepers, in_season_tracks, cooling_down, review_count)`.
    /// Listening totals from the play log (kept since this version): plays and hours over the last 30 days and all
    /// time, and the month's top artists.
    pub fn listening_stats(&self, now: i64) -> ListeningStats {
        let since = now - 30 * 86_400;
        let q = |from: i64| -> (i64, f64) {
            self.db
                .query_row("SELECT COUNT(*), COALESCE(SUM(ms), 0) FROM plays_log WHERE at >= ?1", [from], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as f64 / 3.6e6)))
                .unwrap_or((0, 0.0))
        };
        let ((plays_month, hours_month), (plays_all, hours_all)) = (q(since), q(0));
        let top_artists = self
            .db
            .prepare(&format!(
                "SELECT {WHO} AS w, COUNT(*) AS n FROM plays_log p JOIN tracks t ON t.path = p.path
                 WHERE p.at >= ?1 AND w != '' GROUP BY w ORDER BY n DESC, w COLLATE NOCASE LIMIT 5"
            ))
            .and_then(|mut st| st.query_map([since], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .unwrap_or_default();
        ListeningStats { plays_month, hours_month, plays_all, hours_all, top_artists }
    }

    /// Every listen as (at, ms, title, artist, album, genre): this app's plays, plus imported Last.fm scrobbles that
    /// aren't the same listen (same title within 10 minutes of a local play).
    const LISTENS: &'static str = "WITH listens AS (
            SELECT p.at, p.ms, t.title, COALESCE(NULLIF(t.album_artist, ''), t.artist) AS artist, t.album, t.genre
            FROM plays_log p JOIN tracks t ON t.path = p.path
            UNION ALL
            SELECT s.at, s.ms, s.track, s.artist, s.album, s.genre FROM scrobbles s
            -- Last.fm has some scrobbles stamped 1970: no real time, so no year
            WHERE s.at >= 946684800 AND NOT EXISTS (SELECT 1 FROM plays_log p JOIN tracks t ON t.path = p.path
                              WHERE p.at BETWEEN s.at - 600 AND s.at + 600 AND lower(t.title) = lower(s.track)))";

    /// The years with listens, newest first, and the recap of `year` (the newest if it has none). None: no listens yet.
    pub fn recap(&self, year: Option<i32>) -> Option<(Vec<i32>, YearRecap)> {
        // every listen once, with its local time worked out: the questions below would each go through them all again
        let made = self.db.execute_batch(&format!(
            "DROP TABLE IF EXISTS temp.listened;
             CREATE TEMP TABLE listened AS {} SELECT *, CAST(strftime('%Y', local) AS INTEGER) y FROM
                (SELECT *, datetime(at, 'unixepoch', 'localtime') local FROM listens);
             CREATE INDEX temp.listened_y ON listened(y);",
            Self::LISTENS
        ));
        let years: Vec<i32> = made
            .and_then(|()| self.db.prepare("SELECT DISTINCT y FROM listened ORDER BY y DESC")?.query_map([], |r| r.get(0))?.collect())
            .unwrap_or_default();
        let y = year.filter(|y| years.contains(y)).or(years.first().copied());
        let out = y.map(|y| (years, self.year_recap(y)));
        let _ = self.db.execute_batch("DROP TABLE IF EXISTS temp.listened");
        out
    }

    /// Of the listens in the table `recap` makes.
    fn year_recap(&self, year: i32) -> YearRecap {
        let rows = |sql: String, y: i32| -> Vec<(String, i64)> {
            self.db
                .prepare(&sql)
                .and_then(|mut q| q.query_map([y], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?.collect())
                .unwrap_or_default()
        };
        let top = |key: &str, y: i32, n: usize| {
            rows(format!("SELECT {key} AS k, COUNT(*) AS c FROM listened WHERE y = ?1 AND k != '' GROUP BY k COLLATE NOCASE ORDER BY c DESC, k COLLATE NOCASE LIMIT {n}"), y)
        };
        let totals = |y: i32| -> (i64, f64) {
            self.db
                .query_row("SELECT COUNT(*), COALESCE(SUM(ms), 0) FROM listened WHERE y = ?1", [y], |r| {
                    Ok((r.get(0)?, r.get::<_, i64>(1)? as f64 / 3.6e6))
                })
                .unwrap_or((0, 0.0))
        };
        let (y, prev) = (year, year - 1);
        let (plays, hours) = totals(y);
        // counts per local month / hour / weekday
        let spread = |fmt: &str| -> Vec<(usize, i64)> {
            rows(format!("SELECT strftime('{fmt}', local) k, COUNT(*) FROM listened WHERE y = ?1 GROUP BY k"), y)
                .into_iter()
                .filter_map(|(k, n)| Some((k.parse().ok()?, n)))
                .collect()
        };
        let (mut months, mut hours_of_day, mut weekdays) = ([0i64; 12], [0i64; 24], [0i64; 7]);
        for (m, n) in spread("%m") {
            if let Some(v) = months.get_mut(m.wrapping_sub(1)) {
                *v = n;
            }
        }
        for (h, n) in spread("%H") {
            if let Some(v) = hours_of_day.get_mut(h) {
                *v = n;
            }
        }
        for (d, n) in spread("%w") {
            if let Some(v) = weekdays.get_mut(d) {
                *v = n;
            }
        }
        // days listened and the longest run of consecutive days
        let day_nums: Vec<i64> = self
            .db
            .prepare("SELECT DISTINCT CAST(julianday(date(local)) AS INTEGER) d FROM listened WHERE y = ?1 ORDER BY d")
            .and_then(|mut q| q.query_map([y], |r| r.get(0))?.collect())
            .unwrap_or_default();
        let (mut streak, mut run) = (0i64, 0i64);
        for (i, d) in day_nums.iter().enumerate() {
            run = if i > 0 && day_nums[i - 1] + 1 == *d { run + 1 } else { 1 };
            streak = streak.max(run);
        }
        let artists = top("artist", y, 5);
        let last_ranks: Vec<String> = top("artist", prev, 50).into_iter().map(|a| a.0.to_lowercase()).collect();
        let artists_last_rank = artists.iter().map(|(a, _)| last_ranks.iter().position(|b| *b == a.to_lowercase()).map(|i| i + 1)).collect();
        // artists whose first listen ever is in this year
        let new_sql =
            "WITH firsts AS (SELECT lower(artist) a, MIN(at) f FROM listened WHERE artist != '' GROUP BY lower(artist))
             SELECT MIN(artist), COUNT(*) c FROM listened JOIN firsts ON firsts.a = lower(listened.artist)
             WHERE strftime('%Y', firsts.f, 'unixepoch', 'localtime') = CAST(?1 AS TEXT) AND y = ?1 GROUP BY firsts.a ORDER BY c DESC, MIN(artist) COLLATE NOCASE";
        let new_all = rows(new_sql.into(), y);
        let first_song = self
            .db
            .query_row(
                "SELECT title || CASE WHEN artist != '' THEN ' — ' || artist ELSE '' END FROM listened WHERE y = ?1 ORDER BY at LIMIT 1",
                [y],
                |r| r.get(0),
            )
            .ok();
        YearRecap {
            year,
            plays,
            hours,
            days: day_nums.len() as i64,
            streak,
            songs: top("title || CASE WHEN artist != '' THEN ' — ' || artist ELSE '' END", y, 5),
            artists,
            artists_last_rank,
            albums: top("album", y, 5),
            genres: top("genre", y, 5),
            new_artists: new_all.len() as i64,
            top_new_artists: new_all.into_iter().take(5).collect(),
            months,
            hours_of_day,
            weekdays,
            first_song,
            last_year: totals(prev),
        }
    }

    pub fn summary_counts(&self) -> (i64, i64, i64, i64, i64) {
        let now = now_unix();
        let total = self.count().unwrap_or(0);
        let keepers = self.db.query_row("SELECT COUNT(*) FROM stats WHERE likes > 0 AND review = 0", [], |r| r.get(0)).unwrap_or(0);
        let seasonal = self
            .db
            .query_row(
                "SELECT COUNT(*) FROM tracks t LEFT JOIN stats s ON s.path = t.path
                 WHERE CASE WHEN COALESCE(s.holiday_override,0)=1 THEN 1 WHEN COALESCE(s.holiday_override,0)=-1 THEN 0 ELSE t.auto_holiday END = 1",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let cooling = self
            .db
            .query_row("SELECT COUNT(*) FROM stats WHERE cooldown_until > ?1 AND review = 0", [now], |r| r.get(0))
            .unwrap_or(0);
        let review = self.db.query_row("SELECT COUNT(*) FROM stats WHERE review != 0", [], |r| r.get(0)).unwrap_or(0);
        (total, keepers, seasonal, cooling, review)
    }
}

/// SQL for sorting `col` as if it had no leading "The " ("The Beatles" files under B).
/// The names in a multi-value tag: "A; B", "A / B", "A feat. B", ID3's NUL-separated values. Genres also split
/// on "/" and "," ("Rock/Pop"). Always at least one name, possibly "".
pub fn split_names(v: &str, genre: bool) -> Vec<String> {
    let mut s = v.replace('\0', ";");
    for sep in [" feat. ", " feat ", " ft. ", " featuring ", " Feat. ", " Feat ", " Ft. ", " Featuring ", " FEAT. ", " / "] {
        s = s.replace(sep, ";");
    }
    if genre {
        s = s.replace(['/', ','], ";");
    }
    let mut out: Vec<String> = Vec::new();
    for n in s.split(';').map(str::trim).filter(|n| !n.is_empty()) {
        if !out.iter().any(|o| o.eq_ignore_ascii_case(n)) {
            out.push(n.to_string());
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn no_the(col: &str) -> String {
    format!("CASE WHEN {col} LIKE 'the %' THEN substr({col}, 5) ELSE {col} END")
}

fn or_unknown(s: &str, what: &str) -> String {
    if s.is_empty() { format!("Unknown {what}") } else { s.to_string() }
}

/// Minimal RFC-4180 CSV line splitter (handles quoted fields containing commas).
/// "2026-12-07T06:56:25+00:00" (or with a Z, or a space) to Unix seconds, UTC.
fn parse_utc(s: &str) -> Option<i64> {
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (hh, mm, ss) = (n(11..13)?, n(14..16)?, n(17..19)?);
    // days since 1970-01-01 (Howard Hinnant's days_from_civil)
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146_097 + doe - 719_468) * 86_400 + hh * 3600 + mm * 60 + ss)
}

fn parse_csv_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == ',' {
            out.push(std::mem::take(&mut cur));
        } else if c != '\r' {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

/// Length of the directory prefix all of `paths` share.
fn common_prefix<'a>(mut paths: impl Iterator<Item = &'a str>) -> usize {
    let Some(first) = paths.next() else { return 0 };
    let n = paths.fold(first.len(), |n, p| first.bytes().zip(p.bytes()).take(n).take_while(|(a, b)| a == b).count());
    // back to a separator, so a folder's own name is never cut
    first[..n].rfind(['/', '\\']).unwrap_or(0)
}

fn is_editable_playlist(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("m3u") || e.eq_ignore_ascii_case("m3u8"))
}

/// A playlist name as a file name: no path separators or characters Android/Windows storage refuses.
fn safe_file_name(name: &str) -> Result<String, String> {
    let n: String = name.trim().chars().map(|c| if "/\\:*?\"<>|".contains(c) || c.is_control() { '_' } else { c }).collect();
    let n = n.trim_matches('.').to_string();
    if n.is_empty() { Err("the playlist needs a name".into()) } else { Ok(n) }
}

#[cfg(test)]
mod utc_tests {
    #[test]
    fn parse_utc_matches_known_times() {
        assert_eq!(super::parse_utc("1970-01-01T00:00:00+00:00"), Some(0));
        assert_eq!(super::parse_utc("2026-12-07T06:56:25+00:00"), Some(1_796_626_585));
        assert_eq!(super::parse_utc("2000-02-29 12:00:00"), Some(951_825_600));
        assert_eq!(super::parse_utc("garbage"), None);
    }
}

/// Levenshtein distance by characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}
