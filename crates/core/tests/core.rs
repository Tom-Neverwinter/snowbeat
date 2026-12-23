use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use player_core::decode::Decoder;
use player_core::engine::{Cmd, Engine, State};

fn fx(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-fixtures").join(name)
}

fn frames(d: &mut Decoder) -> usize {
    std::iter::from_fn(|| d.next()).map(|b| b.len() / 2).sum()
}

#[test]
fn flac_decodes_whole_and_matches_its_md5() {
    let mut d = Decoder::open_with(&fx("a-44k.flac"), true).unwrap();
    assert_eq!((d.rate, d.frames), (44100, Some(44100)));
    let mut peak = 0f32;
    let mut n = 0;
    while let Some(b) = d.next() {
        peak = b.iter().fold(peak, |p, x| p.max(x.abs()));
        n += b.len() / 2;
    }
    assert_eq!(n, 44100);
    // ffmpeg's sine source is 1/8 scale, halved by the fixture's volume and -3 dB by its mono-to-stereo upmix
    assert!((peak - 0.125 * 0.5 * std::f32::consts::FRAC_1_SQRT_2).abs() < 0.001, "peak {peak}");
    assert_eq!(d.verify(), Some(true));
}

#[test]
fn mp3_gapless_trims_encoder_delay_and_padding() {
    let mut d = Decoder::open(&fx("c-48k.mp3")).unwrap();
    assert_eq!(d.rate, 48000);
    // LAME's delay/padding removed: exactly the 1 s that was encoded
    assert_eq!(frames(&mut d), 48000);
}

#[test]
fn tags_and_filename_fallback() {
    let d = Decoder::open(&fx("a-44k.flac")).unwrap();
    assert_eq!((d.tags.title.as_str(), d.tags.artist.as_str(), d.tags.album.as_str()), ("Tone A", "Fixture", "Tests"));
    assert_eq!(Decoder::open(&fx("c-48k.mp3")).unwrap().tags.title, "Tone C");
    // no title tag: the file name stands in
    assert_eq!(Decoder::open(&fx("b-44k.flac")).unwrap().tags.title, "b-44k");
}

#[test]
fn seek_lands_where_asked() {
    let mut d = Decoder::open(&fx("a-44k.flac")).unwrap();
    d.seek(500).unwrap();
    assert_eq!(frames(&mut d), 22050);
}

#[test]
fn bad_files_are_errors_not_panics() {
    assert!(Decoder::open(&fx("missing.flac")).is_err());
    let junk = std::env::temp_dir().join("player-core-junk.mp3");
    std::fs::write(&junk, [0u8; 4096]).unwrap();
    assert!(Decoder::open(&junk).is_err());
}

#[test]
fn scan_finds_audio_only_sorted_and_skips_hidden() {
    let root = std::env::temp_dir().join(format!("player-core-scan-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for f in ["b/2.FLAC", "b/1.mp3", "a.ogg", "notes.txt", ".thumbnails/x.mp3", "c/d/e.m4a", "Ringtones/r.mp3", "WhatsApp Audio/w.opus", "v.mp4"] {
        let p = root.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"").unwrap();
    }
    let got: Vec<String> = player_core::scan(&root).iter().map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/")).collect();
    assert_eq!(got, ["a.ogg", "b/1.mp3", "b/2.FLAC", "c/d/e.m4a"]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn balance_and_mono_channel_mix() {
    use player_core::engine::channel_mix;
    let mut o = [1.0, 0.5, -1.0, 0.0];
    channel_mix(&mut o, 0.0, false);
    assert_eq!(o, [1.0, 0.5, -1.0, 0.0], "centre and stereo: untouched");
    channel_mix(&mut o, 0.5, false);
    assert_eq!(o, [0.5, 0.5, -0.5, 0.0], "right of centre: left at half");
    let mut o = [1.0, 0.0];
    channel_mix(&mut o, -1.0, true);
    assert_eq!(o, [0.5, 0.0], "mono then hard left");
}

#[test]
fn folders_browse_as_a_tree() {
    use player_core::library::{Library, SEP};
    let root = std::env::temp_dir().join(format!("player-tree-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (src, dst) in [("a-44k.flac", "Music/A/x/a.flac"), ("b-44k.flac", "Music/A/y/b.flac"), ("c-48k.mp3", "Music/B/c.mp3")] {
        let d = root.join(dst);
        std::fs::create_dir_all(d.parent().unwrap()).unwrap();
        std::fs::copy(fx(src), d).unwrap();
    }
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&root.join("Music")).unwrap();
    let names = |items: &[player_core::library::Item]| items.iter().map(|i| (i.title.clone(), i.subtitle.clone(), i.playable)).collect::<Vec<_>>();
    let top = lib.children("folders").unwrap();
    assert_eq!(names(&top), [("A".into(), "2 songs".into(), false), ("B".into(), "1 song".into(), false)]);
    let a = lib.children(&top[0].id).unwrap();
    assert_eq!(a.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), ["x", "y"]);
    assert_eq!(lib.tracks(&top[0].id).unwrap().len(), 2, "a folder plays everything under it");
    let b = lib.children(&top[1].id).unwrap();
    assert!(b.len() == 1 && b[0].playable, "B holds its song directly");
    assert!(b[0].id.starts_with(&format!("folder{SEP}")), "playing it queues that folder");
    // the flat list instead: every folder with songs, by path
    lib.set_setting("folders_flat", "1").unwrap();
    let flat = lib.children("folders").unwrap();
    assert_eq!(flat.iter().map(|i| i.title.replace('\\', "/")).collect::<Vec<_>>(), ["A/x", "A/y", "B"]);
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn composers_list_from_tags() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-composer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("m")).unwrap();
    let pcm = vec![0.1f32; 44_100 * 2];
    let tags = Tags { title: "Air".into(), composer: "J. S. Bach".into(), ..Tags::default() };
    encode_pcm(&pcm, 44_100, &tags, &root.join("m/air.flac"), EncodeFormat::Flac).unwrap();
    encode_pcm(&pcm, 44_100, &Tags { title: "Untagged".into(), ..Tags::default() }, &root.join("m/x.flac"), EncodeFormat::Flac).unwrap();
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&root.join("m")).unwrap();
    let c = lib.children("composers").unwrap();
    assert_eq!(c.iter().map(|i| (i.title.as_str(), i.subtitle.as_str())).collect::<Vec<_>>(), [("J. S. Bach", "1 song")]);
    assert_eq!(lib.tracks(&c[0].id).unwrap()[0].1, "Air");
    drop(lib);

    // a library from before the composer column: opening it adds the column and the next scan re-reads the files
    let old = root.join("old.sqlite");
    {
        let db = rusqlite::Connection::open(&old).unwrap();
        db.execute_batch(
            "CREATE TABLE tracks(path TEXT PRIMARY KEY, folder TEXT NOT NULL, mtime INTEGER NOT NULL, size INTEGER NOT NULL,
             title TEXT NOT NULL, artist TEXT NOT NULL, album TEXT NOT NULL, album_artist TEXT NOT NULL,
             genre TEXT NOT NULL, year INTEGER NOT NULL, track INTEGER NOT NULL, disc INTEGER NOT NULL,
             dur_ms INTEGER NOT NULL, auto_holiday INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        // exactly what the scanner will see, so only the upgrade can make it re-read the file
        for (p, mtime, size) in player_core::scan_all(&root.join("m")).audio {
            let folder = p.parent().unwrap().to_string_lossy().into_owned();
            db.execute(
                "INSERT INTO tracks VALUES(?1, ?2, ?3, ?4, 'Air', '', '', '', '', 0, 0, 0, 1000, 0)",
                rusqlite::params![p.to_string_lossy(), folder, mtime, size],
            )
            .unwrap();
        }
    }
    let mut lib = Library::open(&old).unwrap();
    assert!(lib.children("composers").unwrap().is_empty(), "not read yet");
    lib.update(&root.join("m")).unwrap();
    assert_eq!(lib.children("composers").unwrap().len(), 1, "re-read after the upgrade");
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn albums_with_one_title_can_merge() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-merge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("m")).unwrap();
    let pcm = vec![0.1f32; 44_100 * 2];
    for (f, artist, track) in [("1.flac", "Ann", 1), ("2.flac", "Bob", 2)] {
        let t = Tags { title: format!("Song {track}"), artist: artist.into(), album: "Hits".into(), track, ..Tags::default() };
        encode_pcm(&pcm, 44_100, &t, &root.join("m").join(f), EncodeFormat::Flac).unwrap();
    }
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&root.join("m")).unwrap();
    assert_eq!(lib.children("albums").unwrap().len(), 2, "one per artist by default");
    lib.set_setting("merge_albums", "1").unwrap();
    let a = lib.children("albums").unwrap();
    assert_eq!(a.iter().map(|i| (i.title.as_str(), i.subtitle.as_str())).collect::<Vec<_>>(), [("Hits", "Various artists")]);
    let songs = lib.children(&a[0].id).unwrap();
    assert_eq!(songs.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), ["1. Song 1", "2. Song 2"]);
    assert!(lib.play(&a[0].id).unwrap().unwrap().album, "album gain for the merged album");
    let sh = lib.play("shuffle\u{1f}all").unwrap().expect("a list's Shuffle item plays");
    assert!(sh.shuffle && sh.paths.len() == 2, "every song in the list, shuffled");

    // duplicates: the same title and artist at the same length, in two folders
    assert!(lib.children("duplicates").unwrap().is_empty());
    std::fs::create_dir_all(root.join("m/copy")).unwrap();
    std::fs::copy(root.join("m/1.flac"), root.join("m/copy/1.flac")).unwrap();
    lib.update(&root.join("m")).unwrap();
    let d = lib.children("duplicates").unwrap();
    assert_eq!(d.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), ["Song 1", "Song 1"]);
    assert!(d.iter().all(|i| i.subtitle.contains("checking")), "not hashed yet");
    assert_eq!(lib.hash_duplicates(), 2);
    assert_eq!(lib.hash_duplicates(), 0, "cached");
    let d = lib.children("duplicates").unwrap();
    assert!(d.iter().all(|i| i.subtitle.contains("identical file")), "a byte-for-byte copy: {:?}", d.iter().map(|i| &i.subtitle).collect::<Vec<_>>());
    // a re-encode of the same song: still listed, but not identical
    let pcm2 = vec![0.2f32; 44_100 * 2];
    let t = Tags { title: "Song 1".into(), artist: "Ann".into(), album: "Hits".into(), track: 1, ..Tags::default() };
    encode_pcm(&pcm2, 44_100, &t, &root.join("m/copy/1b.flac"), EncodeFormat::Flac).unwrap();
    lib.update(&root.join("m")).unwrap();
    lib.hash_duplicates();
    let d = lib.children("duplicates").unwrap();
    assert_eq!(d.len(), 3);
    assert_eq!(d.iter().filter(|i| i.subtitle.contains("identical file")).count(), 2, "{:?}", d.iter().map(|i| &i.subtitle).collect::<Vec<_>>());
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn playlists_create_edit_rename_delete() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-pl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    let pcm = vec![0.1f32; 44_100 * 2];
    let mut songs = Vec::new();
    for t in ["One", "Two", "Three"] {
        let p = m.join(format!("{t}.flac"));
        encode_pcm(&pcm, 44_100, &Tags { title: t.into(), artist: "Ann".into(), ..Tags::default() }, &p, EncodeFormat::Flac).unwrap();
        songs.push(p);
    }
    std::fs::create_dir_all(m.join("sub")).unwrap();
    encode_pcm(&pcm, 44_100, &Tags::default(), &m.join("sub").join("lone.flac"), EncodeFormat::Flac).unwrap();
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    // a folder holding one song lists it
    let sub = lib.children(&format!("dir\u{1f}{}", m.join("sub").display())).unwrap();
    assert_eq!(sub.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), ["lone"]);
    std::fs::remove_file(m.join("sub").join("lone.flac")).unwrap();
    lib.update(&m).unwrap();
    // inbox: new songs until played
    let inbox = |lib: &Library| lib.tracks("inbox").unwrap().into_iter().map(|t| t.1).collect::<Vec<_>>();
    assert_eq!(inbox(&lib).len(), 3);
    lib.record_outcome(&songs[0].to_string_lossy(), 2000, 2000, false).unwrap();
    assert!(!inbox(&lib).contains(&"One".to_string()), "played: filed away");
    assert_eq!(inbox(&lib).len(), 2);
    let titles = |lib: &Library, pl: &std::path::Path| {
        lib.children(&format!("playlist\u{1f}{}", pl.display())).unwrap().into_iter().map(|i| i.title).collect::<Vec<_>>()
    };
    let pl = lib.create_playlist(&m, "Road / trip", &songs[..1]).unwrap();
    assert_eq!(pl.file_name().unwrap(), "Road _ trip.m3u8");
    assert!(lib.create_playlist(&m, "Road / trip", &[]).is_err(), "no overwriting");
    lib.add_to_playlist(&pl, &[&songs[2]]).unwrap();
    lib.add_to_playlist(&pl, &[&songs[1]]).unwrap();
    assert_eq!(titles(&lib, &pl), ["One", "Three", "Two"]);
    let mut order = lib.playlist_paths(&pl).unwrap();
    order.swap(1, 2);
    order.remove(0);
    lib.save_playlist(&pl, &order).unwrap();
    assert_eq!(titles(&lib, &pl), ["Two", "Three"]);
    let pl = lib.rename_playlist(&pl, "Drive").unwrap();
    lib.update(&m).unwrap(); // a rescan finds the same file
    assert_eq!(lib.editable_playlists().iter().map(|p| p.1.as_str()).collect::<Vec<_>>(), ["Drive"]);
    assert_eq!(titles(&lib, &pl), ["Two", "Three"]);
    let links = lib.links_for_path(&songs[0].to_string_lossy()).unwrap();
    assert_eq!(links.add_to.iter().map(|a| a.1.as_str()).collect::<Vec<_>>(), ["Drive", "New playlist…"]);
    lib.delete_playlist(&pl).unwrap();
    assert!(!pl.exists() && lib.editable_playlists().is_empty());
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn shuffle_is_a_permutation() {
    let mut v: Vec<u32> = (0..100).collect();
    player_core::shuffle(&mut v);
    assert_ne!(v, (0..100).collect::<Vec<_>>());
    v.sort();
    assert_eq!(v, (0..100).collect::<Vec<_>>());
}

