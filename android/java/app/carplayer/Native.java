package app.carplayer;

/** The Rust side (crates/android): the engine, SQLite library browse tree, ratings, and cover art. */
final class Native {
    static { System.loadLibrary("player_android"); }

    static final int PLAY = 0, PAUSE = 1, STOP = 2, NEXT = 3, PREV = 4, SEEK = 5, JUMP = 6, SHUFFLE = 7, REPEAT = 8, SEEK_BY = 9;

    /** Once per process, before anything plays. */
    static native void init(String filesDir, String musicDir);
    /** Kicks off a non-blocking incremental SQLite scan of the music folder. */
    static native void rescan();
    /** SQLite browse children under {@code parent} ("root" for root); lines of id\ttitle\tsubtitle\tplayable(1|0). */
    static native String browse(String parent);
    /** Active queue slice around the current track for MediaSession queue; lines of index\ttitle\tartist. */
    static native String queueItems();
    /** Plays a browse node, track id, "shuffle", or "search\u001f<query>". */
    static native boolean playItem(String id);
    /** One of the constants above; {@code arg} is the SEEK position in ms. */
    static native void cmd(int c, long arg);
    /** Blocks up to {@code ms} for a change past {@code seq}. Tab-separated:
     *  seq state(0 stopped, 1 playing, 2 paused) index posMs durMs path title artist album error liked(1|0) uiPlay(1|0). */
    static native String waitStatus(long seq, long ms);
    static native void purge();
    /** +1 likes the playing track (Car Keepers); -1 dislikes it (cooldown / Review list) and skips. */
    /** Returns what was done, in words ("Liked", "Resting for a month"), for the spoken confirmation. */
    static native String rate(int v);

    /** Takes back the last thumbs up/down; what was undone, for the spoken confirmation. */
    static native String undoRating();
    /** Embedded or folder cover art bytes (JPEG/PNG) for {@code path}, or null if none. */
    static native byte[] art(String path);
    /** Reports live visible Android system bar / cutout / IME insets in physical pixels to the Rust UI. */
    static native void setSystemInsets(int topPx, int bottomPx);
    /** Whether the user enabled auto-hiding the bottom Android navigation bar (immersive transient swipe). */
    static native boolean isAutoHideNav();
    /** Android Back: true if the UI steps back itself, false if the activity should go to the background. */
    static native boolean back();
    /** Android is short of memory: free the UI's cover textures and thumbnails. */
    static native void trimMemory();
    static native String setting(String key);

    /** The system delete dialog's answer: how many files went (0 = refused). */
    static native void filesDeleted(int n);

    /** A fresh copy of the library to save as a backup; "" if it failed. */
    static native String backupSnapshot();

    /** Checks a picked backup file and stages it to replace the library at the next start. */
    static native boolean stageRestore(String path);

    /** Shows a short message in the app. */
    static native void notice(String text);

    /** The system's dark mode (Configuration.uiMode), for following day/night. */
    static native void setNight(boolean night);

    /** Android's playlists for import: "name\tpath\tpath…" per line. */
    static native void importPlaylists(String lists);

    /** A cover image (copied into the app's files) for every song in folder. */
    static native void setCover(String folder, String image);

    /** n files got their new tags through the write-permission dialog (0: refused or failed). */
    static native void filesWritten(int n);

    /** Android's car mode (Android Auto) on or off, for the car profile. */
    static native void setCarMode(boolean on);

    /** Where the sound goes now: "bt", "wired" or "speaker" (for per-device EQ presets). */
    static native void setOutput(String kind);

    /** A text file the user picked: kind says what for ("peq": an AutoEQ ParametricEQ.txt). */
    static native void textPicked(String kind, String name, String text);
    static native void soundFontPicked(String name, String path);
    /** A decoder plug-in the user picked, copied into files/plugins. */
    static native void pluginPicked(String path);
    /** The sweep to play for a room/car measurement. */
    static native float[] roomSweep(int rate);
    /** The mic's recording of that sweep: a correction is fitted for the output in use. */
    static native void roomMeasured(float[] rec, int rate);

    /** Imports the Last.fm CSVs copied into this folder (then removes it). */
    static native void importLastfm(String dir);
}
