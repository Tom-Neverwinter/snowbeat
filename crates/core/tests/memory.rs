//! Memory: does playing, seeking and scanning give back what it takes, and how much does a song need at most?
//!
//! How it works: this test program's allocator counts every byte asked for and given back (`Counting` below). Each
//! check does a job once to fill whatever is set up only once, notes the bytes in use, does the job many times more
//! and looks again. A leak shows as growth; reading a whole song into memory shows in the peak.
//!
//! When it fails: the message has the job, the growth and the peak. To find the place, cut the job in `check`'s
//! closure down (open only, no seek, one format) until the growth goes away. The count is for the whole program, which
//! is why everything is in one #[test]: tests running side by side would count each other's memory.
//!
//! Run it alone, with its figures: cargo test -p player-core --test memory -- --nocapture

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};

use player_core::decode::{Decoder, Tags};
use player_core::encode::{EncodeFormat, encode_pcm, transcode_file};
use player_core::library::Library;

/// The system's allocator, with a count of the bytes in use now and of the most there have been.
struct Counting;
static NOW: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);

fn count(bytes: isize) {
    let now = NOW.fetch_add(bytes, Relaxed) + bytes;
    PEAK.fetch_max(now, Relaxed);
}

// SAFETY: every call goes on to the system's allocator unchanged; only the count is ours.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        count(l.size() as isize);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        count(-(l.size() as isize));
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const KB: isize = 1024;

/// Runs `job` twice to warm up, then `times` more. Fails if more than `may_grow` KB stay in use after those, or if
/// it ever needs more than `may_need` KB on top of what was in use before.
fn check(what: &str, times: usize, may_grow: isize, may_need: isize, mut job: impl FnMut()) {
    job();
    job();
    let before = NOW.load(Relaxed);
    PEAK.store(before, Relaxed);
    for _ in 0..times {
        job();
    }
    let (grown, needed) = ((NOW.load(Relaxed) - before) / KB, (PEAK.load(Relaxed) - before) / KB);
    println!("{what:<28} grew {grown:>6} KB in {times} runs, needs {needed:>7} KB");
    assert!(grown <= may_grow, "{what}: {grown} KB more in use after {times} runs (may be {may_grow}): a leak");
    assert!(needed <= may_need, "{what}: needs {needed} KB at once (may be {may_need})");
}

/// Plays a file through, seeking about on the way, as a listener would.
fn play(p: &Path) {
    let mut d = Decoder::open(p).unwrap();
    for ms in [9_000, 1_000, 5_000] {
        d.seek(ms).unwrap();
        d.next().unwrap();
    }
    d.seek(0).unwrap();
    while d.next().is_some() {}
}

#[test]
fn memory_is_given_back() {
    let dir = std::env::temp_dir().join(format!("player-memory-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let music = dir.join("music");
    std::fs::create_dir_all(&music).unwrap();

    // 15 seconds of a sweep: 5 MB as samples in memory, so a decoder that holds a whole song decoded stands out
    let pcm: Vec<f32> = (0..44_100 * 15).flat_map(|i| [(i as f32 * i as f32 * 1e-7).sin() * 0.5; 2]).collect();
    let song = |ext: &str, fmt: EncodeFormat| -> PathBuf {
        let p = music.join(format!("song.{ext}"));
        encode_pcm(&pcm, 44_100, &Tags { title: ext.into(), ..Tags::default() }, &p, fmt).unwrap();
        p
    };
    let files = [
        song("flac", EncodeFormat::Flac),
        song("tta", EncodeFormat::Tta),
        song("wav", EncodeFormat::Wav16),
        song("opus", EncodeFormat::Opus { kbps: 128 }),
        song("mp3", EncodeFormat::Mp3 { kbps: 192 }),
        song("m4a", EncodeFormat::M4aAac { kbps: 192 }),
    ];

    for f in &files {
        let name = f.extension().unwrap().to_str().unwrap();
        check(&format!("play and seek {name}"), 3, 64, 2_048, || play(f));
    }
    // what a skip does: open the next song, decode a moment, drop it
    check("skip 200 songs", 200 / files.len(), 64, 2_048, || {
        for f in &files {
            Decoder::open(f).unwrap().next().unwrap();
        }
    });
    // SQLite keeps a page cache for each open library; a rescan of the same files must not add to it
    let mut lib = Library::open(&dir.join("library.sqlite")).unwrap();
    check("rescan the library", 10, 256, 8_192, || {
        lib.update(&music).unwrap();
    });
    // reads every tag again, and writes every row
    check("rebuild the library", 5, 256, 8_192, || {
        lib.force_rebuild(&music).unwrap();
    });
    // converting holds the whole song decoded (5 MB here), and some copies of it while it encodes
    let out = dir.join("out.flac");
    check("convert to FLAC", 3, 256, 50_000, || {
        transcode_file(&files[0], &out, EncodeFormat::Flac, None).unwrap();
    });

    drop(lib);
    let _ = std::fs::remove_dir_all(&dir);
}