#[test]
fn library_sqlite_ratings_cooldowns_and_seasonal_rules() {
    use player_core::library::{Library, SEP, SeasonMode, detect_holiday, is_holiday_window};

    // 2026-12-08 is inside Nov 25 ..= Dec 31; 2026-07-15 is outside
    let dec_8_2026 = 1_796_700_000i64;
    let jul_15_2026 = 1_784_080_000i64;
    assert!(is_holiday_window(dec_8_2026));
    assert!(!is_holiday_window(jul_15_2026));
    assert!(detect_holiday("Pop", "/Music/Christmas", "Song", "Album"));
    assert!(detect_holiday("Pop", "/Music/Pop", "Jingle Bell Rock", "Hits"));
    assert!(!detect_holiday("Rock", "/Music/Rock", "Tone A", "Tests"));

    let db_file = std::env::temp_dir().join(format!("player-core-lib-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&db_file);
    let mut lib = Library::open(&db_file).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-fixtures");
    let added = lib.update(&fixtures).unwrap();
    assert_eq!(added, 3);
    assert_eq!(lib.count().unwrap(), 3);
    // Incremental second update touches 0 files
    assert_eq!(lib.update(&fixtures).unwrap(), 0);

    // Search finds "Tone C"
    let found = lib.tracks(&format!("search{SEP}Tone C")).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].1, "Tone C");
    let path_c = found[0].0.clone();

    // Voice search: "play Tone C" plays that song first, then the rest; an unknown name plays nothing
    let voice = lib.play_at(&format!("voice{SEP}{SEP}{SEP}{SEP}{SEP}{SEP}tone c"), jul_15_2026).unwrap().unwrap();
    assert_eq!(voice.paths[0].to_str().unwrap(), path_c);
    assert_eq!(voice.paths.len(), 3);
    assert!(lib.play_at(&format!("voice{SEP}{SEP}{SEP}{SEP}{SEP}{SEP}no such song"), jul_15_2026).unwrap().is_none());

    // Album views number the tracks from their tags
    let album_id = lib.children(&format!("search{SEP}tests")).unwrap()[0].id.clone();
    let n = Decoder::open(&fx("a-44k.flac")).unwrap().tags.track;
    let want = if n > 0 { format!("{n}. Tone A") } else { "Tone A".to_string() };
    assert!(lib.children(&album_id).unwrap().iter().any(|i| i.title == want), "{want}");

    // Hide "Unknown": the two fixtures without an artist tag sit under Unknown Artist
    let unknown = |lib: &Library| lib.children("artists").unwrap().iter().any(|i| i.id == format!("artist{SEP}"));
    assert!(unknown(&lib));
    lib.set_setting("hide_unknown", "1").unwrap();
    assert!(!unknown(&lib));
    lib.set_setting("hide_unknown", "0").unwrap();

    // Hide small groups: every fixture artist has 1 or 2 songs, so a 3-song minimum empties the list
    assert!(!lib.children("artists").unwrap().is_empty());
    lib.set_setting("min_group_songs", "3").unwrap();
    assert!(lib.children("artists").unwrap().is_empty());
    lib.set_setting("min_group_songs", "0").unwrap();
    // Recently added albums open to their songs
    let recent_albums = lib.children("recent_albums").unwrap();
    assert!(!recent_albums.is_empty() && recent_albums.iter().all(|a| !lib.tracks(&a.id).unwrap().is_empty()));

    // Album shuffle: every rotation song, each album's songs together and in order
    let p = lib.play_at("shuffle_albums", jul_15_2026).unwrap().unwrap();
    assert!(p.album && !p.shuffle);
    let mut sorted = p.paths.clone();
    sorted.sort();
    let mut want: Vec<std::path::PathBuf> = lib.tracks_at("shuffle", jul_15_2026).unwrap().into_iter().map(|t| t.0.into()).collect();
    want.sort();
    assert_eq!(sorted, want);

    // Instant Mix: the seed first, no repeats, only library songs
    let mix = lib.play_at(&format!("mix{SEP}{path_c}"), jul_15_2026).unwrap().unwrap();
    assert_eq!(mix.paths[0].to_string_lossy(), path_c);
    let mut uniq = mix.paths.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(uniq.len(), mix.paths.len());
    assert!(lib.play_at(&format!("mix{SEP}/not/in/library.mp3"), jul_15_2026).unwrap().is_none());
    assert!(lib.links_for_path(&path_c).unwrap().mix.unwrap().0.starts_with("mix"));

    // Bookmarks: listed newest first; playing one queues its folder from that song
    lib.add_bookmark(&path_c, 1200).unwrap();
    lib.add_bookmark(&path_c, 300).unwrap();
    let bms = lib.children("bookmarks").unwrap();
    assert_eq!(bms.iter().map(|b| b.subtitle.as_str()).collect::<Vec<_>>(), ["Bookmark at 0:00", "Bookmark at 0:01"]);
    let p = lib.play_at(&bms[1].id, jul_15_2026).unwrap().unwrap();
    assert_eq!(p.paths[p.index].to_string_lossy(), path_c);
    let id: i64 = bms[1].id.rsplit(SEP).next().unwrap().parse().unwrap();
    assert_eq!(lib.bookmark(id), Some((path_c.clone(), 1200)));
    lib.delete_bookmark(id).unwrap();
    assert_eq!(lib.bookmarks(Some(&path_c)).len(), 1);

    // Backup: a full copy that opens with the same data; other files are refused
    let bak = std::env::temp_dir().join(format!("player-bak-{}.sqlite", std::process::id()));
    lib.backup_to(&bak).unwrap();
    Library::check_backup(&bak).unwrap();
    assert_eq!(Library::open(&bak).unwrap().bookmarks(Some(&path_c)).len(), 1);
    std::fs::write(&bak, b"not a database").unwrap();
    assert!(Library::check_backup(&bak).is_err());
    std::fs::remove_file(&bak).ok();

    // Start and end markers
    assert_eq!(lib.markers(&path_c), (0, 0));
    lib.set_markers(&path_c, 1500, 0).unwrap();
    lib.set_markers(&path_c, 1500, 90_000).unwrap();
    assert_eq!(lib.markers(&path_c), (1500, 90_000));
    lib.set_markers(&path_c, 0, 0).unwrap();
    assert_eq!(lib.markers(&path_c), (0, 0));

    // Per-track resume positions
    assert_eq!(lib.resume_pos(&path_c), None);
    lib.set_resume_pos(&path_c, Some(1_234_000)).unwrap();
    assert_eq!(lib.resume_pos(&path_c), Some(1_234_000));
    lib.set_resume_pos(&path_c, None).unwrap();
    assert_eq!(lib.resume_pos(&path_c), None);

    // Never played, then Years
    assert_eq!(lib.tracks_at("never", jul_15_2026).unwrap().len(), 3);
    let years = lib.children("years").unwrap();
    for y in &years {
        assert!(!lib.tracks(&y.id).unwrap().is_empty(), "{}", y.title);
    }

    // Queue length for the queue header: three 1 s fixtures
    let all_paths: Vec<std::path::PathBuf> = lib.tracks("all").unwrap().into_iter().map(|t| t.0.into()).collect();
    assert!((2900..3300).contains(&lib.total_ms(&all_paths)), "{}", lib.total_ms(&all_paths));
    // Hide short tracks: the 1 s fixtures vanish from lists at a 30 s minimum, and come back
    lib.set_setting("min_track_secs", "30").unwrap();
    assert!(lib.tracks("all").unwrap().is_empty());
    lib.set_setting("min_track_secs", "0").unwrap();
    assert_eq!(lib.tracks("all").unwrap().len(), 3);

    // Search lists matching artists and albums before the tracks
    let hits = lib.children(&format!("search{SEP}fixture")).unwrap();
    assert_eq!((hits[0].title.as_str(), hits[0].subtitle.as_str(), hits[0].playable), ("Fixture", "Artist · 1 song", false));
    let hits = lib.children(&format!("search{SEP}tests")).unwrap();
    assert_eq!((hits[0].title.as_str(), hits[0].subtitle.as_str()), ("Tests", "Album · Fixture"));
    assert!(hits[1..].iter().all(|i| i.playable), "then the tracks");

    // Recently played and Most played come from the play log
    assert!(lib.tracks_at("played", jul_15_2026).unwrap().is_empty());
    let (path_b, title_b) = lib.tracks("all").unwrap().into_iter().find(|t| t.0 != path_c).map(|t| (t.0, t.1)).unwrap();
    for (p, t) in [(&path_b, 0), (&path_c, 10), (&path_b, 20)] {
        lib.record_outcome_at(p, 60_000, 60_000, false, jul_15_2026 - 1000 + t).unwrap();
    }
    let titles = |n: &str| lib.tracks_at(n, jul_15_2026).unwrap().into_iter().map(|t| t.1).collect::<Vec<_>>();
    assert_eq!(titles("played"), [title_b.as_str(), "Tone C"]);
    assert_eq!(titles("most"), [title_b.as_str(), "Tone C"]);
    // Two plays of C six weeks ago: C leads all time, B leads this month
    for t in [0, 10] {
        lib.record_outcome_at(&path_c, 60_000, 60_000, false, jul_15_2026 - 45 * 86_400 + t).unwrap();
    }
    assert_eq!(titles("most"), ["Tone C", title_b.as_str()]);
    assert_eq!(titles("most_month"), [title_b.as_str(), "Tone C"]);
    let st = lib.listening_stats(jul_15_2026);
    assert_eq!((st.plays_month, st.plays_all), (3, 5));
    assert!((st.hours_all - 5.0 / 60.0).abs() < 1e-6, "{}", st.hours_all);
    // Year in review: all five plays are mid-2026 (no time-zone edge)
    let (years, r) = lib.recap(Some(2026)).unwrap();
    assert_eq!(years, [2026]);
    assert_eq!((r.plays, r.days), (5, 2));
    assert_eq!(r.songs[0].1, 3, "C: two in June and one in July");
    assert!(r.songs[0].0.starts_with("Tone C"), "{:?}", r.songs);
    assert_eq!(r.months[6], 3, "three in July");
    assert_eq!(lib.recap(Some(2025)).unwrap().1.year, 2026, "no plays in 2025: the newest year");

    // Last.fm scrobbles join the year in review; one that is the same listen as a local play counts once
    let lfm = std::env::temp_dir().join(format!("player-lfm-{}", std::process::id()));
    std::fs::create_dir_all(&lfm).unwrap();
    let dup_at = jul_15_2026 - 990 + 60; // C's local play was at jul_15_2026 - 990
    let iso = |t: i64| {
        let (d, s) = (t.div_euclid(86_400), t.rem_euclid(86_400));
        // civil_from_days, for a readable fixture without a date crate
        let z = d + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let dd = doy - (153 * mp + 2) / 5 + 1;
        let mm = if mp < 10 { mp + 3 } else { mp - 9 };
        let yy = yoe + era * 400 + i64::from(mm <= 2);
        format!("{yy:04}-{mm:02}-{dd:02}T{:02}:{:02}:{:02}+00:00", s / 3600, s / 60 % 60, s % 60)
    };
    std::fs::write(
        lfm.join("scrobbles.csv"),
        format!(
            "utc,artist,track,album,track_mbid\n2025-03-01T12:00:00+00:00,New Band,Song X,,\n2026-03-01T12:00:00+00:00,\"Other, Band\",Song Y,LP,\n2026-03-02T12:00:00+00:00,\"Other, Band\",Song Y,LP,\n{},Someone,Tone C,,\n",
            iso(dup_at)
        ),
    )
    .unwrap();
    assert_eq!(lib.import_lastfm_dir(&lfm).unwrap().3, 4);
    assert_eq!(lib.import_lastfm_dir(&lfm).unwrap().3, 4, "re-import replaces, not adds");
    let (years, r) = lib.recap(None).unwrap();
    assert_eq!(years, [2026, 2025]);
    assert_eq!(r.plays, 7, "5 local + 2 scrobbles; the duplicate of C is dropped");
    assert_eq!(r.streak, 2, "March 1-2");
    assert_eq!((r.months[2], r.last_year.0), (2, 1));
    assert!(r.top_new_artists.contains(&("Other, Band".to_string(), 2)), "{:?}", r.top_new_artists);
    assert!(!r.top_new_artists.iter().any(|a| a.0 == "New Band"), "first heard in 2025");
    assert_eq!(r.first_song.as_deref(), Some("Song Y — Other, Band"));
    assert_eq!(lib.recap(Some(2025)).unwrap().1.new_artists, 1);
    std::fs::remove_dir_all(&lfm).ok();

    // Sort options: by plays puts the most played first; by title is the default; every order lists every song
    lib.set_setting("sort_songs", "plays").unwrap();
    let plays: Vec<i64> = lib.tracks("all").unwrap().iter().map(|t| lib.track_stats(&t.0).unwrap().plays).collect();
    assert!(plays.windows(2).all(|w| w[0] >= w[1]) && plays[0] > 0, "{plays:?}");
    for k in ["artist", "album", "added", "year", "length", "title"] {
        lib.set_setting("sort_songs", k).unwrap();
        assert_eq!(lib.tracks("all").unwrap().len(), 3, "{k}");
    }
    for k in ["artist", "year", "added", "title"] {
        lib.set_setting("sort_albums", k).unwrap();
        assert!(!lib.children("albums").unwrap().is_empty(), "{k}");
    }

    // Like -> Car Keepers
    let st = lib.rate_at(&path_c, 1, jul_15_2026).unwrap();
    assert_eq!(st.likes, 1);
    assert_eq!(lib.tracks_at("keepers", jul_15_2026).unwrap().len(), 1);

    // Android Auto's long song lists: capped, other items kept, a liked song ranks first
    let songs = lib.children("all").unwrap();
    assert_eq!(songs.len(), 3);
    assert_eq!(lib.car_picks(songs.clone(), "", 3, jul_15_2026).unwrap().len(), 3);
    let mut with_dir = vec![player_core::library::Item { id: "artists".into(), title: "Artists".into(), subtitle: String::new(), playable: false }];
    with_dir.extend(songs);
    let picks = lib.car_picks(with_dir.clone(), "", 1, jul_15_2026).unwrap();
    assert_eq!(picks.len(), 2);
    assert_eq!(picks[0].id, "artists");
    assert!(picks[1].id.ends_with(&path_c), "{}", picks[1].id);
    // in December holiday and other songs take turns, holiday first; in July only the score counts
    let hol_ids: Vec<String> = with_dir.iter().map(|i| i.id.clone()).filter(|id| id.contains('\u{1e}') && !id.ends_with(&path_c)).collect();
    for id in &hol_ids {
        lib.set_holiday_override(id.split_once('\u{1e}').unwrap().1, Some(true), false).unwrap();
    }
    let dec = lib.car_picks(with_dir.clone(), "", 2, dec_8_2026).unwrap();
    assert!(dec.len() == 3 && hol_ids.contains(&dec[1].id) && dec[2].id.ends_with(&path_c), "{dec:?}");
    assert!(lib.car_picks(with_dir, "", 1, jul_15_2026).unwrap()[1].id.ends_with(&path_c));
    for id in &hol_ids {
        lib.set_holiday_override(id.split_once('\u{1e}').unwrap().1, None, false).unwrap();
    }

    // 3 dislikes -> 30d cooldown -> 90d cooldown -> Review list
    let all = lib.tracks_at("all", jul_15_2026).unwrap();
    let path_a = all.iter().find(|t| t.1 == "Tone A").unwrap().0.clone();
    let d1 = lib.rate_at(&path_a, -1, jul_15_2026).unwrap();
    assert_eq!((d1.dislikes, d1.review), (1, false));
    assert!(d1.cooldown_until > jul_15_2026 + 29 * 86_400);
    // Excluded from shuffle while cooling down
    assert!(!lib.tracks_at("shuffle", jul_15_2026 + 86_400).unwrap().iter().any(|t| t.0 == path_a));

    let d2 = lib.rate_at(&path_a, -1, jul_15_2026 + 100).unwrap();
    assert_eq!((d2.dislikes, d2.review), (2, false));
    let d3 = lib.rate_at(&path_a, -1, jul_15_2026 + 200).unwrap();
    assert_eq!((d3.dislikes, d3.review), (3, true));
    assert_eq!(lib.tracks_at("review", jul_15_2026 + 300).unwrap().len(), 1);

    // Seasonal holiday filtering: mark Tone C as holiday; hidden in July under Auto, playable in December
    lib.set_holiday_override(&path_c, Some(true), false).unwrap();
    lib.set_season_mode(SeasonMode::Auto).unwrap();
    assert!(!lib.tracks_at("shuffle", jul_15_2026).unwrap().iter().any(|t| t.0 == path_c));
    assert!(lib.tracks_at("shuffle", dec_8_2026).unwrap().iter().any(|t| t.0 == path_c));
    assert_eq!(lib.tracks_at("season", jul_15_2026).unwrap().len(), 1);

    // Track-to-group links: clicking cover art, title, artist, or album resolves to playable sibling songs
    let links = lib.links_for_path(&path_a).unwrap();
    let (alb_node, alb_name) = links.album.clone().unwrap();
    let (art_node, art_name) = links.artist.clone().unwrap();
    assert_eq!((alb_name.as_str(), art_name.as_str()), ("Tests", "Fixture"));
    assert!(!lib.children(&alb_node).unwrap().is_empty());
    // Single-album artist expands directly to playable tracks in 1 click
    let art_children = lib.children(&art_node).unwrap();
    assert!(!art_children.is_empty() && art_children.iter().all(|i| i.playable));
    // Root browse with a playing track pins Current album / Current artist / Current folder at the top
    let root_with_cur = lib.children_with_current("", &path_a).unwrap();
    assert_eq!(root_with_cur[0].subtitle, "Current album");
    assert_eq!(root_with_cur[1].subtitle, "Current artist");
    assert_eq!(root_with_cur[2].subtitle, "Current folder");

    drop(lib);
    let _ = std::fs::remove_file(&db_file);
}

