//! The player core: everything that is not Android glue, so it builds and tests on the desktop too.

// The decoders, loudness meter, output DSP and HTTPS are the player-decode crate (crates/decode), shared with
// dsd-rst; re-exported here so `player_core::decode` and the other old paths keep working.
pub use player_decode::{adts, apewv, codecs, cue, decode, dsp, loudness, midi, net, plugin, tracker, wma};

pub mod ha;
pub mod kodi;
pub mod netshare;
pub mod share;
pub mod smb;
pub mod sonic;
pub mod chapters;
pub mod encode;
pub mod engine;
pub mod acoustid;
pub mod lastfm;
pub mod listenbrainz;
pub mod library;
#[cfg(target_os = "android")]
pub mod mediacodec;
pub mod lyrics;
pub mod musicbrainz;
pub mod playlist;
pub mod roomeq;
pub mod tagwrite;
pub mod update;
pub mod voice;
pub mod wiki;

use std::path::{Path, PathBuf};

/// Extensions `decode` plays (Symphonia + pure-Rust Ogg/CAF Opus + DSF/DSDIFF/RF64/BWF/ADPCM/G.711/TTA, APE, WavPack,
/// MIDI, tracker modules, WMA).
/// No `mp4`: in a music folder those are music videos; audio-only MP4 is `.m4a`.
pub const EXTENSIONS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "m4a", "m4b", "aac", "wav", "rf64", "bwf", "aif", "aiff", "caf", "dsf",
    "dff", "tta", "mid", "midi", "mod", "xm", "s3m", "it", "psf", "minipsf", "spc", "nsf", "nsfe", "gbs", "vgm", "vgz", "ac3", "ape", "wv", "wma",
    // Matroska audio (E-AC-3 in MP4/M4A plays through Android's own decoders, mediacodec.rs)
    "mka",
];

/// Every playable audio file under `root`, sorted by path; hidden folders (`.thumbnails` and the like)
/// and folders marked with `.nomedia` are skipped.
pub fn scan(root: &Path) -> Vec<PathBuf> {
    scan_by_ext(root, EXTENSIONS)
}

/// Phone sound folders that aren't music, when the music folder is set to the whole storage.
fn is_system_sound_dir(d: &Path) -> bool {
    const SKIP: &[&str] = &["ringtones", "notifications", "alarms", "recordings", "call", "whatsapp audio", "whatsapp voice notes"];
    d.file_name().and_then(|n| n.to_str()).is_some_and(|n| SKIP.contains(&n.to_lowercase().as_str()))
}

/// Result of a single-pass directory walk: `(path, mtime_secs, size_bytes)` for audio tracks and `(path, mtime_secs)` for playlists.
pub struct ScannedFiles {
    pub audio: Vec<(PathBuf, i64, i64)>,
    pub playlists: Vec<(PathBuf, i64)>,
    /// Folders and files that are there but couldn't be read: what was known under them isn't gone.
    pub unread: Vec<PathBuf>,
}

/// Single-pass directory walk collecting audio files and playlist files in one FUSE sweep without holding any database lock.
pub fn scan_all(root: &Path) -> ScannedFiles {
    let mut audio = Vec::new();
    let mut playlists = Vec::new();
    let mut cues = Vec::new();
    let mut unread = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(d) = dirs.pop() {
        if d != root && (d.join(".nomedia").exists() || is_system_sound_dir(&d)) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&d) else {
            unread.push(d);
            continue;
        };
        for e in rd {
            let Ok(e) = e else {
                unread.push(d.clone());
                break;
            };
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let p = e.path();
            let Ok(ft) = e.file_type() else {
                unread.push(p);
                continue;
            };
            if ft.is_dir() {
                dirs.push(p);
            } else if let Some(ext) = p.extension().and_then(|x| x.to_str()) {
                let low = ext.to_ascii_lowercase();
                let is_aud = EXTENSIONS.contains(&low.as_str()) || player_decode::plugin::claims(&low);
                let is_pl = !is_aud && playlist::PLAYLIST_EXTENSIONS.contains(&low.as_str());
                if low == "cue" {
                    let mtime = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
                    cues.push((p, mtime.map_or(0, |d| d.as_secs() as i64)));
                } else if is_aud || is_pl {
                    let Ok(m) = e.metadata() else {
                        unread.push(p);
                        continue;
                    };
                    let mtime = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_secs() as i64);
                    if is_aud {
                        audio.push((p, mtime, m.len() as i64));
                    } else {
                        playlists.push((p, mtime));
                    }
                }
            }
        }
    }
    // a many-song file (NSF) is listed as its songs
    let mut songs = Vec::new();
    audio.retain(|(p, mtime, size)| match codecs::song_count(p).filter(|&n| n > 1) {
        Some(n) => {
            songs.extend((1..=n).map(|i| (codecs::song_path(p, i), *mtime, *size)));
            false
        }
        None => true,
    });
    audio.extend(songs);
    // a CUE sheet's album file is listed as the sheet's tracks instead
    for (sheet, cue_mtime) in cues {
        let Some(c) = cue::parse(&sheet) else { continue };
        let Some(i) = audio.iter().position(|a| a.0 == c.file) else { continue };
        let (_, mtime, size) = audio.swap_remove(i);
        for t in &c.tracks {
            audio.push((cue::track_path(&sheet, t.n), mtime.max(cue_mtime), size));
        }
    }
    audio.sort_by(|a, b| a.0.cmp(&b.0));
    playlists.sort_by(|a, b| a.0.cmp(&b.0));
    ScannedFiles { audio, playlists, unread }
}

fn scan_by_ext(root: &Path, exts: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(d) = dirs.pop() {
        if d != root && (d.join(".nomedia").exists() || is_system_sound_dir(&d)) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(p);
            } else if p
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| exts.contains(&x.to_ascii_lowercase().as_str()))
            {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Fisher-Yates with a xorshift seeded from the clock: shuffle needs to be varied, not cryptographic.
pub fn shuffle<T>(v: &mut [T]) {
    let mut s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) | 1;
    for i in (1..v.len()).rev() {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        v.swap(i, (s % (i as u64 + 1)) as usize);
    }
}