/// Plays three 1 s files (two at 44.1 kHz back to back, then a 48 kHz one that needs a new stream) through the
/// real sound card, and checks the engine reports each track in order and stops at the end of the queue.
#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_plays_a_queue_through_to_the_end() {
    let e = Engine::new();
    e.send(Cmd::Queue(vec![fx("a-44k.flac"), fx("b-44k.flac"), fx("c-48k.mp3")], 0));
    let t0 = Instant::now();
    let (mut seq, mut seen) = (0, Vec::new());
    loop {
        let s = e.wait(seq, Duration::from_secs(5));
        assert!(s.seq != seq, "engine stalled: {s:?}");
        assert!(s.error.is_empty(), "{}", s.error);
        seq = s.seq;
        if s.state == State::Stopped {
            if seen.is_empty() {
                continue; // the idle status from before the queue started
            }
            break;
        }
        if seen.last() != Some(&s.index) {
            seen.push(s.index);
        }
    }
    let took = t0.elapsed();
    assert_eq!(seen, [0, 1, 2]);
    // 3 s of audio, plus the stream startups; well under the 6 s it would take with a stall
    assert!(took > Duration::from_millis(2800) && took < Duration::from_secs(5), "{took:?}");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(e.status().queue_ended, 1, "running off the end is reported once");
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_double_speed_moves_twice_as_fast() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    let song = std::env::temp_dir().join(format!("player-speed-{}.flac", std::process::id()));
    let pcm: Vec<f32> = (0..8 * 44_100).flat_map(|i| [(i as f32 * 0.06).sin() * 0.1; 2]).collect();
    encode_pcm(&pcm, 44_100, &Tags::default(), &song, EncodeFormat::Flac).unwrap();
    let e = Engine::new();
    e.send(Cmd::Queue(vec![song.clone()], 0));
    std::thread::sleep(Duration::from_millis(300));
    e.send(Cmd::SetSpeed { tempo: 2.0, pitch: 0.0 });
    std::thread::sleep(Duration::from_millis(200));
    let a = e.status();
    std::thread::sleep(Duration::from_millis(1000));
    let b = e.status();
    assert_eq!(b.tempo, 2.0);
    let moved = b.pos_ms - a.pos_ms;
    assert!((1700..2300).contains(&moved), "moved {moved} ms in 1 s");
    e.send(Cmd::SetSpeed { tempo: 1.0, pitch: 0.0 });
    std::thread::sleep(Duration::from_millis(200));
    let c = e.status();
    std::thread::sleep(Duration::from_millis(500));
    let moved = e.status().pos_ms - c.pos_ms;
    assert!((400..650).contains(&moved), "back to normal: {moved} ms");
    e.send(Cmd::Stop);
    std::thread::sleep(Duration::from_millis(200));
    let _ = std::fs::remove_file(&song);
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_longer_pause_fade_takes_longer() {
    let e = Engine::new();
    e.send(Cmd::SetPauseFadeMs(800));
    e.send(Cmd::Queue(vec![fx("a-44k.flac")], 0));
    std::thread::sleep(Duration::from_millis(500));
    e.send(Cmd::Pause);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(e.status().state, State::Playing, "still fading");
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(e.status().state, State::Paused);
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_pause_freezes_position_and_skips_work() {
    let e = Engine::new();
    e.send(Cmd::Queue(vec![fx("a-44k.flac"), fx("c-48k.mp3")], 0));
    std::thread::sleep(Duration::from_millis(400));
    e.send(Cmd::Pause);
    std::thread::sleep(Duration::from_millis(350)); // the 150 ms fade-out plays first
    let p = e.status();
    assert_eq!(p.state, State::Paused);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(e.status().pos_ms, p.pos_ms);
    // resume continues from where the fade ended, not from the audio decoded past it
    e.send(Cmd::Play);
    std::thread::sleep(Duration::from_millis(150));
    let r = e.status();
    assert_eq!(r.state, State::Playing);
    assert!(r.pos_ms >= p.pos_ms && r.pos_ms < p.pos_ms + 400, "paused at {} resumed at {}", p.pos_ms, r.pos_ms);
    e.send(Cmd::Pause);
    std::thread::sleep(Duration::from_millis(350));
    e.send(Cmd::Next);
    let s = e.wait(e.status().seq, Duration::from_secs(2));
    assert_eq!((s.index, s.state, s.tags.title.as_str()), (1, State::Playing, "Tone C"));
    e.send(Cmd::Seek(900));
    std::thread::sleep(Duration::from_millis(50));
    assert!(e.status().pos_ms >= 900);
    e.send(Cmd::Prev);
    let s = e.wait(e.status().seq, Duration::from_secs(2));
    // in the first 3 s, Prev goes to the track before
    assert_eq!(s.index, 0);
    e.send(Cmd::Stop);
    assert_eq!(e.wait(s.seq, Duration::from_secs(2)).state, State::Stopped);
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_manual_skip_blends_into_the_next_track() {
    let e = Engine::new();
    e.send(Cmd::SetCrossfadeMs(500));
    e.send(Cmd::Queue(vec![fx("a-44k.flac"), fx("b-44k.flac")], 0));
    std::thread::sleep(Duration::from_millis(300));
    e.send(Cmd::Next);
    std::thread::sleep(Duration::from_millis(100));
    let s = e.status();
    assert_eq!((s.index, s.state), (1, State::Playing));
    assert!(s.error.is_empty(), "{}", s.error);
    assert!(s.pos_ms < 300, "the new track starts at its beginning: {}", s.pos_ms);
    e.send(Cmd::Stop);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.status().state, State::Stopped);
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_move_reorders_and_keeps_the_playing_track() {
    let e = Engine::new();
    let (a, b, c) = (fx("a-44k.flac"), fx("b-44k.flac"), fx("c-48k.mp3"));
    e.send(Cmd::Queue(vec![a.clone(), b.clone(), c.clone()], 1));
    let mut seq = 0;
    while e.wait(seq, Duration::from_secs(5)).state != State::Playing {
        seq = e.status().seq;
    }
    e.send(Cmd::Move { from: 1, to: 0 }); // the playing track moves up
    e.send(Cmd::Move { from: 2, to: 1 }); // a later one moves above another
    let want = vec![b, c, a];
    let s = loop {
        let s = e.wait(seq, Duration::from_secs(5));
        assert!(s.seq != seq, "engine stalled with {:?}", e.queue());
        seq = s.seq;
        if e.queue() == want {
            break s;
        }
    };
    assert_eq!(s.index, 0, "the playing track's new place");
    assert_eq!(s.state, State::Playing, "kept playing");
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_silence_between_tracks() {
    // two 1 s tracks, 1 s of silence asked between them
    let root = std::env::temp_dir().join(format!("player-gap-{}", std::process::id()));
    let (x, y) = (root.join("x/a.flac"), root.join("y/b.flac"));
    for (src, dst) in [("a-44k.flac", &x), ("b-44k.flac", &y)] {
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::copy(fx(src), dst).unwrap();
    }
    let e = Engine::new();
    e.send(Cmd::SetGapMs(1000));
    e.send(Cmd::Queue(vec![x, y], 0));
    let mut seq = 0;
    let mut started = None;
    let second = loop {
        let s = e.wait(seq, Duration::from_secs(5));
        assert!(s.seq != seq, "engine stalled");
        seq = s.seq;
        if s.state == State::Playing && started.is_none() {
            started = Some(std::time::Instant::now());
        }
        if s.index == 1 {
            break started.unwrap().elapsed();
        }
    };
    std::fs::remove_dir_all(&root).ok();
    assert!(second >= Duration::from_millis(1800), "track 2 began {second:?} in: the 1 s track plus the 1 s gap");
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_restores_the_previous_queue() {
    let e = Engine::new();
    let settle = || std::thread::sleep(Duration::from_millis(150));
    e.send(Cmd::Queue(vec![fx("a-44k.flac")], 0));
    settle();
    assert!(!e.status().has_previous);
    e.send(Cmd::QueueMode { paths: vec![fx("b-44k.flac"), fx("c-48k.mp3")], index: 1, album: false });
    settle();
    assert!(e.status().has_previous);
    e.send(Cmd::RestorePrevious);
    settle();
    assert_eq!(e.queue(), vec![fx("a-44k.flac")]);
    e.send(Cmd::RestorePrevious); // and back again, at the song it was on
    settle();
    assert_eq!((e.queue().len(), e.status().index), (2, 1));
    e.send(Cmd::Queue(Vec::new(), 0)); // Clear can be undone too
    settle();
    e.send(Cmd::RestorePrevious);
    settle();
    assert_eq!(e.queue().len(), 2);
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_repeat_n_times_then_moves_on() {
    let e = Engine::new();
    e.send(Cmd::Queue(vec![fx("a-44k.flac"), fx("b-44k.flac")], 0));
    e.send(Cmd::RepeatTimes(1));
    let t0 = std::time::Instant::now();
    let mut seq = 0;
    let at_b = loop {
        let s = e.wait(seq, Duration::from_secs(5));
        assert!(s.seq != seq, "engine stalled");
        seq = s.seq;
        if s.index == 1 {
            break t0.elapsed();
        }
    };
    assert!(at_b > Duration::from_millis(1800), "song A played twice before B: {at_b:?}");
    assert_eq!(e.status().repeat_left, 0);
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_sleep_timer_after_two_songs() {
    let e = Engine::new();
    e.send(Cmd::Queue(vec![fx("a-44k.flac"), fx("b-44k.flac"), fx("c-48k.mp3")], 0));
    e.send(Cmd::StopAfterSongs(2));
    let mut seq = 0;
    let mut seen = Vec::new();
    loop {
        let s = e.wait(seq, Duration::from_secs(5));
        assert!(s.seq != seq, "engine stalled");
        seq = s.seq;
        if seen.last() != Some(&s.index) && s.state == State::Playing {
            seen.push(s.index);
        }
        if s.state == State::Stopped && !seen.is_empty() {
            break;
        }
    }
    assert_eq!(seen, [0, 1], "stopped after two songs");
    assert_eq!(e.status().stop_after_songs, 0);
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_end_marker_moves_on_early() {
    let e = Engine::new();
    e.send(Cmd::Queue(vec![fx("a-44k.flac"), fx("b-44k.flac")], 0));
    let mut seq = 0;
    while e.wait(seq, Duration::from_secs(5)).state != State::Playing {
        seq = e.status().seq;
    }
    let t0 = std::time::Instant::now();
    e.send(Cmd::SetMarks { path: fx("a-44k.flac").to_string_lossy().into(), start: 0, end: 400 });
    let at_b = loop {
        let s = e.wait(seq, Duration::from_secs(5));
        assert!(s.seq != seq, "engine stalled");
        seq = s.seq;
        if s.index == 1 {
            break t0.elapsed();
        }
    };
    assert!(at_b < Duration::from_millis(800), "B started at the 400 ms marker, not A's 1 s end: {at_b:?}");
}

/// A crossfade longer than the song: half of it still plays before the next one comes in.
#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_long_crossfade_leaves_half_of_a_short_song() {
    let dir = std::env::temp_dir().join("snowbeat-short-crossfade"); // songs of one folder don't crossfade
    std::fs::create_dir_all(&dir).unwrap();
    let other = dir.join("b.flac");
    std::fs::copy(fx("b-44k.flac"), &other).unwrap();
    let e = Engine::new();
    e.send(Cmd::SetCrossfadeMs(4_000));
    e.send(Cmd::Queue(vec![fx("a-44k.flac"), other], 0)); // 1 s each
    let (mut last, t0) = (0, std::time::Instant::now());
    while e.status().index == 0 && t0.elapsed() < Duration::from_secs(5) {
        last = e.status().pos_ms.max(last);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(e.status().index, 1);
    let _ = std::fs::remove_dir_all(dir);
    assert!((400..700).contains(&last), "{last} ms");
}

/// Repeat one with markers: each time round plays from the start marker, whether the end marker or the file ends it, also
/// with a crossfade.
#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_repeat_keeps_both_markers() {
    let path = fx("a-44k.flac"); // 1 s
    for (end, fade) in [(700, 0), (0, 0), (0, 200)] {
        let e = Engine::new();
        e.send(Cmd::SetCrossfadeMs(fade));
        e.send(Cmd::SetRepeat(player_core::engine::Repeat::One));
        e.send(Cmd::Queue(vec![path.clone()], 0));
        e.send(Cmd::Seek(400));
        e.send(Cmd::SetMarks { path: path.to_string_lossy().into(), start: 400, end });
        std::thread::sleep(Duration::from_millis(300));
        let (mut rounds, mut last, mut late) = (0, 0, 0);
        let t0 = std::time::Instant::now();
        while t0.elapsed() < Duration::from_millis(2_500) {
            let s = e.status();
            assert!(s.state == State::Playing && s.pos_ms >= 400 && (end == 0 || s.pos_ms < end + 200), "{end} {fade}: {}", s.pos_ms);
            late = late.max(if end > 0 { s.pos_ms.saturating_sub(end) } else { 0 });
            rounds += u32::from(s.pos_ms + 100 < last);
            last = s.pos_ms;
            std::thread::sleep(Duration::from_millis(10));
        }
        println!("end {end}, fade {fade}: {rounds} rounds, end marker {late} ms late at most");
        assert!(rounds >= 3, "{end} {fade}: {rounds} rounds");
    }
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_ab_loop_keeps_playing_between_a_and_b() {
    let e = Engine::new();
    e.send(Cmd::Queue(vec![fx("a-44k.flac")], 0)); // 1 s: it would end well inside the wait below
    let mut seq = 0;
    while e.wait(seq, Duration::from_secs(5)).state != State::Playing {
        seq = e.status().seq;
    }
    e.send(Cmd::SetAbLoop(Some((200, 600))));
    std::thread::sleep(Duration::from_millis(1500));
    let s = e.status();
    assert_eq!(s.state, State::Playing, "still looping");
    assert!((150..700).contains(&s.pos_ms), "inside the loop: {}", s.pos_ms);
    e.send(Cmd::SetAbLoop(None));
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(e.status().state, State::Stopped, "loop off: plays to the end");
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_sleep_timer_end_of_track_stops_there() {
    let e = Engine::new();
    e.send(Cmd::Queue(vec![fx("a-44k.flac"), fx("b-44k.flac")], 0));
    e.send(Cmd::StopAfterCurrent(true));
    let mut seq = 0;
    let s = loop {
        let s = e.wait(seq, Duration::from_secs(5));
        assert!(s.seq != seq, "engine stalled");
        seq = s.seq;
        assert_eq!(s.index, 0, "never moves on to the next track");
        if s.state == State::Stopped && s.dur_ms > 0 {
            break s;
        }
    };
    assert!(!s.stop_after_current, "used up by the stop");
    assert_eq!(s.queue_ended, 0, "a sleep-timer stop is not the queue running out");
}

/// 0.5 s silence, 0.5 s tone, 0.5 s silence: with skip silence on only the tone plays.
#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_skip_silence_trims_both_ends() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    let rate = 44_100u32;
    let half = rate as usize / 2;
    let mut pcm = vec![0.0f32; half * 2];
    pcm.extend((0..half).flat_map(|i| {
        let x = (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.3;
        [x, x]
    }));
    pcm.extend(vec![0.0f32; half * 2]);
    let wav = std::env::temp_dir().join(format!("player-core-quiet-{}.wav", std::process::id()));
    encode_pcm(&pcm, rate, &Tags::default(), &wav, EncodeFormat::Wav16).unwrap();
    let play = |skip: bool| {
        let e = Engine::new();
        e.send(Cmd::SetSkipSilence(skip));
        e.send(Cmd::Queue(vec![wav.clone()], 0));
        let t0 = Instant::now();
        let mut seq = 0;
        let mut started = false;
        loop {
            let s = e.wait(seq, Duration::from_secs(5));
            assert!(s.seq != seq, "engine stalled");
            seq = s.seq;
            started |= s.state == State::Playing;
            if started && s.state == State::Stopped {
                return t0.elapsed();
            }
        }
    };
    let (full, trimmed) = (play(false), play(true));
    let _ = std::fs::remove_file(&wav);
    assert!(full > Duration::from_millis(1300), "{full:?}");
    assert!(trimmed < full - Duration::from_millis(700), "full {full:?}, trimmed {trimmed:?}");
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_play_next_keeps_tap_order_restore_and_clear() {
    let e = Engine::new();
    e.send(Cmd::Queue(vec![fx("a-44k.flac")], 0));
    for f in ["b-44k.flac", "c-48k.mp3"] {
        e.send(Cmd::Enqueue { path: fx(f), play_next: true });
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(e.queue(), vec![fx("a-44k.flac"), fx("b-44k.flac"), fx("c-48k.mp3")], "two play-next taps, in tap order");
    // no duplicates: adding a queued song moves it; the playing song stays where it is
    e.send(Cmd::Enqueue { path: fx("b-44k.flac"), play_next: false });
    e.send(Cmd::Enqueue { path: fx("a-44k.flac"), play_next: false });
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(e.queue(), vec![fx("a-44k.flac"), fx("c-48k.mp3"), fx("b-44k.flac")], "b moved to the end, a untouched");
    // a late startup restore must not replace the queue already playing
    e.send(Cmd::RestoreSession { paths: vec![fx("c-48k.mp3")], index: 0, pos_ms: 0 });
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(e.queue().len(), 3);
    // the queue's Clear button
    e.send(Cmd::Queue(Vec::new(), 0));
    std::thread::sleep(Duration::from_millis(100));
    assert!(e.queue().is_empty());
    assert_eq!(e.status().state, State::Stopped);
}


#[test]
fn roundtrip_all_encoders_and_transcode_chain() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm, transcode_file};

    let dir = std::env::temp_dir().join(format!("player-core-enc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 0.35s stereo 440 Hz (L) + 660 Hz (R) test wave at 44.1 kHz (non-multiple of 4096/960 to test partial tail frames)
    let rate = 44_100u32;
    let n_frames = 15_435usize;
    let mut pcm = Vec::with_capacity(n_frames * 2);
    for i in 0..n_frames {
        let t = i as f32 / rate as f32;
        let l = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.65;
        let r = (2.0 * std::f32::consts::PI * 660.0 * t).sin() * 0.55;
        pcm.push(l);
        pcm.push(r);
    }

    let tags = Tags {
        title: "Glacier Drift".into(),
        artist: "Snowbeat DSP".into(),
        album: "Codec Suite".into(),
        album_artist: "Snowbeat DSP".into(),
        genre: "Ambient".into(),
        composer: "Ice Quartet".into(),
        year: 2026,
        track: 7,
        ..Tags::default()
    };

    let collect_all = |path: &Path, verify: bool| -> (u32, Option<u64>, Tags, Vec<f32>, Option<bool>) {
        let mut d = Decoder::open_with(path, verify).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
        let r = d.rate;
        let fr = d.frames;
        let tg = d.tags.clone();
        let mut out = Vec::new();
        while let Some(b) = d.next() {
            out.extend_from_slice(&b);
        }
        let ver = d.verify();
        (r, fr, tg, out, ver)
    };

    // 1. Lossless M4A (ALAC): verify real compression (< 60% of raw 16-bit size) AND 100% bit-exact 16-bit samples + MP4 ilst tags
    let m4a = dir.join("test.m4a");
    encode_pcm(&pcm, rate, &tags, &m4a, EncodeFormat::M4aAlac).unwrap();
    let m4a_len = std::fs::metadata(&m4a).unwrap().len();
    assert!(m4a_len < (n_frames as u64 * 4) * 3 / 4, "ALAC should compress sine wave: {m4a_len} bytes");
    let (r, fr, tg, dec_m4a, _) = collect_all(&m4a, false);
    assert_eq!((r, fr), (rate, Some(n_frames as u64)));
    assert_eq!((tg.title.as_str(), tg.artist.as_str(), tg.album.as_str(), tg.track), ("Glacier Drift", "Snowbeat DSP", "Codec Suite", 7));
    assert_eq!(tg.composer, "Ice Quartet");
    assert_eq!(dec_m4a.len(), pcm.len());
    for (i, (&orig, &got)) in pcm.iter().zip(&dec_m4a).enumerate() {
        let q_orig = (orig * 32_767.0).round() / 32_768.0;
        assert!((q_orig - got).abs() < 1e-4, "ALAC sample {i} mismatch: {q_orig} vs {got}");
    }

    // 2. Lossless FLAC: verify MD5 checksum (`verify_ok == Some(true)`), Vorbis tags, and exact sample count
    let flac = dir.join("test.flac");
    encode_pcm(&pcm, rate, &tags, &flac, EncodeFormat::Flac).unwrap();
    let (r, fr, tg, dec_flac, ver) = collect_all(&flac, true);
    assert_eq!((r, fr, ver), (rate, Some(n_frames as u64), Some(true)));
    assert_eq!((tg.title.as_str(), tg.artist.as_str(), tg.year), ("Glacier Drift", "Snowbeat DSP", 2026));
    assert_eq!(tg.composer, "Ice Quartet");
    assert_eq!(dec_flac.len(), pcm.len());

    // 3. Lossless True Audio (`.tta`): verify 100% bit-exact 16-bit round-trip + ID3v2.3 tags + seek
    let tta = dir.join("test.tta");
    encode_pcm(&pcm, rate, &tags, &tta, EncodeFormat::Tta).unwrap();
    let (r, fr, tg, dec_tta, _) = collect_all(&tta, false);
    assert_eq!((r, fr), (rate, Some(n_frames as u64)));
    assert_eq!((tg.title.as_str(), tg.artist.as_str(), tg.album.as_str()), ("Glacier Drift", "Snowbeat DSP", "Codec Suite"));
    assert_eq!(tg.composer, "Ice Quartet");
    assert_eq!(dec_tta.len(), pcm.len());
    for (i, (&orig, &got)) in pcm.iter().zip(&dec_tta).enumerate() {
        let q_orig = (orig * 32_767.0).round() / 32_768.0;
        assert!((q_orig - got).abs() < 1e-4, "TTA sample {i} mismatch: {q_orig} vs {got}");
    }

    // 4. WAV 16-bit, WAV 24-bit, WAV 32-bit Float, and AIFF 16-bit
    for (name, fmt) in [
        ("w16.wav", EncodeFormat::Wav16),
        ("w24.wav", EncodeFormat::Wav24),
        ("w32f.wav", EncodeFormat::Wav32Float),
        ("a16.aiff", EncodeFormat::Aiff16),
    ] {
        let p = dir.join(name);
        encode_pcm(&pcm, rate, &tags, &p, fmt).unwrap();
        let (r, fr, _tg, dec_out, _) = collect_all(&p, false);
        assert_eq!((r, fr, dec_out.len()), (rate, Some(n_frames as u64), pcm.len()), "format {name}");
        let max_err = pcm.iter().zip(&dec_out).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(max_err < 2e-4, "{name} max error {max_err}");
    }

    // 5. MP3 (320 kbps + 192 kbps): verify ID3v2.3 tags, exact gapless length, and RMS signal energy
    for kbps in [320, 192] {
        let mp3 = dir.join(format!("test_{kbps}.mp3"));
        encode_pcm(&pcm, rate, &tags, &mp3, EncodeFormat::Mp3 { kbps }).unwrap();
        let (r, _fr, tg, dec_mp3, _) = collect_all(&mp3, false);
        assert_eq!(r, rate);
        assert_eq!((tg.title.as_str(), tg.artist.as_str(), tg.track), ("Glacier Drift", "Snowbeat DSP", 7));
        assert_eq!(tg.composer, "Ice Quartet");
        let got_frames = dec_mp3.len() / 2;
        assert_eq!(got_frames, n_frames, "MP3 frames");
        let rms: f32 = (dec_mp3.iter().map(|s| s * s).sum::<f32>() / dec_mp3.len() as f32).sqrt();
        assert!(rms > 0.30 && rms < 0.55, "MP3 RMS {rms}");
    }

    // 6. Ogg Opus (`.opus` & `.ogg`) + Apple CAF Opus (`.caf`): resampled 44.1 -> 48 kHz with exact duration & tags
    let expected_48k = ((n_frames as u64 * 48_000).div_ceil(rate as u64)) as usize;
    for (name, fmt, has_tags) in [
        ("test.opus", EncodeFormat::Opus { kbps: 192 }, true),
        ("test.ogg", EncodeFormat::OggOpus { kbps: 192 }, true),
        ("test.caf", EncodeFormat::CafOpus { kbps: 192 }, false),
    ] {
        let p = dir.join(name);
        encode_pcm(&pcm, rate, &tags, &p, fmt).unwrap();
        let (r, fr, tg, dec_op, _) = collect_all(&p, false);
        assert_eq!(r, 48_000);
        assert_eq!(fr, Some(expected_48k as u64), "{name} exact Opus duration");
        assert_eq!(dec_op.len() / 2, expected_48k, "{name} gapless trimmed Opus sample count");
        if has_tags {
            assert_eq!((tg.title.as_str(), tg.artist.as_str()), ("Glacier Drift", "Snowbeat DSP"));
            assert_eq!(tg.composer, "Ice Quartet");
        }
        let rms: f32 = (dec_op.iter().map(|s| s * s).sum::<f32>() / dec_op.len() as f32).sqrt();
        assert!(rms > 0.28 && rms < 0.55, "{name} RMS {rms}");
    }

    // 7. End-to-end transcode chain: M4A (ALAC) -> Opus -> FLAC
    let hopped_opus = dir.join("hopped.opus");
    let mut last_prog = 0.0f32;
    transcode_file(&m4a, &hopped_opus, EncodeFormat::Opus { kbps: 192 }, Some(&|p| assert!((0.0..=1.0).contains(&p))))
        .unwrap();
    let hopped_flac = dir.join("hopped.flac");
    let prog_cell = std::cell::Cell::new(0.0f32);
    transcode_file(&hopped_opus, &hopped_flac, EncodeFormat::Flac, Some(&|p| prog_cell.set(p))).unwrap();
    last_prog = last_prog.max(prog_cell.get());
    assert!((last_prog - 1.0).abs() < 1e-5);
    let mut d_hop = Decoder::open_with(&hopped_flac, true).unwrap();
    assert_eq!(d_hop.tags.title, "Glacier Drift");
    assert_eq!(frames(&mut d_hop), expected_48k);
    assert_eq!(d_hop.verify(), Some(true));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn custom_decoders_dsf_dsdiff_rf64_ulaw_and_playlists() {
    use std::collections::HashMap;
    use player_core::decode::downmix_to_stereo;
    use player_core::library::{Library, SEP};
    use player_core::playlist::{parse_playlist, write_m3u8};

    let dir = std::env::temp_dir().join(format!("player-core-custom-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 1st-order 1-bit sigma-delta DSD64 modulator (2.8224 MHz -> 88.2 kHz PCM)
    let pcm_frames = 2048usize; // 2 DSF blocks of 4096 bytes per channel = 8192 DSD bytes = 65536 bits = 2048 PCM frames
    let dsd_bytes_per_ch = pcm_frames * 4;
    let mut dsd_l_lsb = vec![0u8; dsd_bytes_per_ch];
    let mut dsd_r_lsb = vec![0u8; dsd_bytes_per_ch];
    let (mut err_l, mut err_r) = (0.0f64, 0.0f64);
    for b_idx in 0..dsd_bytes_per_ch {
        let mut bl = 0u8;
        let mut br = 0u8;
        for bit in 0..8 {
            let sample_i = b_idx * 8 + bit;
            let t = sample_i as f64 / 2_822_400.0;
            let in_l = (2.0 * std::f64::consts::PI * 1000.0 * t).sin() * 0.5;
            let in_r = (2.0 * std::f64::consts::PI * 500.0 * t).sin() * 0.5;
            let ql = if in_l >= err_l { 1.0 } else { -1.0 };
            err_l += ql - in_l;
            if ql > 0.0 {
                bl |= 1 << bit;
            }
            let qr = if in_r >= err_r { 1.0 } else { -1.0 };
            err_r += qr - in_r;
            if qr > 0.0 {
                br |= 1 << bit;
            }
        }
        dsd_l_lsb[b_idx] = bl;
        dsd_r_lsb[b_idx] = br;
    }

    // Build synthetic Sony DSF (`.dsf`) with block_size = 4096
    let dsf_path = dir.join("sacd.dsf");
    {
        let block_sz = 4096usize;
        let data_chunk_sz = (12 + dsd_bytes_per_ch * 2) as u64;
        let total_sz = 28 + 52 + data_chunk_sz;
        let mut buf = Vec::with_capacity(total_sz as usize);
        buf.extend_from_slice(b"DSD ");
        buf.extend_from_slice(&28u64.to_le_bytes());
        buf.extend_from_slice(&total_sz.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes()); // no ID3 ptr
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&52u64.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes()); // fmt version
        buf.extend_from_slice(&0u32.to_le_bytes()); // format id = DSD raw
        buf.extend_from_slice(&2u32.to_le_bytes()); // channel type = stereo
        buf.extend_from_slice(&2u32.to_le_bytes()); // channels = 2
        buf.extend_from_slice(&2_822_400u32.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes()); // LSB-first
        buf.extend_from_slice(&((pcm_frames as u64) * 32).to_le_bytes());
        buf.extend_from_slice(&(block_sz as u32).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_chunk_sz.to_le_bytes());
        for blk in 0..(dsd_bytes_per_ch / block_sz) {
            let s = blk * block_sz;
            buf.extend_from_slice(&dsd_l_lsb[s..s + block_sz]);
            buf.extend_from_slice(&dsd_r_lsb[s..s + block_sz]);
        }
        std::fs::write(&dsf_path, &buf).unwrap();
    }
    let mut d_dsf = Decoder::open(&dsf_path).unwrap();
    assert_eq!((d_dsf.rate, d_dsf.frames), (88_200, Some(pcm_frames as u64)));
    let mut dsf_pcm = Vec::new();
    while let Some(b) = d_dsf.next() {
        dsf_pcm.extend_from_slice(&b);
    }
    assert_eq!(dsf_pcm.len(), pcm_frames * 2);
    // the noise DSD has above hearing isn't folded into it: what's left beside the tone, below 20 kHz, is far down
    let left: Vec<f32> = dsf_pcm.iter().step_by(2).skip(200).take(1764).copied().collect(); // 20 cycles of 1 kHz
    let bin = |hz: f64| {
        let (mut a, mut b) = (0.0, 0.0);
        for (i, x) in left.iter().enumerate() {
            let w = std::f64::consts::TAU * hz * i as f64 / 88_200.0;
            (a, b) = (a + *x as f64 * w.cos(), b + *x as f64 * w.sin());
        }
        (a * a + b * b).sqrt() / 882.0
    };
    let noise = (1..400).filter(|k| !(18..23).contains(k)).map(|k| bin(k as f64 * 50.0).powi(2)).sum::<f64>().sqrt();
    println!("DSD: tone {:.3}, noise below 20 kHz {:.1} dB under it", bin(1000.0), 20.0 * (bin(1000.0) / noise).log10());
    assert!(noise < bin(1000.0) / 100.0, "{noise}");
    // Skip the FIR's warmup and confirm clean reconstructed 1 kHz sine energy
    let dsf_rms = (dsf_pcm[128..].iter().map(|s| s * s).sum::<f32>() / (dsf_pcm.len() - 128) as f32).sqrt();
    assert!(dsf_rms > 0.35 && dsf_rms < 0.70, "DSF decimated RMS {dsf_rms}");

    // Build synthetic Philips DSDIFF (`.dff`, MSB-first byte-interleaved)
    let dff_path = dir.join("sacd.dff");
    {
        let mut prop = Vec::new();
        prop.extend_from_slice(b"SND ");
        prop.extend_from_slice(b"FS  ");
        prop.extend_from_slice(&4u64.to_be_bytes());
        prop.extend_from_slice(&2_822_400u32.to_be_bytes());
        prop.extend_from_slice(b"CHNL");
        prop.extend_from_slice(&10u64.to_be_bytes());
        prop.extend_from_slice(&2u16.to_be_bytes());
        prop.extend_from_slice(b"SLFTSRGT");
        prop.extend_from_slice(b"CMPR");
        prop.extend_from_slice(&4u64.to_be_bytes());
        prop.extend_from_slice(b"DSD ");

        let mut dsd_interleaved = Vec::with_capacity(dsd_bytes_per_ch * 2);
        for i in 0..dsd_bytes_per_ch {
            dsd_interleaved.push(dsd_l_lsb[i].reverse_bits());
            dsd_interleaved.push(dsd_r_lsb[i].reverse_bits());
        }

        let frm8_payload = 4 + (12 + prop.len()) + (12 + dsd_interleaved.len());
        let mut buf = Vec::with_capacity(12 + frm8_payload);
        buf.extend_from_slice(b"FRM8");
        buf.extend_from_slice(&(frm8_payload as u64).to_be_bytes());
        buf.extend_from_slice(b"DSD ");
        buf.extend_from_slice(b"PROP");
        buf.extend_from_slice(&(prop.len() as u64).to_be_bytes());
        buf.extend_from_slice(&prop);
        buf.extend_from_slice(b"DSD ");
        buf.extend_from_slice(&(dsd_interleaved.len() as u64).to_be_bytes());
        buf.extend_from_slice(&dsd_interleaved);
        std::fs::write(&dff_path, &buf).unwrap();
    }
    let mut d_dff = Decoder::open(&dff_path).unwrap();
    assert_eq!((d_dff.rate, d_dff.frames), (88_200, Some(pcm_frames as u64)));
    assert_eq!(frames(&mut d_dff), pcm_frames);

    // Build synthetic RF64 64-bit Wave (`.rf64`) with `0xFFFF_FFFF` sizes resolved from `ds64`
    let rf64_path = dir.join("broadcast.rf64");
    {
        let n_rf_frames = 1000u64;
        let data_bytes = n_rf_frames * 4;
        let mut buf = Vec::new();
        buf.extend_from_slice(b"RF64");
        buf.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"ds64");
        buf.extend_from_slice(&28u32.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes()); // riffSize64
        buf.extend_from_slice(&data_bytes.to_le_bytes()); // dataSize64
        buf.extend_from_slice(&n_rf_frames.to_le_bytes()); // sampleCount64
        buf.extend_from_slice(&0u32.to_le_bytes()); // table entries = 0
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
        buf.extend_from_slice(&2u16.to_le_bytes()); // stereo
        buf.extend_from_slice(&48_000u32.to_le_bytes());
        buf.extend_from_slice(&192_000u32.to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        for i in 0..n_rf_frames {
            let v = ((i as f32 * 0.1).sin() * 12_000.0) as i16;
            buf.extend_from_slice(&v.to_le_bytes());
            buf.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(&rf64_path, &buf).unwrap();
    }
    let mut d_rf = Decoder::open(&rf64_path).unwrap();
    assert_eq!((d_rf.rate, d_rf.frames), (48_000, Some(1000)));
    assert_eq!(frames(&mut d_rf), 1000);

    // Build synthetic G.711 µ-law WAV (`0x0007`)
    let ulaw_path = dir.join("voice.wav");
    {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&536u32.to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&0x0007u16.to_le_bytes()); // u-law
        buf.extend_from_slice(&1u16.to_le_bytes()); // mono
        buf.extend_from_slice(&8_000u32.to_le_bytes());
        buf.extend_from_slice(&8_000u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&8u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&500u32.to_le_bytes());
        buf.extend(std::iter::repeat_n(0x9Fu8, 500));
        std::fs::write(&ulaw_path, &buf).unwrap();
    }
    let mut d_ul = Decoder::open(&ulaw_path).unwrap();
    assert_eq!((d_ul.rate, d_ul.frames), (8_000, Some(500)));
    assert_eq!(frames(&mut d_ul), 500);

    // Surround 5.1 -> stereo ITU-R BS.775 downmix sanity check (never clips full-scale 5.1 input)
    let six_ch = [0.9f32, 0.9, 0.9, 0.5, 0.9, 0.9];
    let stereo = downmix_to_stereo(&six_ch, 6);
    assert_eq!(stereo.len(), 2);
    assert!(stereo[0].abs() <= 1.0 && stereo[1].abs() <= 1.0);

    // Playlists (`.m3u8`, `.pls`, `.xspf`) + SQLite library indexing
    let m3u_path = dir.join("favorites.m3u8");
    write_m3u8(
        &m3u_path,
        &[
            (dsf_path.clone(), "SACD DSF".into(), "Sony".into(), 23),
            (rf64_path.clone(), "Broadcast".into(), "EBU".into(), 20),
        ],
    )
    .unwrap();
    let pls_path = dir.join("radio.pls");
    std::fs::write(
        &pls_path,
        "[playlist]\nFile2=C:\\OldPC\\Music\\broadcast.rf64\nFile1=sacd.dsf\nNumberOfEntries=2\n",
    )
    .unwrap();
    let xspf_path = dir.join("mix.xspf");
    std::fs::write(
        &xspf_path,
        "<?xml version=\"1.0\"?><playlist><trackList><track><location>file:///mnt/pc/sacd.dff</location></track></trackList></playlist>",
    )
    .unwrap();

    let mut fallback_map = HashMap::new();
    fallback_map.insert("broadcast.rf64".into(), vec![rf64_path.to_string_lossy().into_owned()]);
    fallback_map.insert("sacd.dff".into(), vec![dff_path.to_string_lossy().into_owned()]);
    assert_eq!(parse_playlist(&m3u_path, &fallback_map).unwrap(), vec![dsf_path.clone(), rf64_path.clone()]);
    assert_eq!(parse_playlist(&pls_path, &fallback_map).unwrap(), vec![dsf_path.clone(), rf64_path.clone()]);
    assert_eq!(parse_playlist(&xspf_path, &fallback_map).unwrap(), vec![dff_path.clone()]);

    let db_path = dir.join("pl.sqlite");
    let mut lib = Library::open(&db_path).unwrap();
    lib.update(&dir).unwrap();
    assert_eq!(lib.count().unwrap(), 4);
    let pls_items = lib.children("playlists").unwrap();
    assert_eq!(pls_items.len(), 3);
    let fav_tracks = lib.tracks(&format!("playlist{SEP}{}", m3u_path.display())).unwrap();
    assert_eq!(fav_tracks.len(), 2);
    drop(lib);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn crossfade_mixer_and_streaming_resampler_are_smooth() {
    use player_core::engine::{StereoResampler, mix_crossfade_tail};

    // 1. Equal-power cosine crossfade from constant +0.6 outgoing into constant -0.6 incoming
    let mut tail = vec![0.6f32; 2000]; // 1000 stereo frames
    let mut incoming = vec![-0.6f32; 2400]; // 1200 stereo frames (200 extra frames)
    for s in &mut incoming[2000..] {
        *s = -0.25;
    }
    let leftover = mix_crossfade_tail(&mut tail, &incoming);
    assert_eq!(leftover.len(), 400);
    assert!((leftover[0] - (-0.25)).abs() < 1e-6);
    // Start of crossfade is dominated by outgoing (+0.6), end is dominated by incoming (-0.6), midpoint cancels smoothly ~0.0
    assert!(tail[0] > 0.59, "start {}", tail[0]);
    assert!(tail[1000].abs() < 0.01, "mid {}", tail[1000]);
    assert!(tail[1998] < -0.59, "end {}", tail[1998]);

    // 1b. "Out, then in": silent in the middle, the old song gone by half-way
    player_core::engine::CROSSFADE_STYLE.store(2, std::sync::atomic::Ordering::Relaxed);
    let mut tail = vec![0.6f32; 2000];
    mix_crossfade_tail(&mut tail, &[0.6f32; 2000]);
    player_core::engine::CROSSFADE_STYLE.store(0, std::sync::atomic::Ordering::Relaxed);
    assert!(tail[1000].abs() < 0.01, "dip mid {}", tail[1000]);
    assert!((tail[500] - 0.3).abs() < 0.01 && (tail[1500] - 0.3).abs() < 0.01, "{} {}", tail[500], tail[1500]);

    // 2. Multi-chunk 44.1 kHz -> 48 kHz streaming stereo resampling preserves frame count & continuity
    let mut rs = StereoResampler::new(44_100, 48_000);
    let mut total_out_frames = 0usize;
    let mut prev_l = 0.0f32;
    let mut max_step = 0.0f32;
    for chunk_idx in 0..10 {
        let mut chunk = Vec::with_capacity(4410 * 2);
        for f in 0..4410 {
            let global_f = chunk_idx * 4410 + f;
            let s = (2.0 * std::f32::consts::PI * 220.0 * global_f as f32 / 44_100.0).sin() * 0.5;
            chunk.push(s);
            chunk.push(-s);
        }
        let out = rs.process(&chunk);
        for frame in out.as_chunks::<2>().0 {
            if total_out_frames > 0 {
                max_step = max_step.max((frame[0] - prev_l).abs());
            }
            prev_l = frame[0];
            total_out_frames += 1;
        }
    }
    // 1.0 s of 44.1 kHz -> ~48,000 frames at 48 kHz (less the filter's 32 frames of lookahead), no chunk-boundary jumps
    assert!((48_000 - total_out_frames as i64) <= 36 && total_out_frames <= 48_002, "got {total_out_frames}");
    assert!(max_step < 0.025, "discontinuity step {max_step}");
}

#[test]
fn folder_art_found_and_preference_orders_it() {
    use player_core::decode::{FOLDER_ART_FIRST, art};
    use std::sync::atomic::Ordering;
    let dir = std::env::temp_dir().join(format!("player-art-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let song = dir.join("a.flac");
    std::fs::copy(fx("a-44k.flac"), &song).unwrap();
    std::fs::write(dir.join("cover.jpg"), b"folder-cover").unwrap();
    std::fs::write(dir.join("zzz.jpg"), b"other").unwrap();
    for folder_first in [false, true] {
        FOLDER_ART_FIRST.store(folder_first, Ordering::Relaxed);
        // the fixture has no embedded picture, so both orders land on cover.jpg (ranked above other images)
        assert_eq!(art(&song).as_deref(), Some(&b"folder-cover"[..]));
    }
    FOLDER_ART_FIRST.store(false, Ordering::Relaxed);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn hidden_folders_drop_out_of_the_library_and_come_back() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-skip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    for d in ["keep", "skip/deeper"] {
        std::fs::create_dir_all(m.join(d)).unwrap();
    }
    let pcm = vec![0.1f32; 44_100 * 2 * 40];
    for (f, t) in [("keep/a.flac", "A"), ("skip/b.flac", "B"), ("skip/deeper/c.flac", "C")] {
        encode_pcm(&pcm, 44_100, &Tags { title: t.into(), ..Tags::default() }, &m.join(f), EncodeFormat::Flac).unwrap();
    }
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    let titles = |lib: &Library| lib.tracks("all").unwrap().into_iter().map(|t| t.1).collect::<Vec<_>>();
    lib.update(&m).unwrap();
    assert_eq!(titles(&lib), ["A", "B", "C"]);

    lib.set_skip_dir(&m.join("skip"), true).unwrap();
    assert_eq!(lib.skip_dirs(), [m.join("skip")]);
    lib.update(&m).unwrap();
    assert_eq!(titles(&lib), ["A"], "the folder and its subfolders are gone");

    lib.set_skip_dir(&m.join("skip"), false).unwrap();
    assert!(lib.skip_dirs().is_empty());
    lib.update(&m).unwrap();
    assert_eq!(titles(&lib), ["A", "B", "C"]);
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn time_of_day_and_on_this_day_mixes() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-tod-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("m")).unwrap();
    let pcm = vec![0.1f32; 44_100 * 2 * 40];
    for t in ["Morning", "Evening", "Anniversary", "Other day"] {
        encode_pcm(&pcm, 44_100, &Tags { title: t.into(), ..Tags::default() }, &root.join(format!("m/{t}.flac")), EncodeFormat::Flac).unwrap();
    }
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&root.join("m")).unwrap();
    let p = |t: &str| root.join("m").join(format!("{t}.flac")).to_string_lossy().into_owned();
    let day = 86_400;
    let now = 1_781_524_800; // Mon 2026-06-15 12:00 UTC; plays below keep the same local offset (same season)
    for (t, at) in [("Morning", now - 5 * day), ("Evening", now - 5 * day + 6 * 3600), ("Anniversary", now - 365 * day), ("Other day", now - 360 * day)] {
        lib.record_outcome_at(&p(t), 200_000, 200_000, false, at).unwrap();
    }
    let titles = |node: &str| lib.tracks_at(node, now).unwrap().into_iter().map(|t| t.1).collect::<Vec<_>>();
    assert_eq!(titles("timeofday"), ["Morning", "Other day"], "weekdays at this hour; not 6 h later, not the Sunday");
    assert_eq!(titles("onthisday"), ["Anniversary"]);
    // played within half an hour of Morning (an hour later is too far)
    lib.record_outcome_at(&p("Evening"), 200_000, 200_000, false, now - 5 * day + 600).unwrap();
    lib.record_outcome_at(&p("Other day"), 200_000, 200_000, false, now - 5 * day + 3600).unwrap();
    assert_eq!(titles(&format!("with\u{1f}{}", p("Morning"))), ["Evening"]);
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn endless_mix_follows_without_the_seed() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-mixnext-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    let pcm = vec![0.1f32; 44_100 * 2 * 40];
    for t in ["One", "Two", "Three"] {
        let tags = Tags { title: t.into(), artist: "Band".into(), ..Tags::default() };
        encode_pcm(&pcm, 44_100, &tags, &m.join(format!("{t}.flac")), EncodeFormat::Flac).unwrap();
    }
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    let seed = m.join("One.flac").to_string_lossy().into_owned();
    let p = lib.play(&format!("mixnext\u{1f}{seed}")).unwrap().expect("a mix");
    assert_eq!(p.index, 0);
    assert_eq!(p.paths.len(), 2, "{:?}", p.paths);
    assert!(p.paths.iter().all(|x| x.to_string_lossy() != seed));
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn search_forgives_typos() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-typo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    let pcm = vec![0.1f32; 44_100 * 2 * 40];
    for (t, a) in [("Skyfall", "Adele"), ("Hello", "Adele"), ("Numb", "Linkin Park")] {
        let tags = Tags { title: t.into(), artist: a.into(), ..Tags::default() };
        encode_pcm(&pcm, 44_100, &tags, &m.join(format!("{t}.flac")), EncodeFormat::Flac).unwrap();
    }
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    let titles = |lib: &Library, q: &str| lib.tracks(&format!("search\u{1f}{q}")).unwrap().into_iter().map(|t| t.1).collect::<Vec<_>>();
    assert_eq!(titles(&lib, "adele sky"), ["Skyfall"], "exact words still work");
    assert_eq!(titles(&lib, "adlee skyfll"), ["Skyfall"]);
    assert_eq!(titles(&lib, "linkn"), ["Numb"]);
    assert!(titles(&lib, "zzzzzz").is_empty());
    // words from the lyrics tag find the song too
    let tags = Tags { title: "Untitled".into(), lyrics: "[00:01.00]Hold the line\n".into(), ..Tags::default() };
    encode_pcm(&pcm, 44_100, &tags, &m.join("lyr.flac"), EncodeFormat::Flac).unwrap();
    lib.update(&m).unwrap();
    assert_eq!(titles(&lib, "hold the line"), ["Untitled"]);
    let ly = player_core::lyrics::Lyrics::load(&m.join("lyr.flac")).expect("embedded lyrics");
    assert_eq!(ly.lines[0].text, "Hold the line");
    let items = lib.children("search\u{1f}lnkin park").unwrap();
    assert!(items.iter().any(|i| i.title == "Numb"), "{:?}", items.iter().map(|i| &i.title).collect::<Vec<_>>());
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn lyrics_load_from_an_lrc_beside_the_song() {
    use player_core::lyrics::Lyrics;
    let dir = std::env::temp_dir().join(format!("player-lrc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let song = dir.join("song.flac");
    std::fs::copy(fx("a-44k.flac"), &song).unwrap();
    assert_eq!(Lyrics::load(&song), None, "the fixture has no lyrics tag and no .lrc yet");
    std::fs::write(dir.join("song.lrc"), "[00:01.00]Hello\n[00:03.00]World\n").unwrap();
    let l = Lyrics::load(&song).expect("lyrics");
    assert!(l.synced);
    assert_eq!(l.current(2_000).map(|i| l.lines[i].text.as_str()), Some("Hello"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn edited_lyrics_are_kept_and_written_beside_the_song() {
    use player_core::library::Library;
    let dir = std::env::temp_dir().join(format!("player-lyedit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let song = dir.join("s.flac");
    std::fs::copy(fx("a-44k.flac"), &song).unwrap();
    let lib = Library::open(&dir.join("lib.sqlite")).unwrap();
    let p = song.to_string_lossy().into_owned();
    assert_eq!(lib.edited_lyrics(&p), None);
    assert!(lib.save_lyrics(&p, "[00:01.00]Edited").unwrap(), ".lrc written");
    assert_eq!(lib.edited_lyrics(&p).as_deref(), Some("[00:01.00]Edited"));
    assert_eq!(std::fs::read_to_string(dir.join("s.lrc")).unwrap(), "[00:01.00]Edited");
    lib.save_lyrics(&p, "  ").unwrap();
    assert_eq!(lib.edited_lyrics(&p), None, "clearing removes the edit");
    drop(lib);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn ratings_in_tags_become_likes_once() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-rated-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    let pcm: Vec<f32> = (0..44_100).map(|i| (i as f32 * 0.05).sin() * 0.2).collect();
    for (name, rating) in [("five", 5), ("one", 1), ("three", 3)] {
        let tags = Tags { title: name.into(), rating, ..Tags::default() };
        encode_pcm(&pcm, 44_100, &tags, &m.join(format!("{name}.flac")), EncodeFormat::Flac).unwrap();
    }
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    let s = |n: &str| lib.track_stats(&m.join(format!("{n}.flac")).to_string_lossy()).unwrap();
    assert_eq!((s("five").likes, s("five").dislikes), (1, 0));
    assert_eq!((s("one").likes, s("one").dislikes), (0, 1));
    assert_eq!((s("three").likes, s("three").dislikes), (0, 0));
    assert_eq!([lib.stars(&m.join("five.flac").to_string_lossy()), lib.stars(&m.join("three.flac").to_string_lossy())], [5, 3]);
    let three = m.join("three.flac").to_string_lossy().into_owned();
    lib.set_stars(&three, 4).unwrap();
    assert_eq!(lib.track_stats(&three).unwrap().likes, 1, "4 stars likes it too");
    let rated: Vec<String> = lib.tracks("rated").unwrap().into_iter().map(|t| t.1).collect();
    assert_eq!(rated, ["five", "three", "one"], "best first");
    assert_eq!(lib.links_for_path(&three).unwrap().stars, 4);
    let mut rated = lib.rated_songs().into_iter().map(|r| r.1).collect::<Vec<_>>();
    rated.sort();
    assert_eq!(rated, [1, 4, 5], "what \"Write star ratings into the files\" writes");
    // the user's own change sticks through a re-scan of the same file
    let five = m.join("five.flac").to_string_lossy().into_owned();
    lib.rate(&five, -1).unwrap();
    std::fs::write(m.join("five.flac"), std::fs::read(m.join("five.flac")).unwrap()).unwrap();
    lib.update(&m).unwrap();
    assert_eq!(lib.track_stats(&five).unwrap().likes, 1, "not liked a second time");
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn saved_queues_keep_their_place() {
    use player_core::library::Library;
    let dir = std::env::temp_dir().join(format!("player-savedq-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let lib = Library::open(&dir.join("lib.sqlite")).unwrap();
    let songs = vec![PathBuf::from("/m/a.flac"), PathBuf::from("/m/b.flac")];
    lib.save_queue("Commute", &songs, 1, 42_000).unwrap();
    lib.save_queue("Gym", &songs[..1], 0, 0).unwrap();
    assert_eq!(lib.load_queue("Commute"), Some((songs.clone(), 1, 42_000)));
    lib.save_queue("Commute", &songs, 0, 5).unwrap();
    assert_eq!(lib.load_queue("Commute").unwrap().2, 5, "re-saving updates the place");
    let mut names = lib.saved_queues();
    names.sort();
    assert_eq!(names, [("Commute".to_string(), 2), ("Gym".to_string(), 1)]);
    lib.delete_saved_queue("Gym").unwrap();
    assert_eq!(lib.load_queue("Gym"), None);
    drop(lib);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn multi_value_artists_and_genres_are_split() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::{Library, split_names};
    assert_eq!(split_names("A feat. B; C", false), ["A", "B", "C"]);
    assert_eq!(split_names("Rock/Pop, rock", true), ["Rock", "Pop"]);
    assert_eq!(split_names("AC/DC", false), ["AC/DC"], "a slash without spaces is part of the name");
    assert_eq!(split_names("", false), [""]);
    let root = std::env::temp_dir().join(format!("player-split-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    let pcm: Vec<f32> = (0..44_100).map(|i| (i as f32 * 0.05).sin() * 0.2).collect();
    let duet = Tags { title: "Duet".into(), artist: "Ann feat. Bob".into(), genre: "Rock/Pop".into(), ..Tags::default() };
    let solo = Tags { title: "Solo".into(), artist: "Bob".into(), genre: "Pop".into(), ..Tags::default() };
    encode_pcm(&pcm, 44_100, &duet, &m.join("duet.flac"), EncodeFormat::Flac).unwrap();
    encode_pcm(&pcm, 44_100, &solo, &m.join("solo.flac"), EncodeFormat::Flac).unwrap();
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    let titles = |items: Vec<player_core::library::Item>| items.into_iter().map(|i| i.title).collect::<Vec<_>>();
    assert_eq!(titles(lib.children("artists").unwrap()), ["Ann", "Bob"]);
    assert_eq!(titles(lib.children("genres").unwrap()), ["Pop", "Rock"]);
    let bob: Vec<String> = lib.tracks("artist_all\u{1f}Bob").unwrap().into_iter().map(|t| t.1).collect();
    assert_eq!(bob.len(), 2, "Bob's own song and the one he's featured on");
    assert_eq!(lib.tracks("genre\u{1f}Pop").unwrap().len(), 2);
    let links = lib.links_for_path(&m.join("duet.flac").to_string_lossy()).unwrap();
    assert_eq!(links.artist.unwrap().1, "Ann");
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn per_song_volume_is_stored_and_loaded() {
    use player_core::decode::{Decoder, GAIN_NOTES};
    use player_core::library::Library;
    let dir = std::env::temp_dir().join(format!("player-songvol-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let song = dir.join("s.flac");
    std::fs::copy(fx("a-44k.flac"), &song).unwrap();
    let p = song.to_string_lossy().into_owned();
    let lib = Library::open(&dir.join("lib.sqlite")).unwrap();
    lib.set_user_gain(&p, -3.0).unwrap();
    assert_eq!(Decoder::open(&song).unwrap().gain_note.user_db, -3.0, "the decoder sees it");
    GAIN_NOTES.lock().unwrap().remove(&song);
    let notes = lib.gain_notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].1.user_db, -3.0, "and it's saved for the next start");
    drop(lib);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn loudness_scan_measures_untagged_songs_once() {
    use player_core::decode::{Decoder, Tags};
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-loud-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    // 3 s of a 1 kHz tone at -23 dBFS: -23 LUFS, so +5 dB to reach -18
    let a = 10f32.powf(-23.0 / 20.0);
    let pcm: Vec<f32> = (0..3 * 44_100).flat_map(|i| {
        let v = a * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 44_100.0).sin();
        [v, v]
    }).collect();
    let song = m.join("tone.flac");
    encode_pcm(&pcm, 44_100, &Tags { title: "Tone".into(), ..Tags::default() }, &song, EncodeFormat::Flac).unwrap();
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    let todo = lib.loudness_todo();
    assert_eq!(todo.len(), 1);
    let g = player_core::loudness::gain_if_untagged(Path::new(&todo[0])).expect("measured");
    assert!((g - 5.0).abs() < 0.2, "{g}");
    lib.save_scanned_gain(&todo[0], Some(g)).unwrap();
    assert!(lib.loudness_todo().is_empty(), "once per song");
    assert_eq!(Decoder::open(&song).unwrap().gain_note.scanned_db, Some(g), "the player uses it");
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_cover_picked_by_hand_wins_and_can_be_reset() {
    use player_core::library::Library;
    let dir = std::env::temp_dir().join(format!("player-pickart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let album = dir.join("album");
    std::fs::create_dir_all(&album).unwrap();
    let song = album.join("s.flac");
    std::fs::copy(fx("a-44k.flac"), &song).unwrap();
    let before = player_core::decode::art(&song);
    let img = dir.join("picked.jpg");
    std::fs::write(&img, b"\xff\xd8picked").unwrap();
    let lib = Library::open(&dir.join("lib.sqlite")).unwrap();
    lib.set_art_override(&album, Some(&img)).unwrap();
    assert_eq!(player_core::decode::art(&song).as_deref(), Some(&b"\xff\xd8picked"[..]));
    assert_eq!(lib.art_overrides(), [(album.clone(), img.clone())]);
    lib.set_art_override(&album, None).unwrap();
    assert_eq!(player_core::decode::art(&song), before, "back to the song's own");
    assert!(!img.exists(), "the app's copy is removed");
    drop(lib);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn tags_written_back_read_the_same_and_audio_is_untouched() {
    use player_core::decode::{Decoder, Tags};
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::tagwrite::{Field, TagEdit, rewrite};
    let dir = std::env::temp_dir().join(format!("player-tagw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pcm: Vec<f32> = (0..2 * 44_100).flat_map(|i| [(i as f32 * 0.05).sin() * 0.2; 2]).collect();
    let cover = b"\xff\xd8\xff\xe0fake jpeg".to_vec();
    for (name, fmt) in [("a.flac", EncodeFormat::Flac), ("a.mp3", EncodeFormat::Mp3 { kbps: 192 }), ("fixture.mp3", EncodeFormat::Flac)] {
        let p = dir.join(name);
        if name == "fixture.mp3" {
            std::fs::copy(fx("c-48k.mp3"), &p).unwrap();
        } else {
            let tags = Tags { title: "Old".into(), artist: "Keep Me".into(), ..Tags::default() };
            encode_pcm(&pcm, 44_100, &tags, &p, fmt).unwrap();
        }
        let before: usize = { let mut d = Decoder::open(&p).unwrap(); std::iter::from_fn(|| d.next()).map(|b| b.len()).sum() };
        let edit = TagEdit {
            text: vec![(Field::Title, "New Title ü".into()), (Field::Year, "1999".into()), (Field::Genre, String::new())],
            cover: Some(cover.clone()),
            rating: Some(4),
        };
        std::fs::write(&p, rewrite(&p, &edit).unwrap()).unwrap();
        let mut d = Decoder::open(&p).unwrap();
        assert_eq!(d.tags.title, "New Title ü", "{name}");
        assert_eq!(d.tags.year, 1999, "{name}");
        assert_eq!(d.tags.rating, 4, "{name}");
        if name != "fixture.mp3" {
            assert_eq!(d.tags.artist, "Keep Me", "{name}: untouched fields stay");
        }
        let after: usize = std::iter::from_fn(|| d.next()).map(|b| b.len()).sum();
        assert_eq!(before, after, "{name}: same audio");
        assert_eq!(player_core::decode::art(&p), Some(cover.clone()), "{name}: cover");
        // a second edit on the rewritten file works too
        let edit = TagEdit { text: vec![(Field::Title, "Again".into())], ..TagEdit::default() };
        std::fs::write(&p, rewrite(&p, &edit).unwrap()).unwrap();
        assert_eq!(Decoder::open(&p).unwrap().tags.title, "Again", "{name}");
    }
    assert!(rewrite(&dir.join("x.ogg"), &TagEdit::default()).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn driving_mode_leaves_out_songs_with_a_negative_score() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-drive-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    let pcm: Vec<f32> = (0..22_050).flat_map(|i| [(i as f32 * 0.05).sin() * 0.2; 2]).collect();
    for n in ["good", "meh"] {
        encode_pcm(&pcm, 44_100, &Tags { title: n.into(), ..Tags::default() }, &m.join(format!("{n}.flac")), EncodeFormat::Flac).unwrap();
    }
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    let meh = m.join("meh.flac").to_string_lossy().into_owned();
    // skipped early three times: a negative score, but no cooldown
    for _ in 0..3 {
        lib.record_outcome_at(&meh, 5_000, 200_000, true, 0).unwrap(); // long ago: its skip cooldown is over
    }
    assert!(lib.track_stats(&meh).unwrap().score < 0.0);
    let pool = |lib: &Library| lib.tracks("shuffle").unwrap().into_iter().map(|t| t.1).collect::<Vec<_>>();
    assert_eq!(pool(&lib).len(), 2);
    lib.set_setting("driving_mode", "1").unwrap();
    assert_eq!(pool(&lib), ["good"]);
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn holiday_rules_apply_to_folders_unless_the_folder_is_all_holiday() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::{Library, SeasonMode};
    let root = std::env::temp_dir().join(format!("player-season-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (mixed, xmas) = (root.join("m").join("mixed"), root.join("m").join("xmas"));
    std::fs::create_dir_all(&mixed).unwrap();
    std::fs::create_dir_all(&xmas).unwrap();
    let pcm: Vec<f32> = (0..22_050).flat_map(|i| [(i as f32 * 0.05).sin() * 0.2; 2]).collect();
    for (dir, n) in [(&mixed, "a"), (&mixed, "b"), (&xmas, "c")] {
        encode_pcm(&pcm, 44_100, &Tags { title: n.into(), ..Tags::default() }, &dir.join(format!("{n}.flac")), EncodeFormat::Flac).unwrap();
    }
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&root.join("m")).unwrap();
    let p = |d: &std::path::Path, n: &str| d.join(format!("{n}.flac")).to_string_lossy().into_owned();
    lib.set_holiday_override(&p(&mixed, "b"), Some(true), false).unwrap();
    lib.set_holiday_override(&p(&xmas, "c"), Some(true), false).unwrap();
    lib.set_season_mode(SeasonMode::HideHoliday).unwrap();
    let titles = |dir: &std::path::Path| {
        lib.tracks(&format!("folder\u{1f}{}", dir.to_string_lossy())).unwrap().into_iter().map(|t| t.1).collect::<Vec<_>>()
    };
    assert_eq!(titles(&mixed), ["a"], "holiday song left out of a mixed folder");
    assert_eq!(titles(&xmas), ["c"], "an all-holiday folder still plays");
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_song_with_its_own_speed_plays_at_it() {
    use player_core::decode::{GAIN_NOTES, GainNote, Tags};
    use player_core::encode::{EncodeFormat, encode_pcm};
    let song = std::env::temp_dir().join(format!("player-songspeed-{}.flac", std::process::id()));
    let pcm: Vec<f32> = (0..8 * 44_100).flat_map(|i| [(i as f32 * 0.06).sin() * 0.1; 2]).collect();
    encode_pcm(&pcm, 44_100, &Tags::default(), &song, EncodeFormat::Flac).unwrap();
    GAIN_NOTES.lock().unwrap().insert(song.clone(), GainNote { speed: 1.5, ..GainNote::default() });
    let e = Engine::new();
    e.send(Cmd::Queue(vec![song.clone()], 0));
    std::thread::sleep(Duration::from_millis(500));
    let a = e.status();
    std::thread::sleep(Duration::from_millis(1000));
    let b = e.status();
    assert_eq!((b.tempo, b.song_speed), (1.0, 1.5), "the player's speed stays 1");
    let moved = b.pos_ms - a.pos_ms;
    assert!((1300..1700).contains(&moved), "moved {moved} ms in 1 s");
    e.send(Cmd::Stop);
    std::thread::sleep(Duration::from_millis(200));
    GAIN_NOTES.lock().unwrap().remove(&song);
    let _ = std::fs::remove_file(&song);
}

#[test]
fn eq_preset_for_a_song_beats_its_folders_and_falls_back_to_yours() {
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-eqfor-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.set_setting("eq", "0;1,1,1,1,1,1,1,1,1,1;2.0;0.0").unwrap();
    lib.set_setting("eq_presets", &player_core::dsp::format_presets(&[("Mine".into(), [3.0; 10])])).unwrap();
    let (a, b) = ("/m/live/a.flac", "/m/live/b.flac");
    assert_eq!(lib.eq_for(a), None);
    assert!(!lib.eq_settings_for(a).on, "your own EQ (off) when nothing is picked");
    lib.set_eq_for("folder:/m/live", Some("Bass")).unwrap();
    lib.set_eq_for(&format!("song:{b}"), Some("Mine")).unwrap();
    assert_eq!(lib.eq_for(a).unwrap().1, "Bass");
    assert_eq!(lib.eq_for(b).unwrap().1, "Mine");
    let eq = lib.eq_settings_for(b);
    assert_eq!((eq.on, eq.gains, eq.bass), (true, [3.0; 10], 2.0), "the preset's bands, your bass");
    lib.set_eq_for(&format!("song:{b}"), None).unwrap();
    assert_eq!(lib.eq_for(b).unwrap().1, "Bass", "back to the folder's");
    lib.set_eq_for("device:wired", Some("Treble")).unwrap();
    *player_core::library::OUTPUT.lock().unwrap() = "wired".into();
    assert_eq!(lib.eq_for("/m/other/c.flac").unwrap().1, "Treble", "the output's when the song and folder have none");
    assert_eq!(lib.eq_for(a).unwrap().1, "Bass", "a folder's beats the output's");
    player_core::library::OUTPUT.lock().unwrap().clear();
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn waveform_follows_the_loudness_of_the_song() {
    use player_core::decode::{Tags, waveform};
    use player_core::encode::{EncodeFormat, encode_pcm};
    let song = std::env::temp_dir().join(format!("player-wave-{}.flac", std::process::id()));
    // quiet first second, loud second second
    let pcm: Vec<f32> = (0..88_200).flat_map(|i| [(i as f32 * 0.05).sin() * if i < 44_100 { 0.1 } else { 0.8 }; 2]).collect();
    encode_pcm(&pcm, 44_100, &Tags::default(), &song, EncodeFormat::Flac).unwrap();
    let w = waveform(&song, 10).unwrap();
    assert_eq!(w.len(), 10);
    assert!(w[..4].iter().all(|&x| (0.05..0.15).contains(&x)), "{w:?}");
    assert!(w[6..].iter().all(|&x| (0.7..0.9).contains(&x)), "{w:?}");
    let _ = std::fs::remove_file(&song);
}

#[test]
fn smart_fade_trims_silence_at_both_ends() {
    use player_core::engine::trim_fade_silence;
    let mut tail = [vec![0.5f32; 400], vec![0.0; 600]].concat();
    let mut incoming = [vec![0.001f32; 300], vec![-0.4; 500]].concat();
    trim_fade_silence(&mut tail, &mut incoming);
    assert_eq!(tail.len(), 400);
    assert_eq!((incoming.len(), incoming[0]), (500, -0.4));
    let (mut silent, mut also) = (vec![0.0f32; 100], vec![0.0f32; 100]);
    trim_fade_silence(&mut silent, &mut also);
    assert!(silent.is_empty() && also.is_empty());
}

#[test]
fn smart_playlist_picks_songs_by_its_rules() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::{Library, SmartRules};
    let root = std::env::temp_dir().join(format!("player-smart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    let pcm: Vec<f32> = (0..22_050).flat_map(|i| [(i as f32 * 0.05).sin() * 0.2; 2]).collect();
    for (n, g) in [("rock4", "Rock"), ("rock2", "Hard Rock"), ("jazz5", "Jazz")] {
        encode_pcm(&pcm, 44_100, &Tags { title: n.into(), genre: g.into(), ..Tags::default() }, &m.join(format!("{n}.flac")), EncodeFormat::Flac).unwrap();
    }
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    let p = |n: &str| m.join(format!("{n}.flac")).to_string_lossy().into_owned();
    lib.set_stars(&p("rock4"), 4).unwrap();
    lib.set_stars(&p("rock2"), 2).unwrap();
    lib.set_stars(&p("jazz5"), 5).unwrap();
    let rules = SmartRules { min_stars: 3, genre: "rock".into(), ..SmartRules::default() };
    assert_eq!(SmartRules::parse(&rules.to_setting()), rules);
    lib.set_smart_list("Good rock", Some(&rules)).unwrap();
    let titles = |name: &str| lib.tracks(&format!("smart\u{1f}{name}")).unwrap().into_iter().map(|t| t.1).collect::<Vec<_>>();
    assert_eq!(titles("Good rock"), ["rock4"]);
    lib.set_smart_list("Top", Some(&SmartRules { min_stars: 1, limit: 2, ..SmartRules::default() })).unwrap();
    assert_eq!(titles("Top").len(), 2);
    lib.set_smart_list("Good rock", None).unwrap();
    assert_eq!(lib.smart_lists().len(), 1);
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn playlists_stay_in_step_with_their_m3u_file() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-plsync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    let pcm: Vec<f32> = (0..22_050).flat_map(|i| [(i as f32 * 0.05).sin() * 0.2; 2]).collect();
    for n in ["one", "two"] {
        encode_pcm(&pcm, 44_100, &Tags { title: n.into(), ..Tags::default() }, &m.join(format!("{n}.flac")), EncodeFormat::Flac).unwrap();
    }
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    let pl = lib.create_playlist(&m, "Mine", &[m.join("one.flac")]).unwrap();
    let node = format!("playlist\u{1f}{}", pl.to_string_lossy());
    let titles = |lib: &Library| lib.tracks(&node).unwrap().into_iter().map(|t| t.1).collect::<Vec<_>>();
    assert_eq!(titles(&lib), ["one"]);
    // another app (or a PC over USB) rewrites the file: the app follows it
    std::fs::write(&pl, "#EXTM3U\ntwo.flac\none.flac\n").unwrap();
    assert_eq!(titles(&lib), ["two", "one"]);
    // and an edit in the app lands in the file
    lib.add_to_playlist(&pl, &[&m.join("two.flac")]).unwrap();
    assert!(std::fs::read_to_string(&pl).unwrap().matches("two.flac").count() == 2);
    // entries not on this device (a radio stream, a song not copied over yet) survive an edit in the app
    std::fs::write(&pl, "#EXTM3U\none.flac\nhttp://radio.example/stream\nnot-copied-yet.flac\ntwo.flac\n").unwrap();
    let mut songs = lib.playlist_paths(&pl).unwrap();
    assert_eq!(songs.len(), 2);
    songs.remove(0);
    lib.save_playlist(&pl, &songs).unwrap();
    lib.add_to_playlist(&pl, &[&m.join("one.flac")]).unwrap();
    let text = std::fs::read_to_string(&pl).unwrap();
    assert!(text.contains("http://radio.example/stream") && text.contains("not-copied-yet.flac"), "{text}");
    assert_eq!(titles(&lib), ["two", "one"]);
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_rating_can_be_taken_back() {
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-undo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let lib = Library::open(&root.join("lib.sqlite")).unwrap();
    let before = lib.rating_snapshot("/m/a.flac").unwrap();
    lib.rate("/m/a.flac", -1).unwrap();
    assert_eq!(lib.track_stats("/m/a.flac").unwrap().dislikes, 1);
    lib.restore_rating("/m/a.flac", before).unwrap();
    let st = lib.track_stats("/m/a.flac").unwrap();
    assert_eq!((st.dislikes, st.cooldown_until, st.review), (0, 0, false));
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn resampler_is_accurate_and_does_not_alias() {
    use player_core::engine::StereoResampler;
    let tone = |hz: f32, rate: u32, secs: f32| -> Vec<f32> {
        (0..(rate as f32 * secs) as usize).flat_map(|i| [0.5 * (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin(); 2]).collect()
    };
    // up: a 5 kHz tone at 44.1 -> 48 kHz comes out as the same tone, in time
    let mut rs = StereoResampler::new(44_100, 48_000);
    let out: Vec<f32> = tone(5_000.0, 44_100, 0.5).chunks(1000).flat_map(|c| rs.process(c)).collect();
    let lag = 0.0;
    let err = out.chunks_exact(2).enumerate().skip(2_000).take(10_000).map(|(i, f)| {
        let want = 0.5 * (2.0 * std::f32::consts::PI * 5_000.0 * (i as f32 / 48_000.0 - lag)).sin();
        (f[0] - want).powi(2)
    });
    let rms = (err.sum::<f32>() / 10_000.0).sqrt();
    assert!(rms < 2e-3, "error {rms}");
    // down: a 30 kHz tone at 96 -> 44.1 kHz can't be represented; it must vanish, not fold back to 14.1 kHz
    let mut rs = StereoResampler::new(96_000, 44_100);
    let out = rs.process(&tone(30_000.0, 96_000, 0.5));
    let level = (out[4_000..].iter().map(|x| x * x).sum::<f32>() / (out.len() - 4_000) as f32).sqrt();
    assert!(level < 0.005, "aliased level {level}");
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_own_resampler_keeps_one_stream_across_rates() {
    let e = Engine::new();
    e.send(Cmd::SetOwnResampler(true));
    e.send(Cmd::Queue(vec![fx("a-44k.flac"), fx("c-48k.mp3"), fx("b-44k.flac")], 0));
    let (mut seq, mut rates, mut seen) = (0, Vec::new(), Vec::new());
    loop {
        let s = e.wait(seq, Duration::from_secs(5));
        assert!(s.seq != seq, "engine stalled");
        assert!(s.error.is_empty(), "{}", s.error);
        seq = s.seq;
        if s.state == State::Stopped {
            if seen.is_empty() {
                continue;
            }
            break;
        }
        if s.state == State::Playing && seen.last() != Some(&s.index) {
            seen.push(s.index);
            rates.push(s.rate);
        }
    }
    assert_eq!(seen, [0, 1, 2]);
    assert!(rates.iter().all(|&r| r == 48_000), "one 48 kHz stream throughout: {rates:?}");
}

#[test]
fn cue_sheet_album_shows_and_plays_as_its_tracks() {
    use player_core::decode::{Decoder, Tags};
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-cue-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    // 3 s: a quiet second, then two loud ones
    let pcm: Vec<f32> = (0..3 * 44_100).flat_map(|i| [(i as f32 * 0.05).sin() * if i < 44_100 { 0.05 } else { 0.6 }; 2]).collect();
    encode_pcm(&pcm, 44_100, &Tags::default(), &m.join("Rip.flac"), EncodeFormat::Flac).unwrap();
    std::fs::write(
        m.join("Rip.cue"),
        "PERFORMER \"Band\"\nTITLE \"Live\"\nFILE \"Rip.flac\" WAVE\nTRACK 01 AUDIO\nTITLE \"Quiet\"\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nTITLE \"Loud\"\nINDEX 01 00:01:00\n",
    )
    .unwrap();
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    let all = lib.tracks("all").unwrap();
    let mut titles: Vec<_> = all.iter().map(|t| t.1.as_str()).collect();
    titles.sort();
    assert_eq!(titles, ["Loud", "Quiet"], "the big file is shown as its tracks");
    let quiet = all.iter().find(|t| t.1 == "Quiet").unwrap().0.clone();
    let mut d = Decoder::open(std::path::Path::new(&quiet)).unwrap();
    assert_eq!((d.tags.album.as_str(), d.tags.artist.as_str(), d.tags.track), ("Live", "Band", 1));
    assert_eq!(d.frames, Some(44_100));
    let mut got = Vec::new();
    while let Some(b) = d.next() {
        got.extend(b);
    }
    assert_eq!(got.len(), 44_100 * 2, "exactly the first second");
    assert!(got.iter().all(|x| x.abs() < 0.1), "and only the quiet part");
    let loud = all.iter().find(|t| t.1 == "Loud").unwrap().0.clone();
    let mut d = Decoder::open(std::path::Path::new(&loud)).unwrap();
    d.seek(1_000).unwrap(); // a second into track 2 = 2 s into the file
    let n: usize = std::iter::from_fn(|| d.next()).map(|b| b.len()).sum();
    assert!((n as i64 - 44_100 * 2).abs() < 2_000, "one second left: {n}");
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn lastfm_outbox_queues_counted_plays_and_loves() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-lfm-outbox-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    let mk = |n: &str, secs: usize| {
        let pcm: Vec<f32> = (0..secs * 8_000).flat_map(|i| [(i as f32 * 0.05).sin() * 0.2; 2]).collect();
        let tags = Tags { title: n.into(), artist: "Band".into(), album: "LP".into(), ..Tags::default() };
        encode_pcm(&pcm, 8_000, &tags, &m.join(format!("{n}.flac")), EncodeFormat::Flac).unwrap();
    };
    mk("long", 40);
    mk("jingle", 10);
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    let p = |n: &str| m.join(format!("{n}.flac")).to_string_lossy().into_owned();
    lib.record_outcome_at(&p("long"), 40_000, 40_000, false, 1_000_000).unwrap();
    assert!(lib.lastfm_outbox(10).is_empty(), "off until switched on");
    lib.set_setting("lastfm_scrobble", "1").unwrap();
    lib.set_setting("lastfm_love", "1").unwrap();
    lib.record_outcome_at(&p("long"), 40_000, 40_000, false, 2_000_000).unwrap();
    lib.record_outcome_at(&p("jingle"), 10_000, 10_000, false, 2_000_100).unwrap();
    lib.queue_love(&p("long"), true).unwrap();
    lib.queue_love(&p("long"), false).unwrap(); // unlove is off
    let out = lib.lastfm_outbox(10);
    assert_eq!(out.len(), 2, "{out:?}");
    assert_eq!((out[0].kind.as_str(), out[0].artist.as_str(), out[0].title.as_str(), out[0].at, out[0].dur_s), ("scrobble", "Band", "long", 2_000_000 - 40, 40));
    assert_eq!(out[1].kind, "love");
    lib.lastfm_sent(&[out[0].id]).unwrap();
    assert_eq!(lib.lastfm_outbox(10).len(), 1);
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn lastfm_holiday_tags_mark_a_song_and_survive_a_rescan() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-lfmtags-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    let pcm: Vec<f32> = (0..8_000).flat_map(|i| [(i as f32 * 0.05).sin() * 0.2; 2]).collect();
    let song = m.join("s.flac");
    let tags = Tags { title: "Last Christmas Eve Party".into(), artist: "Band".into(), genre: "Pop".into(), ..Tags::default() };
    let tags = Tags { title: "Snow Party".into(), ..tags };
    encode_pcm(&pcm, 8_000, &tags, &song, EncodeFormat::Flac).unwrap();
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    let p = song.to_string_lossy().into_owned();
    assert_eq!(lib.lastfm_tags_todo().len(), 1);
    assert!(!lib.track_stats(&p).unwrap().is_holiday);
    assert!(lib.save_lastfm_tags(&p, &["pop".into(), "Christmas".into()]).unwrap());
    assert!(lib.track_stats(&p).unwrap().is_holiday);
    assert!(lib.lastfm_tags_todo().is_empty());
    // the file changes and is rescanned: still a holiday song
    std::thread::sleep(std::time::Duration::from_millis(1100));
    encode_pcm(&pcm, 8_000, &Tags { title: "Snow Party (remaster)".into(), ..tags }, &song, EncodeFormat::Flac).unwrap();
    lib.update(&m).unwrap();
    assert!(lib.track_stats(&p).unwrap().is_holiday);
    assert!(!lib.save_lastfm_tags(&p, &["a".into(), "b".into(), "c".into(), "d".into(), "e".into(), "christmas".into()]).unwrap(), "only the top five count");
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn internet_radio_plays_from_a_url() {
    use std::io::{Read as _, Write as _};
    let mp3 = std::fs::read(fx("c-48k.mp3")).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut req = [0u8; 2048];
        let _ = s.read(&mut req);
        // like a station: no length, the stream simply runs until the connection closes
        let _ = s.write_all(b"HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\nicy-name: Test FM\r\n\r\n");
        let _ = s.write_all(&mp3);
    });
    let url = format!("http://127.0.0.1:{port}/live");
    assert!(player_core::decode::is_url(Path::new(&url)));
    let mut d = player_core::decode::Decoder::open(Path::new(&url)).unwrap();
    assert_eq!(d.tags.title, "Test FM");
    assert_eq!(d.rate, 48_000);
    assert_eq!(d.frames, None, "a stream has no length");
    let mut samples = 0;
    while let Some(b) = d.next() {
        samples += b.len();
    }
    let file = player_core::decode::Decoder::open(&fx("c-48k.mp3")).unwrap().frames.unwrap() as usize * 2;
    assert!(samples + 48_000 * 2 / 10 >= file, "played {samples} of about {file} samples");
    assert!(player_core::decode::waveform(Path::new(&url), 10).is_none());
}

#[test]
fn grid_covers_come_from_a_song_of_the_album_or_folder() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::{Library, SEP};
    let root = std::env::temp_dir().join(format!("player-gridcov-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let pcm: Vec<f32> = (0..4_000).flat_map(|i| [(i as f32 * 0.05).sin() * 0.2; 2]).collect();
    let pj = |rel: &str| rel.split('/').fold(root.clone(), |p, c| p.join(c));
    let song = |rel: &str, album: &str| {
        let p = pj(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        encode_pcm(&pcm, 8_000, &Tags { title: rel.into(), artist: "Band".into(), album: album.into(), ..Tags::default() }, &p, EncodeFormat::Flac).unwrap();
        p.to_string_lossy().into_owned()
    };
    let a = song("m/a/1.flac", "One");
    let ab = song("m/ab/1.flac", "Two");
    let deep = song("m/c/d/1.flac", "Three");
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&root.join("m")).unwrap();
    let dir = |rel: &str| pj(rel).to_string_lossy().into_owned();
    assert_eq!(lib.cover_sample(&format!("album{SEP}Band{SEP}Two")), Some(ab.clone()));
    assert_eq!(lib.cover_sample(&format!("folder{SEP}{}", dir("m/a"))), Some(a.clone()));
    assert_eq!(lib.cover_sample(&format!("dir{SEP}{}", dir("m/a"))), Some(a.clone()), "not m/ab, which only shares the prefix");
    assert_eq!(lib.cover_sample(&format!("dir{SEP}{}", dir("m/c"))), Some(deep), "a song further down the tree");
    assert_eq!(lib.cover_sample(&format!("artist{SEP}Band")), Some(a), "the artist's first song");
    assert_eq!(lib.cover_sample(&format!("artist{SEP}Nobody")), None);
    assert_eq!(lib.cover_sample("shuffle_albums"), None);
    drop(lib);
    std::fs::remove_dir_all(&root).ok();
}

/// A minimal SoundFont: one preset → one instrument → one looped sine sample (middle C at 44.1 kHz).
fn tiny_soundfont() -> Vec<u8> {
    fn chunk(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend((body.len() as u32).to_le_bytes());
        v.extend(body);
        if body.len() % 2 == 1 {
            v.push(0);
        }
        v
    }
    fn list(kind: &[u8], parts: &[Vec<u8>]) -> Vec<u8> {
        let mut body = kind.to_vec();
        parts.iter().for_each(|p| body.extend(p));
        chunk(b"LIST", &body)
    }
    let name = |s: &str| {
        let mut n = [0u8; 20];
        n[..s.len()].copy_from_slice(s.as_bytes());
        n.to_vec()
    };
    let u16s = |v: &[u16]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
    // 168 samples = 1 cycle of 262.5 Hz at 44.1 kHz, then the 46 zeros SoundFont asks for
    let n = 168u32;
    let mut smpl: Vec<u8> = (0..n).flat_map(|i| (((i as f32 / n as f32 * std::f32::consts::TAU).sin() * 16_000.0) as i16).to_le_bytes()).collect();
    smpl.extend(vec![0u8; 92]);
    let phdr = [[name("Sine"), u16s(&[0, 0, 0]), vec![0; 12]].concat(), [name("EOP"), u16s(&[0, 0, 1]), vec![0; 12]].concat()].concat();
    let inst = [[name("Sine"), u16s(&[0])].concat(), [name("EOI"), u16s(&[1])].concat()].concat();
    let shdr_one = |nm: &str, start: u32, end: u32, rate: u32, kind: u16| {
        let mut v = name(nm);
        for x in [start, end, start, end, rate] {
            v.extend(x.to_le_bytes());
        }
        v.extend([60u8, 0]);
        v.extend(u16s(&[0, kind]));
        v
    };
    let shdr = [shdr_one("Sine", 0, n, 44_100, 1), shdr_one("EOS", 0, 0, 0, 0)].concat();
    let info = list(b"INFO", &[chunk(b"ifil", &u16s(&[2, 1])), chunk(b"isng", b"EMU8000\0"), chunk(b"INAM", b"Test\0\0")]);
    let sdta = list(b"sdta", &[chunk(b"smpl", &smpl)]);
    let pdta = list(
        b"pdta",
        &[
            chunk(b"phdr", &phdr),
            chunk(b"pbag", &u16s(&[0, 0, 1, 0])),
            chunk(b"pmod", &[0; 10]),
            chunk(b"pgen", &u16s(&[41, 0, 0, 0])), // instrument 0
            chunk(b"inst", &inst),
            chunk(b"ibag", &u16s(&[0, 0, 2, 0])),
            chunk(b"imod", &[0; 10]),
            chunk(b"igen", &u16s(&[54, 1, 53, 0, 0, 0])), // loop, then sample 0
            chunk(b"shdr", &shdr),
        ],
    );
    let mut body = b"sfbk".to_vec();
    body.extend([info, sdta, pdta].concat());
    chunk(b"RIFF", &body)
}

#[test]
fn midi_plays_through_the_chosen_soundfont() {
    let dir = std::env::temp_dir().join(format!("player-midi-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sf = dir.join("tiny.sf2");
    std::fs::write(&sf, tiny_soundfont()).unwrap();
    // one track: middle C for one second (192 ticks at 96 per beat, 120 bpm)
    let mut mid = b"MThd\0\0\0\x06\0\0\0\x01\0\x60".to_vec();
    let trk: &[u8] = b"\x00\xc0\x00\x00\x90\x3c\x64\x81\x40\x80\x3c\x00\x00\xff\x2f\x00";
    mid.extend(b"MTrk");
    mid.extend((trk.len() as u32).to_be_bytes());
    mid.extend(trk);
    let song = dir.join("c.mid");
    std::fs::write(&song, mid).unwrap();

    player_core::midi::set_soundfont(None);
    let mut d = player_core::decode::Decoder::open(&song).expect("a MIDI file opens (for the library) without a SoundFont");
    assert_eq!((d.rate, d.frames), (44_100, Some(88_200)), "1 s of notes + 1 s to ring out");
    assert!(d.next().is_none(), "nothing to play it with");

    player_core::midi::set_soundfont(Some(sf));
    let mut d = player_core::decode::Decoder::open(&song).unwrap();
    let mut pcm = Vec::new();
    while let Some(b) = d.next() {
        pcm.extend(b);
    }
    assert_eq!(pcm.len(), 88_200 * 2);
    let rms = |s: &[f32]| (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt();
    assert!(rms(&pcm[8_820..80_000]) > 0.01, "the note sounds: {}", rms(&pcm[8_820..80_000]));
    assert!(rms(&pcm[150_000..]) < rms(&pcm[8_820..80_000]) / 10.0, "and stops");
    d.seek(500).unwrap();
    let after: Vec<f32> = (0..5).filter_map(|_| d.next()).flatten().collect();
    assert!(rms(&after) > 0.01, "seeking into the note plays it");
    player_core::midi::set_soundfont(None);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn tracker_module_plays_once_and_ends() {
    // ProTracker M.K.: one 64-row pattern, a note on row 0 of a looped square-wave sample
    let mut m = Vec::new();
    let mut title = b"square song".to_vec();
    title.resize(20, 0);
    m.extend(title);
    for s in 0..31 {
        let mut h = vec![0u8; 30];
        if s == 0 {
            h[..6].copy_from_slice(b"square");
            h[22..24].copy_from_slice(&32u16.to_be_bytes()); // 32 words
            h[25] = 64; // volume
            h[28..30].copy_from_slice(&32u16.to_be_bytes()); // loop all of it
        }
        m.extend(h);
    }
    m.push(1); // song length
    m.push(127);
    m.extend([0u8; 128]); // order: pattern 0
    m.extend(b"M.K.");
    let mut pat = vec![0u8; 64 * 4 * 4];
    let period = 428u16; // C-2
    pat[..4].copy_from_slice(&[(period >> 8) as u8, period as u8, 0x10, 0]);
    m.extend(pat);
    m.extend((0..64).map(|i| if i < 32 { 100u8 } else { 156 })); // signed square wave
    let dir = std::env::temp_dir().join(format!("player-mod-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("square.mod");
    std::fs::write(&path, m).unwrap();

    let mut d = player_core::decode::Decoder::open(&path).unwrap();
    assert_eq!(d.tags.title, "square song");
    assert_eq!(d.rate, 48_000);
    let frames = d.frames.unwrap();
    assert!((7.6 * 48_000.0..8.3 * 48_000.0).contains(&(frames as f64)), "64 rows at speed 6, 125 bpm ≈ 7.7 s (+0.5 s): {frames}");
    let mut pcm = Vec::new();
    while let Some(b) = d.next() {
        pcm.extend(b);
        assert!(pcm.len() < 20 * 48_000 * 2, "it must not loop forever");
    }
    let rms = (pcm[..96_000].iter().map(|v| v * v).sum::<f32>() / 96_000.0).sqrt();
    assert!(rms > 0.01, "the note sounds: {rms}");
    d.seek(3_000).unwrap();
    assert!(d.next().is_some(), "seeking lands inside the song");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn wavpack_plays_with_its_ape_tags_and_seeks() {
    let rate = 44_100u32;
    let src: Vec<i32> = (0..rate as usize * 3).flat_map(|i| {
        let t = i as f32 / rate as f32;
        [((t * 440.0 * std::f32::consts::TAU).sin() * 12_000.0) as i32, ((t * 660.0 * std::f32::consts::TAU).sin() * 9_000.0) as i32]
    }).collect();
    let mut wv = wavicle::encode_int(wavicle::EncodeParams { channels: 2, sample_rate: rate, bits_per_sample: 16 }, &src).unwrap();
    // an APEv2 tag at the end, as taggers write it
    let mut items = Vec::new();
    for (k, v) in [("Title", "Sine Pair"), ("Album Artist", "Lab"), ("Track", "3/9")] {
        items.extend((v.len() as u32).to_le_bytes());
        items.extend(0u32.to_le_bytes());
        items.extend(k.as_bytes());
        items.push(0);
        items.extend(v.as_bytes());
    }
    let footer = |flags: u32| {
        let mut f = b"APETAGEX".to_vec();
        for x in [2000u32, items.len() as u32 + 32, 3, flags, 0, 0] {
            f.extend(x.to_le_bytes());
        }
        f
    };
    wv.extend(&items);
    wv.extend(footer(0));
    let dir = std::env::temp_dir().join(format!("player-wv-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s.wv");
    std::fs::write(&path, &wv).unwrap();
    // one bad byte in the middle: that block is silent, the rest of the song still plays, in time
    let bad = dir.join("bad.wv");
    let mid = wv.len() / 2;
    wv[mid] ^= 0x55;
    std::fs::write(&bad, wv).unwrap();
    let mut d = player_core::decode::Decoder::open(&bad).unwrap();
    let pcm: Vec<f32> = std::iter::from_fn(|| d.next()).flatten().collect();
    assert_eq!(pcm.len(), src.len());
    assert!((pcm[pcm.len() - 100] * 32_768.0 - src[src.len() - 100] as f32).abs() < 0.5);

    let mut d = player_core::decode::Decoder::open(&path).unwrap();
    assert_eq!((d.rate, d.frames), (rate, Some(rate as u64 * 3)));
    assert_eq!((d.tags.title.as_str(), d.tags.album_artist.as_str(), d.tags.track), ("Sine Pair", "Lab", 3));
    let mut pcm = Vec::new();
    while let Some(b) = d.next() {
        pcm.extend(b);
    }
    assert_eq!(pcm.len(), src.len());
    assert!(pcm.iter().zip(&src).all(|(a, &b)| (a * 32_768.0 - b as f32).abs() < 0.5), "lossless");
    d.seek(2_000).unwrap();
    let after = d.next().unwrap();
    let at = rate as usize * 2 * 2;
    assert!((after[0] * 32_768.0 - src[at] as f32).abs() < 0.5 && (after[1] * 32_768.0 - src[at + 1] as f32).abs() < 0.5, "seek is sample-exact");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn aac_and_he_aac_play_at_their_real_rate() {
    use chelys_aac::{Config, Encoder, Profile, Rate};
    let dir = std::env::temp_dir().join(format!("player-aac-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pcm: Vec<f32> = (0..44_100 * 2).map(|t| 0.4 * (std::f32::consts::TAU * 440.0 * t as f32 / 44_100.0).sin()).flat_map(|x| [x, x]).collect();
    for (name, profile, kbps) in [("lc.aac", Profile::Lc, 128_000), ("he.aac", Profile::He, 48_000), ("hev2.aac", Profile::HeV2, 32_000)] {
        let mut enc = Encoder::new(Config::new(44_100, 2, Rate::Constant { bits_per_second: kbps }).profile(profile)).unwrap();
        let mut aac = Vec::new();
        enc.encode_interleaved(&pcm, &mut aac).unwrap();
        enc.finish(&mut aac);
        let path = dir.join(name);
        std::fs::write(&path, aac).unwrap();
        let mut d = player_core::decode::Decoder::open(&path).unwrap();
        assert_eq!(d.rate, 44_100, "{name}: SBR doubles the 22.05 kHz core back to 44.1 kHz");
        let mut out = Vec::new();
        while let Some(b) = d.next() {
            out.extend(b);
        }
        let secs = out.len() as f32 / 2.0 / 44_100.0;
        assert!((1.9..2.3).contains(&secs), "{name}: {secs} s");
        let mid = &out[44_100..44_100 * 3];
        let rms = (mid.iter().map(|v| v * v).sum::<f32>() / mid.len() as f32).sqrt();
        assert!((0.2..0.4).contains(&rms), "{name}: the tone comes through at its level (0.28): {rms}");
    }
    // the same in M4A, where Symphonia reads the MP4 and gives the packets
    for (name, profile, kbps) in [("lc.m4a", Profile::Lc, 128_000), ("he.m4a", Profile::He, 48_000)] {
        let mut enc = chelys_mp4::aac::encode::Encoder::new(Config::new(44_100, 2, Rate::Constant { bits_per_second: kbps }).profile(profile)).unwrap();
        enc.encode_interleaved(&pcm).unwrap();
        let mut mp4 = Vec::new();
        enc.finish(&mut mp4).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, mp4).unwrap();
        let mut d = player_core::decode::Decoder::open(&path).unwrap();
        assert_eq!(d.rate, 44_100, "{name}");
        let n = d.frames.unwrap();
        // the encoder's delay and padding, which the edit list has, don't count
        assert_eq!(n, 88_200, "{name}");
        let mut out = Vec::new();
        while let Some(b) = d.next() {
            out.extend(b);
        }
        assert_eq!(out.len(), 88_200 * 2, "{name}");
        let mid = &out[44_100..44_100 * 3];
        let rms = (mid.iter().map(|v| v * v).sum::<f32>() / mid.len() as f32).sqrt();
        assert!((0.2..0.4).contains(&rms), "{name}: {rms}");
        d.seek(1_000).unwrap();
        let after: Vec<f32> = (0..4).filter_map(|_| d.next()).flatten().collect();
        let rms = (after.iter().map(|v| v * v).sum::<f32>() / after.len() as f32).sqrt();
        assert!((0.15..0.4).contains(&rms), "{name}: plays on after a seek: {rms}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn sonic_analysis_feeds_radio_and_adventure() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    use player_core::sonic::Features;
    let root = std::env::temp_dir().join(format!("player-sonic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(&m).unwrap();
    // five songs; one is really measured, the others get made-up measurements
    let rate = 22_050;
    let beat = rate * 60 / 120;
    let pcm: Vec<f32> = (0..rate * 12).flat_map(|i| [(-((i % beat) as f32) / 300.0).exp() * ((i * 7919 % 1000) as f32 / 500.0 - 1.0) * 0.5; 2]).collect();
    let names = ["a", "b", "c", "d", "e"];
    for n in names {
        encode_pcm(&pcm, rate as u32, &Tags { title: n.into(), ..Tags::default() }, &m.join(format!("{n}.flac")), EncodeFormat::Flac).unwrap();
    }
    let mut lib = Library::open(&root.join("lib.sqlite")).unwrap();
    lib.update(&m).unwrap();
    let p = |n: &str| m.join(format!("{n}.flac")).to_string_lossy().into_owned();
    assert_eq!(lib.sonic_todo().len(), 5);
    let measured = player_core::sonic::analyze(std::path::Path::new(&p("a"))).unwrap();
    assert!((measured.bpm - 120.0).abs() < 2.0, "{measured:?}");
    lib.save_sonic(&p("a"), Some(&measured)).unwrap();
    // b..e step away from a in tempo
    for (i, n) in ["b", "c", "d", "e"].iter().enumerate() {
        lib.save_sonic(&p(n), Some(&Features { bpm: measured.bpm * (1.0 + 0.1 * (i + 1) as f32), ..measured })).unwrap();
    }
    assert!(lib.sonic_todo().is_empty());
    assert_eq!(lib.sonic_radio(&p("a"), 3), [p("a"), p("b"), p("c"), p("d")]);
    assert_eq!(lib.sonic_adventure(&p("a"), &p("e"), 5), [p("a"), p("b"), p("c"), p("d"), p("e")]);
    // an unmeasurable song is remembered and left out
    lib.save_sonic(&p("e"), None).unwrap();
    assert_eq!(lib.sonic_all().len(), 4);
    assert!(lib.sonic_radio(&p("e"), 3).is_empty());
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn kodi_continues_a_song_remotes_and_rates() {
    use player_core::kodi::{Kodi, Remote};
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let mut s = s.unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            // headers, then the body by Content-Length
            loop {
                let n = s.read(&mut buf).unwrap();
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req).to_string();
                if let Some(h) = text.find("\r\n\r\n") {
                    let len = text.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                    if req.len() >= h + 4 + len || n == 0 {
                        break;
                    }
                }
            }
            let text = String::from_utf8_lossy(&req).to_string();
            let reply = if text.contains("GetSongs") {
                r#"{"id":1,"jsonrpc":"2.0","result":{"limits":{"end":1,"start":0,"total":1},"songs":[{"label":"Song","songid":7}]}}"#
            } else if text.contains("GetActivePlayers") {
                r#"{"id":1,"jsonrpc":"2.0","result":[{"playerid":0,"playertype":"internal","type":"audio"}]}"#
            } else if text.contains("SetSongDetails") && text.contains("\"songid\":99") {
                r#"{"error":{"code":-32602,"message":"Invalid params."},"id":1,"jsonrpc":"2.0"}"#
            } else {
                r#"{"id":1,"jsonrpc":"2.0","result":"OK"}"#
            };
            log.lock().unwrap().push(text);
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
        }
    });
    let k = Kodi::new(&format!("127.0.0.1:{port}"), "kodi", "pw");
    assert_eq!(k.find_song("Band \"X\"", "Song").unwrap(), Some(7));
    k.play_song(7, 65_500).unwrap();
    k.remote(Remote::Next).unwrap();
    k.set_rating(7, 10).unwrap();
    assert_eq!(k.set_rating(99, 10).unwrap_err(), "Kodi: Invalid params.");
    let seen = seen.lock().unwrap();
    let body = |i: usize| seen[i].split("\r\n\r\n").nth(1).unwrap().to_string();
    assert!(seen[0].contains("Authorization: Basic a29kaTpwdw==") || seen[0].contains("authorization: Basic a29kaTpwdw=="), "{}", seen[0]);
    assert!(body(0).contains(r#""value":"Band \"X\"""#), "{}", body(0));
    assert!(body(1).contains(r#""method":"Player.Open""#) && body(1).contains(r#""songid":7"#));
    assert!(body(3).contains(r#""method":"Player.Seek""#) && body(3).contains(r#""minutes":1,"seconds":5,"milliseconds":500"#), "{}", body(3));
    assert!(body(5).contains(r#""method":"Player.GoTo""#) && body(5).contains(r#""to":"next""#), "{}", body(5));
    assert!(body(6).contains(r#""userrating":10"#));
}

#[test]
fn home_assistant_gets_the_entity_and_gives_the_holiday_switch() {
    use player_core::ha::{Ha, Playing};
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let mut s = s.unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = s.read(&mut buf).unwrap();
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req).to_string();
                if let Some(h) = text.find("\r\n\r\n") {
                    let len = text.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                    if req.len() >= h + 4 + len || n == 0 {
                        break;
                    }
                }
            }
            let text = String::from_utf8_lossy(&req).to_string();
            let (code, reply) = if text.starts_with("POST /api/states/media_player.snowbeat") {
                ("201 Created", r#"{"entity_id":"media_player.snowbeat","state":"playing"}"#)
            } else if text.starts_with("GET /api/states/input_boolean.holiday_music") {
                ("200 OK", r#"{"entity_id":"input_boolean.holiday_music","state": "on","attributes":{}}"#)
            } else {
                ("404 Not Found", r#"{"message":"Entity not found."}"#)
            };
            log.lock().unwrap().push(text);
            let _ = write!(s, "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
        }
    });
    let ha = Ha::new(&format!("127.0.0.1:{port}/"), "tok");
    ha.push(&Playing { state: "playing", title: "Snow \"Day\"", artist: "Band", album: "Winter", pos_ms: 61_000, dur_ms: 200_000 }).unwrap();
    assert_eq!(ha.is_on("input_boolean.holiday_music").unwrap(), Some(true));
    assert_eq!(ha.is_on("input_boolean.nope").unwrap(), None);
    let seen = seen.lock().unwrap();
    assert!(seen[0].to_ascii_lowercase().contains("authorization: bearer tok"), "{}", seen[0]);
    let body = seen[0].split("\r\n\r\n").nth(1).unwrap();
    assert!(body.contains(r#""state":"playing""#) && body.contains(r#""media_title":"Snow \"Day\"""#) && body.contains(r#""media_position":61,"media_duration":200"#), "{body}");
}

/// A tone `secs` long at `hz`, written as FLAC in the temp folder (its title is the file name).
fn tone(name: &str, secs: usize, hz: f32) -> PathBuf {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    let p = std::env::temp_dir().join(format!("snowbeat-{name}-{}.flac", std::process::id()));
    let pcm: Vec<f32> = (0..secs * 44_100).flat_map(|i| [(i as f32 * hz / 44_100.0 * std::f32::consts::TAU).sin() * 0.1; 2]).collect();
    encode_pcm(&pcm, 44_100, &Tags::default(), &p, EncodeFormat::Flac).unwrap();
    p
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_play_next_in_a_songs_last_second_still_plays_next() {
    let (a, b, x) = (tone("chain-a", 3, 300.0), tone("chain-b", 3, 400.0), tone("chain-x", 3, 500.0));
    let e = Engine::new();
    e.send(Cmd::Queue(vec![a.clone(), b.clone()], 0));
    // into A's last second, where B is already decoding
    while e.status().pos_ms < 2_300 {
        std::thread::sleep(Duration::from_millis(20));
    }
    e.send(Cmd::Enqueue { path: x.clone(), play_next: true });
    let mut heard = vec![a.clone()];
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(9) && e.status().state == State::Playing {
        let p = PathBuf::from(e.status().path);
        if heard.last() != Some(&p) {
            heard.push(p);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(heard, [a.clone(), x.clone(), b.clone()], "X right after A, B once");
    for f in [a, b, x] {
        let _ = std::fs::remove_file(f);
    }
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_stop_then_play_resumes_where_it_stopped() {
    let song = tone("stop-resume", 8, 440.0);
    let e = Engine::new();
    e.send(Cmd::Queue(vec![song.clone()], 0));
    std::thread::sleep(Duration::from_millis(400));
    e.send(Cmd::Pause);
    std::thread::sleep(Duration::from_millis(400));
    e.send(Cmd::Play);
    std::thread::sleep(Duration::from_millis(1500));
    e.send(Cmd::Stop);
    std::thread::sleep(Duration::from_millis(400));
    let stopped_at = e.status().pos_ms;
    assert!(stopped_at > 1_200, "{stopped_at}");
    e.send(Cmd::Play);
    std::thread::sleep(Duration::from_millis(200));
    let p = e.status().pos_ms;
    // before, Play went back to where the pause had been (~0.4 s)
    assert!(p >= stopped_at && p < stopped_at + 600, "stopped at {stopped_at}, resumed at {p}");
    e.send(Cmd::Stop);
    std::thread::sleep(Duration::from_millis(300));
    let _ = std::fs::remove_file(song);
}

#[test]
#[ignore = "needs an audio output device; run with --ignored"]
fn engine_removing_the_current_song_while_stopped_or_last() {
    let (a, b) = (tone("rm-a", 3, 300.0), tone("rm-b", 3, 400.0));
    let e = Engine::new();
    e.send(Cmd::Queue(vec![a.clone(), b.clone()], 1));
    std::thread::sleep(Duration::from_millis(400));
    // the last song, playing: the queue ends (it replayed the one before)
    e.send(Cmd::RemoveAt(1));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(e.status().state, State::Stopped);
    // stopped: removing the current song leaves the next one ready from its start
    e.send(Cmd::Queue(vec![a.clone(), b.clone()], 0));
    std::thread::sleep(Duration::from_millis(400));
    e.send(Cmd::Stop);
    std::thread::sleep(Duration::from_millis(300));
    e.send(Cmd::RemoveAt(0));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(e.status().state, State::Stopped, "removing doesn't start music");
    e.send(Cmd::Play);
    std::thread::sleep(Duration::from_millis(300));
    let s = e.status();
    assert_eq!((s.state, PathBuf::from(&s.path)), (State::Playing, b.clone()));
    assert!(s.pos_ms < 600, "from its start: {}", s.pos_ms);
    e.send(Cmd::Stop);
    std::thread::sleep(Duration::from_millis(300));
    for f in [a, b] {
        let _ = std::fs::remove_file(f);
    }
}

/// Lossy conversions play back at the original's length and in step with it, so albums stay gapless.
#[test]
fn mp3_and_aac_line_up_with_the_original() {
    use player_core::encode::{EncodeFormat, encode_pcm};
    let dir = std::env::temp_dir().join(format!("player-lossy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (rate, out_rate) in [(16_000u32, 16_000u32), (44_100, 44_100), (96_000, 48_000)] {
        // a rising sweep: only one lag lines it up
        let n = rate as usize * 3 + 333;
        let mut pcm: Vec<f32> = (0..n)
            .flat_map(|i| {
                let t = i as f64 / rate as f64;
                let v = (std::f64::consts::TAU * (200.0 * t + 300.0 * t * t)).sin() as f32 * 0.4;
                [v, v * 0.5]
            })
            .collect();
        // sharp hits on the left only: an encoder that then splits the channels' block sizes loses whole frames here
        for hit in (n * 3 / 4..n - 200).step_by(rate as usize / 7) {
            (0..100).for_each(|i| pcm[(hit + i) * 2] += if i % 2 == 0 { 0.5 } else { -0.5 });
        }
        let want = player_encode::resample_stereo(&pcm, rate, out_rate);
        pcm[10] = f32::NAN; // a broken sample must not stop a conversion
        for fmt in [EncodeFormat::Mp3 { kbps: 320 }, EncodeFormat::M4aAac { kbps: 256 }] {
            let dst = dir.join(format!("a.{}", fmt.extension()));
            encode_pcm(&pcm, rate, &Default::default(), &dst, fmt).unwrap();
            let mut d = player_core::decode::Decoder::open(&dst).unwrap();
            assert_eq!(d.rate, out_rate);
            let got: Vec<f32> = std::iter::from_fn(|| d.next()).flatten().collect();
            let at = out_rate as usize;
            let err = |lag: i64, len: usize| (0..len).map(|i| (got[((at + i) as i64 + lag) as usize * 2] - want[(at + i) * 2]).powi(2) as f64).sum::<f64>();
            let best = (-2500..=2500).min_by(|a, b| err(*a, at / 4).total_cmp(&err(*b, at / 4))).unwrap();
            let rms = (err(best, at) / at as f64).sqrt();
            println!("{fmt:?} {rate}: {} of {} frames, lag {best}, error {rms:.5}", got.len() / 2, want.len() / 2);
            assert_eq!((got.len(), best), (want.len(), 0), "{fmt:?} at {rate} Hz");
            assert!(rms < 0.01, "{fmt:?} at {rate} Hz: {rms}");
        }
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Parts with other sample rates in one file (`cat a.mp3 b.mp3`): the whole file plays, each part at its own pitch and for
/// its own time, and seeks land in the right one. The first part's tag, if any, speaks of that part only.
#[test]
fn joined_files_keep_pitch_and_place() {
    use player_core::encode::{EncodeFormat, encode_pcm};
    let dir = std::env::temp_dir().join(format!("player-joined-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // 2 s each: rate, tone
    let parts = [(44_100u32, 500.0f64), (22_050, 1_000.0), (48_000, 2_000.0), (44_100, 3_000.0)];
    let tone = |rate: u32, hz: f64| -> Vec<f32> {
        (0..rate * 2).flat_map(|i| [(std::f64::consts::TAU * hz * i as f64 / rate as f64).sin() as f32 * 0.3; 2]).collect()
    };
    let aac = |profile| {
        parts.iter().fold(Vec::new(), |mut file, &(rate, hz)| {
            let config = chelys_aac::Config::new(rate, 2, chelys_aac::Rate::Constant { bits_per_second: 64_000 }).profile(profile);
            let mut enc = chelys_aac::Encoder::new(config).unwrap();
            enc.encode_interleaved(&tone(rate, hz), &mut file).unwrap();
            enc.finish(&mut file);
            file
        })
    };
    let mp3: Vec<Vec<u8>> = (0..parts.len())
        .map(|i| {
            let out = dir.join("part.mp3");
            encode_pcm(&tone(parts[i].0, parts[i].1), parts[i].0, &Default::default(), &out, EncodeFormat::Mp3 { kbps: 64 }).unwrap();
            std::fs::read(&out).unwrap()
        })
        .collect();
    let id3 = [&b"ID3\x03\0\0\0\0\x10\0"[..], &[0; 2048]].concat(); // the head of the next file
    for (name, file) in [("lc.aac", aac(chelys_aac::Profile::Lc)), ("he.aac", aac(chelys_aac::Profile::He)), ("a.mp3", mp3.join(&id3[..]))] {
        let path = dir.join(name);
        std::fs::write(&path, file).unwrap();
        let mut d = player_core::decode::Decoder::open(&path).unwrap();
        assert_eq!(d.rate, 44_100);
        let whole: Vec<f32> = std::iter::from_fn(|| d.next()).flatten().collect();
        let secs = whole.len() as f64 / 2.0 / 44_100.0;
        assert!((8.0..8.8).contains(&secs), "{name}: {secs} s");
        assert!((d.frames.unwrap() as f64 / 44_100.0 - secs).abs() < 0.1, "{name}: says {:?}, plays {secs} s", d.frames);
        // how often the wave goes up through zero is its pitch
        let pitch = |v: &[f32]| v.as_chunks::<2>().0.windows(2).filter(|w| w[0][0] < 0.0 && w[1][0] >= 0.0).count() as f64 / (v.len() as f64 / 88_200.0);
        for (i, (_, hz)) in parts.iter().enumerate() {
            let ms = i as u64 * 2_100 + 1_000; // each part is a little over 2 s
            let from = ms as usize * 441 / 10 * 2;
            let got = pitch(&whole[from..from + 44_100]);
            assert!((got - hz).abs() < 8.0, "{name} part {i}: {got} Hz, not {hz}");
            let mut s = player_core::decode::Decoder::open(&path).unwrap();
            for _ in 0..2 {
                s.seek(ms).unwrap();
                let v: Vec<f32> = std::iter::from_fn(|| s.next()).flatten().take(44_100).collect();
                assert!((pitch(&v) - hz).abs() < 8.0, "{name} part {i} after a seek: {} Hz", pitch(&v));
            }
        }
        // to the end after a seek: as long as playing through
        let mut s = player_core::decode::Decoder::open(&path).unwrap();
        s.seek(5_000).unwrap();
        let rest = std::iter::from_fn(|| s.next()).flatten().count() as f64 / 88_200.0;
        assert!((rest + 5.0 - secs).abs() < 0.12, "{name}: {rest} s left after 5 s of {secs}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The length of an AAC file is what it plays, and after a seek it sounds as it does played through to there: at the
/// right place, HE-AAC with its treble at once.
#[test]
fn aac_seeks_land_right_and_sound_whole() {
    use chelys_aac::{Config, Encoder, Profile, Rate};
    let dir = std::env::temp_dir().join(format!("player-aacseek-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut seed = 1u32;
    let mut noise = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as f32 / 8_388_608.0 - 1.0
    };
    // noise (sound at every frequency), swelling, so that every place is different
    let pcm: Vec<f32> = (0..44_100 * 4).flat_map(|t| [0.3 * noise() * (1.0 + (t as f32 / 3_000.0).sin()) * 0.5; 2]).collect();
    // how much is in the top half of what 44.1 kHz can hold
    let treble = |v: &[f32]| v.as_chunks::<8>().0.iter().map(|w| ((w[0] - 2.0 * w[2] + w[4]) as f64 / 4.0).powi(2)).sum::<f64>();
    for (name, profile, kbps) in [("lc.aac", Profile::Lc, 128_000), ("he.aac", Profile::He, 64_000), ("lc.m4a", Profile::Lc, 128_000), ("he.m4a", Profile::He, 64_000)] {
        let config = Config::new(44_100, 2, Rate::Constant { bits_per_second: kbps }).profile(profile);
        let mut file = Vec::new();
        if name.ends_with("m4a") {
            let mut enc = chelys_mp4::aac::encode::Encoder::new(config).unwrap();
            enc.encode_interleaved(&pcm).unwrap();
            enc.finish(&mut file).unwrap();
        } else {
            let mut enc = Encoder::new(config).unwrap();
            enc.encode_interleaved(&pcm, &mut file).unwrap();
            enc.finish(&mut file);
        }
        let path = dir.join(name);
        std::fs::write(&path, file).unwrap();
        let whole: Vec<f32> = {
            let mut d = player_core::decode::Decoder::open(&path).unwrap();
            let v: Vec<f32> = std::iter::from_fn(|| d.next()).flatten().collect();
            assert_eq!(d.frames, Some(v.len() as u64 / 2), "{name}");
            v
        };
        for ms in [0u64, 50, 1_000, 1_730, 3_000] {
            // before anything has played, and again after
            let mut d = player_core::decode::Decoder::open(&path).unwrap();
            for round in 0..2 {
                d.seek(ms).unwrap();
                let got: Vec<f32> = std::iter::from_fn(|| d.next()).flatten().take(8_820).collect();
                let want = &whole[ms as usize * 441 / 10 * 2..][..8_820]; // 0.1 s
                let err = got.iter().zip(want).map(|(a, b)| ((a - b) as f64).powi(2)).sum::<f64>() / want.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
                let top = 10.0 * (treble(&got) / treble(want)).log10();
                println!("{name} {ms} ms, round {round}: error {:.0} dB, treble {top:+.1} dB", 10.0 * err.max(1e-20).log10());
                assert!(err < if profile == Profile::Lc { 1e-6 } else { 0.1 } && top.abs() < 1.0, "{name} at {ms} ms");
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 5.1 AAC (which starts with the centre) is mixed down right: each speaker on its own side, the centre and the bass on
/// both. Played as surround, each speaker comes alone in its own channel.
#[test]
fn aac_surround_keeps_its_sides() {
    use chelys_aac::{Config, Encoder, Rate};
    let path = std::env::temp_dir().join(format!("player-aac51-{}.aac", std::process::id()));
    // C L R Ls Rs LFE: which of left and right should carry it, and its place in a WAV file's order
    for (from, left, right, place) in [(0, true, true, 2), (1, true, false, 0), (2, false, true, 1), (3, true, false, 4), (4, false, true, 5), (5, true, true, 3)] {
        let mut enc = Encoder::new(Config::new(48_000, 6, Rate::Constant { bits_per_second: 384_000 })).unwrap();
        let pcm: Vec<f32> = (0..48_000).flat_map(|i| std::array::from_fn::<f32, 6, _>(|c| if c == from { (i as f32 * if from == 5 { 0.008 } else { 0.06 }).sin() * 0.5 } else { 0.0 })).collect();
        let mut aac = Vec::new();
        enc.encode_interleaved(&pcm, &mut aac).unwrap();
        enc.finish(&mut aac);
        std::fs::write(&path, aac).unwrap();
        let mut d = player_core::decode::Decoder::open(&path).unwrap();
        let (mut l, mut r) = (0f32, 0f32);
        while let Some(b) = d.next() {
            for f in b.chunks_exact(2) {
                (l, r) = (l.max(f[0].abs()), r.max(f[1].abs()));
            }
        }
        assert_eq!((l > 0.05, r > 0.05), (left, right), "channel {from}: left {l}, right {r}");
        let mut d = player_core::decode::Decoder::open(&path).unwrap();
        d.native = true;
        assert_eq!((d.channels, d.native_channels()), (6, 6));
        let mut peak = [0f32; 6];
        while let Some(b) = d.next() {
            b.iter().enumerate().for_each(|(i, x)| peak[i % 6] = peak[i % 6].max(x.abs()));
        }
        assert_eq!(peak.map(|p| p > 0.05), std::array::from_fn(|c| c == place), "channel {from}: {peak:?}");
    }
    let _ = std::fs::remove_file(path);
}

/// A playlist that is there but can't be read is an error, not an empty playlist to write over; saves leave no part file.
#[test]
fn an_unreadable_playlist_is_not_replaced() {
    let dir = std::env::temp_dir().join(format!("player-plread-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let pl = dir.join("Mix.m3u8");
    std::fs::create_dir_all(&pl).unwrap(); // a folder in its place: opening it for reading fails
    let lib = player_core::library::Library::open(&dir.join("l.sqlite")).unwrap();
    assert!(lib.add_to_playlist(&pl, &[dir.join("a.mp3")]).is_err());
    assert!(lib.playlist_paths(&pl).is_err());
    std::fs::remove_dir(&pl).unwrap();
    lib.save_playlist(&pl, &[dir.join("a.mp3")]).unwrap();
    lib.save_playlist(&pl, &[dir.join("b.mp3"), dir.join("a.mp3")]).unwrap();
    assert!(std::fs::read_to_string(&pl).unwrap().contains("b.mp3"));
    assert!(!dir.join(".part-Mix.m3u8").exists());
    // a backup that fails keeps the one before
    let bak = dir.join("bak.sqlite");
    lib.backup_to(&bak).unwrap();
    lib.backup_to(&bak).unwrap();
    std::fs::create_dir_all(dir.join("bak.sqlite.part/x")).unwrap(); // in the way of the new one
    assert!(lib.backup_to(&bak).is_err());
    player_core::library::Library::check_backup(&bak).unwrap();
    // a backup with a hole in it isn't accepted
    let mut b = std::fs::read(&bak).unwrap();
    let n = b.len();
    b[n / 4..n / 2].fill(0);
    let holed = dir.join("holed.sqlite");
    std::fs::write(&holed, b).unwrap();
    assert!(player_core::library::Library::check_backup(&holed).is_err());
    drop(lib);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Of several songs with one file name, a PC playlist's entry finds the one in the same album folder.
#[test]
fn playlist_entries_pick_the_song_in_their_own_folder() {
    let dir = std::env::temp_dir().join(format!("player-plname-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pl = dir.join("pc.m3u8");
    std::fs::write(&pl, "D:\\Music\\Band\\Second\\01 Intro.mp3\nD:\\Music\\Band\\First\\01 Intro.mp3\n").unwrap();
    let songs = ["/sd/Music/Band/First/01 Intro.mp3", "/sd/Music/Band/Second/01 Intro.mp3"].map(String::from).to_vec();
    let map = std::collections::HashMap::from([("01 intro.mp3".to_string(), songs.clone())]);
    let got = player_core::playlist::parse_playlist(&pl, &map).unwrap();
    assert_eq!(got, [PathBuf::from(&songs[1]), PathBuf::from(&songs[0])]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A moved song keeps its stars; a music folder that can't be read leaves the library as it was; a backup has no
/// logins, and restoring one keeps this device's.
#[test]
fn moved_songs_unreadable_folders_and_logins() {
    use player_core::decode::Tags;
    use player_core::encode::{EncodeFormat, encode_pcm};
    use player_core::library::Library;
    let root = std::env::temp_dir().join(format!("player-moved-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let m = root.join("m");
    std::fs::create_dir_all(m.join("new")).unwrap();
    let pcm = vec![0.1f32; 44_100 * 2];
    encode_pcm(&pcm, 44_100, &Tags { title: "A".into(), ..Tags::default() }, &m.join("a.flac"), EncodeFormat::Flac).unwrap();
    let db = root.join("lib.sqlite");
    let mut lib = Library::open(&db).unwrap();
    lib.update(&m).unwrap();
    let raw = rusqlite::Connection::open(&db).unwrap();
    raw.execute("INSERT INTO stats(path, plays) VALUES(?1, 7)", [m.join("a.flac").to_string_lossy()]).unwrap();
    std::fs::rename(m.join("a.flac"), m.join("new/a.flac")).unwrap();
    lib.update(&m).unwrap();
    let plays = |p: &std::path::Path| raw.query_row("SELECT plays FROM stats WHERE path = ?1", [p.to_string_lossy()], |r| r.get::<_, i64>(0)).ok();
    let now = lib.tracks("all").unwrap()[0].0.clone();
    assert_eq!((plays(std::path::Path::new(&now)), plays(&m.join("a.flac"))), (Some(7), None));

    // stars in the song's own tags don't take the place of what this device knows; the songs of a CUE sheet, all with
    // the sheet's size and time, move too
    let old = m.join("old");
    std::fs::create_dir_all(&old).unwrap();
    encode_pcm(&pcm, 44_100, &Tags { title: "B".into(), ..Tags::default() }, &old.join("b.mp3"), EncodeFormat::Mp3 { kbps: 128 }).unwrap();
    let five = player_core::tagwrite::TagEdit { rating: Some(5), ..Default::default() };
    let rated = player_core::tagwrite::rewrite(&old.join("b.mp3"), &five).unwrap();
    std::fs::write(old.join("b.mp3"), rated).unwrap();
    encode_pcm(&pcm.repeat(2), 44_100, &Tags::default(), &old.join("album.flac"), EncodeFormat::Flac).unwrap();
    std::fs::write(old.join("album.cue"), "FILE \"album.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:01:00\n").unwrap();
    lib.update(&m).unwrap();
    let cue = lib.tracks("all").unwrap().into_iter().find(|t| t.1 == "Two").unwrap().0;
    raw.execute("DELETE FROM rating_imported", []).unwrap();
    for p in [old.join("b.mp3").to_string_lossy().into_owned(), cue.clone()] {
        raw.execute("INSERT OR REPLACE INTO stats(path, plays) VALUES(?1, 9)", [p]).unwrap();
    }
    std::fs::rename(&old, m.join("newer")).unwrap();
    lib.update(&m).unwrap();
    assert_eq!(plays(&m.join("newer").join("b.mp3")), Some(9));
    assert_eq!(plays(std::path::Path::new(&cue.replace("old", "newer"))), Some(9), "{cue}");
    // one song's lyrics out of many in a file don't become the file's
    lib.save_lyrics(&cue.replace("old", "newer"), "la la").unwrap();
    assert!(!m.join("newer/album.lrc").exists());
    std::fs::remove_dir_all(m.join("newer")).unwrap();
    lib.update(&m).unwrap();

    assert!(lib.update(&root.join("card that is out")).is_err());
    assert!(lib.force_rebuild(&root.join("card that is out")).is_err());
    assert_eq!(lib.count().unwrap(), 1);

    lib.set_setting("ha_token", "very-secret-token").unwrap();
    lib.set_setting("theme", "midnight").unwrap();
    lib.set_setting("share_on", "1").unwrap();
    let bak = root.join("bak.sqlite");
    lib.backup_to(&bak).unwrap();
    assert!(!std::fs::read(&bak).unwrap().windows(17).any(|w| w == b"very-secret-token"));
    assert_eq!(Library::open(&bak).unwrap().get_setting("share_on"), None, "sharing without its password");
    Library::keep_logins(&db, &bak).unwrap();
    let back = Library::open(&bak).unwrap();
    assert_eq!((back.get_setting("ha_token").as_deref(), back.get_setting("theme").as_deref()), (Some("very-secret-token"), Some("midnight")));
    drop((lib, raw, back));
    std::fs::remove_dir_all(&root).ok();
}

/// 16-bit audio through FLAC, and TTA seeks, are exact to the sample.
#[test]
fn lossless_conversion_is_bit_exact_and_tta_seeks_to_the_sample() {
    use player_core::decode::{Decoder, Tags};
    use player_core::encode::{EncodeFormat, encode_pcm, transcode_file};
    let dir = std::env::temp_dir().join(format!("player-exact-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pcm: Vec<f32> = (0..44_100 * 3).flat_map(|i| [((i * 7919) % 65_536 - 32_768) as f32 / 32_768.0; 2]).collect();
    let (tta, flac) = (dir.join("a.tta"), dir.join("a.flac"));
    encode_pcm(&pcm, 44_100, &Tags::default(), &tta, EncodeFormat::Tta).unwrap();
    assert_eq!(transcode_file(&tta, &flac, EncodeFormat::Flac, None).unwrap(), 0);
    let mut d = Decoder::open(&flac).unwrap();
    let got: Vec<f32> = std::iter::from_fn(|| d.next()).flatten().collect();
    assert!(got == pcm, "FLAC differs from the original");
    let mut d = Decoder::open(&tta).unwrap();
    d.seek(1500).unwrap();
    assert_eq!(d.next().unwrap()[..200], pcm[66_150 * 2..][..200]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An M4A with an ID3 tag stuck on the front plays; one whose tables claim billions of entries is refused, without
/// taking the memory for them.
#[test]
fn odd_m4a_files() {
    use chelys_aac::{Config, Rate};
    let dir = std::env::temp_dir().join(format!("player-oddm4a-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut enc = chelys_mp4::aac::encode::Encoder::new(Config::new(44_100, 2, Rate::Constant { bits_per_second: 128_000 })).unwrap();
    enc.encode_interleaved(&vec![0.1f32; 88_200]).unwrap();
    let mut mp4 = Vec::new();
    enc.finish(&mut mp4).unwrap();
    let tagged = dir.join("tagged.mp3");
    let mut b = b"ID3\x03\0\0\0\0\x08\0".to_vec();
    b.extend_from_slice(b"TIT2\0\0\0\x05\0\0\0Name");
    b.resize(10 + 1024, 0);
    b.extend_from_slice(&mp4);
    b.extend_from_slice(b"TAG");
    b.resize(b.len() + 125, b' ');
    std::fs::write(&tagged, b).unwrap();
    let mut d = player_core::decode::Decoder::open(&tagged).unwrap();
    assert_eq!(d.tags.title, "Name");
    let whole: usize = std::iter::from_fn(|| d.next()).map(|b| b.len()).sum();
    assert!(whole > 80_000, "{whole}");
    d.seek(500).unwrap();
    assert!(d.next().is_some());
    for (table, count_at) in [(&b"stts"[..], 8), (b"stsc", 8), (b"stco", 8), (b"stsz", 12)] {
        let mut b = mp4.clone();
        let at = b.windows(4).position(|w| w == table).unwrap() + count_at;
        b[at..at + 4].copy_from_slice(&[0xFF; 4]);
        let p = dir.join("broken.m4a");
        std::fs::write(&p, b).unwrap();
        let _ = player_core::decode::Decoder::open(&p); // must come back, whatever it says
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Seeking far into an Opus file skips the way there without decoding it, and lands on the same samples.
#[test]
fn opus_seeks_land_where_decoding_does() {
    use player_core::decode::{Decoder, Tags};
    use player_core::encode::{EncodeFormat, encode_pcm};
    let dir = std::env::temp_dir().join(format!("player-opusseek-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // a rising tone, so every place sounds different
    let pcm: Vec<f32> = (0..48_000 * 12).flat_map(|i| {
        let t = i as f64 / 48_000.0;
        [((200.0 + 50.0 * t) * t * std::f64::consts::TAU).sin() as f32 * 0.5; 2]
    }).collect();
    let p = dir.join("a.opus");
    encode_pcm(&pcm, 48_000, &Tags::default(), &p, EncodeFormat::Opus { kbps: 128 }).unwrap();
    let mut d = Decoder::open(&p).unwrap();
    let all: Vec<f32> = std::iter::from_fn(|| d.next()).flatten().collect();
    assert_eq!(all.len(), pcm.len());
    for ms in [50, 9_000, 3_000] {
        d.seek(ms).unwrap();
        let got: Vec<f32> = std::iter::from_fn(|| d.next()).flatten().collect();
        let want = &all[ms as usize * 96..];
        assert_eq!(got.len(), want.len(), "{ms} ms");
        let off = got.iter().zip(want).take(96_000).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
        assert!(off < 0.02, "{ms} ms: {off}");
    }
    // a damaged page costs its own second, not the rest of the song
    let mut b = std::fs::read(&p).unwrap();
    let mid = b.len() / 2;
    b[mid] ^= 0x55;
    std::fs::write(&p, b).unwrap();
    let mut d = Decoder::open(&p).unwrap();
    let left: usize = std::iter::from_fn(|| d.next()).map(|b| b.len()).sum();
    assert!(left > pcm.len() * 3 / 4, "{left} of {}", pcm.len());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Infinities and NaN in a damaged file of floats don't get out of the decoder.
#[test]
fn broken_floats_are_silenced() {
    let vals = [0.5f32, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.25, 1e30];
    let mut b = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x03\0\x02\0".to_vec();
    b.extend(44_100u32.to_le_bytes());
    b.extend((44_100u32 * 8).to_le_bytes());
    b.extend([8, 0, 32, 0]);
    b.extend(b"data");
    b.extend((vals.len() as u32 * 4 * 1000).to_le_bytes());
    for _ in 0..1000 {
        vals.iter().for_each(|v| b.extend(v.to_le_bytes()));
    }
    let n = b.len() as u32 - 8;
    b[4..8].copy_from_slice(&n.to_le_bytes());
    let p = std::env::temp_dir().join(format!("player-nan-{}.wav", std::process::id()));
    std::fs::write(&p, b).unwrap();
    let mut d = player_core::decode::Decoder::open(&p).unwrap();
    let got: Vec<f32> = std::iter::from_fn(|| d.next()).flatten().collect();
    assert_eq!(got.len(), 6000);
    assert!(got.iter().all(|x| x.abs() <= 16.0) && got[0] == 0.5 && got[4] == -0.25, "{:?}", &got[..6]);
    let _ = std::fs::remove_file(p);
}

/// Adding a song to a playlist keeps the names of its radio stations.
#[test]
fn playlist_edits_keep_stream_names() {
    let dir = std::env::temp_dir().join(format!("player-extinf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pl = dir.join("Radio.m3u");
    std::fs::write(&pl, "#EXTM3U\n#EXTINF:-1,My Station\n#EXTGRP:News\nhttp://example.invalid/live\n").unwrap();
    let lib = player_core::library::Library::open(&dir.join("l.sqlite")).unwrap();
    lib.add_to_playlist(&pl, &[dir.join("a.mp3")]).unwrap();
    let t = std::fs::read_to_string(&pl).unwrap();
    assert!(t.contains("#EXTINF:-1,My Station\n#EXTGRP:News\nhttp://example.invalid/live\n") && t.contains("a.mp3"), "{t}");
    drop(lib);
    let _ = std::fs::remove_dir_all(&dir);
}
