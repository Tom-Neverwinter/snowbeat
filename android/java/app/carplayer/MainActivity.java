package app.carplayer;

import android.Manifest;
import android.app.NativeActivity;
import android.content.ContentUris;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.content.pm.PackageManager;
import android.graphics.Insets;
import android.os.Bundle;
import android.os.Environment;
import android.provider.MediaStore;
import android.window.OnBackInvokedDispatcher;
import android.view.View;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.lang.ref.WeakReference;
import java.util.ArrayList;

/** Hosts the Rust egui/eframe phone UI (including the Antigravity snow effect) via NativeActivity while ensuring
 *  runtime media/notification permissions, live WindowInsets safe-area reporting, auto-hiding bottom soft navigation
 *  buttons, and keeping PlaybackService active in the same process. */
public class MainActivity extends NativeActivity {
    private static final String[] PERMS = {
        Manifest.permission.READ_MEDIA_AUDIO,
        Manifest.permission.POST_NOTIFICATIONS
    };

    /** A voice-search intent, run in onResume: services may only start once the activity is visible. */
    private Intent pendingSearch;

    private static volatile WeakReference<MainActivity> activeInstance = new WeakReference<>(null);
    /** Between onResume and onPause: the floating remote hides and the lock-screen pop-up isn't needed. */
    static volatile boolean inFront;

    private static final int REQ_DELETE = 41;
    /** How many files the open delete dialog covers. */
    private static int pendingDeleteCount;

    /**
     * Called from Rust (any thread): deletes music files through the system's own confirmation dialog, which an app
     * needs for files it didn't create. Paths are joined by newlines. Answers with Native.filesDeleted.
     */
    /** Called from native code (and at resume): "portrait" or "landscape" locks the screen that way, else it follows the phone. */
    public void setRotation(String how) {
        int o = "portrait".equals(how) ? android.content.pm.ActivityInfo.SCREEN_ORIENTATION_USER_PORTRAIT
                : "landscape".equals(how) ? android.content.pm.ActivityInfo.SCREEN_ORIENTATION_USER_LANDSCAPE
                : android.content.pm.ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED;
        runOnUiThread(() -> setRequestedOrientation(o));
    }

    /** Called from native code: "1" keeps the screen on, anything else lets it sleep. */
    public void keepScreenOn(String on) {
        runOnUiThread(() -> {
            if ("1".equals(on)) getWindow().addFlags(android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
            else getWindow().clearFlags(android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        });
    }

    /** The MediaStore entry of a music file, or null. */
    private Uri mediaUri(String path) {
        Uri coll = MediaStore.Audio.Media.EXTERNAL_CONTENT_URI;
        try (Cursor c = getContentResolver().query(coll, new String[] {MediaStore.Audio.Media._ID},
                MediaStore.Audio.Media.DATA + "=?", new String[] {path}, null)) {
            return c != null && c.moveToFirst() ? ContentUris.withAppendedId(coll, c.getLong(0)) : null;
        }
    }

    public void shareTrack(String path) {
        runOnUiThread(() -> {
            Uri u = mediaUri(path);
            if (u == null) {
                Native.notice("Android doesn't list this file yet; try again after a rescan");
                return;
            }
            Intent send = new Intent(Intent.ACTION_SEND).setType("audio/*").putExtra(Intent.EXTRA_STREAM, u)
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
            startActivity(Intent.createChooser(send, null));
        });
    }

    /** An update the user still has to allow Snowbeat to install (Settings → Install unknown apps); retried on return. */
    private String pendingUpdate;

    /** Installs a downloaded, checksum-checked release APK through the system installer, which asks the user first
     *  and only accepts an APK signed with the same key as this app. */
    public void installUpdate(String path) {
        runOnUiThread(() -> {
            if (!getPackageManager().canRequestPackageInstalls()) {
                pendingUpdate = path;
                Native.notice("Allow Snowbeat to install updates, then come back");
                startActivity(new Intent(android.provider.Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:" + getPackageName())));
                return;
            }
            pendingUpdate = null;
            new Thread(() -> commitUpdate(path), "install-update").start(); // it copies the whole APK
        });
    }

    private void commitUpdate(String path) {
        android.content.pm.PackageInstaller pi = getPackageManager().getPackageInstaller();
        android.content.pm.PackageInstaller.SessionParams params =
                new android.content.pm.PackageInstaller.SessionParams(android.content.pm.PackageInstaller.SessionParams.MODE_FULL_INSTALL);
        params.setAppPackageName(getPackageName());
        File apk = new File(path);
        try {
            int id = pi.createSession(params);
            try (android.content.pm.PackageInstaller.Session session = pi.openSession(id)) {
                try (InputStream in = new FileInputStream(apk); OutputStream out = session.openWrite("base.apk", 0, apk.length())) {
                    byte[] buf = new byte[1 << 16];
                    for (int n; (n = in.read(buf)) > 0; ) out.write(buf, 0, n);
                    session.fsync(out);
                }
                // the installer's answer comes back as a broadcast to this app only (not a second activity: #229)
                String action = getPackageName() + ".UPDATE_STATUS";
                registerReceiver(new android.content.BroadcastReceiver() {
                    @Override
                    public void onReceive(android.content.Context c, Intent i) {
                        int status = i.getIntExtra(android.content.pm.PackageInstaller.EXTRA_STATUS, -999);
                        if (status == android.content.pm.PackageInstaller.STATUS_PENDING_USER_ACTION) {
                            Intent confirm = i.getParcelableExtra(Intent.EXTRA_INTENT, Intent.class);
                            if (confirm != null) startActivity(confirm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
                            return;
                        }
                        try { unregisterReceiver(this); } catch (IllegalArgumentException ignored) { }
                        if (status != android.content.pm.PackageInstaller.STATUS_SUCCESS) {
                            String why = i.getStringExtra(android.content.pm.PackageInstaller.EXTRA_STATUS_MESSAGE);
                            Native.notice(status == android.content.pm.PackageInstaller.STATUS_FAILURE_ABORTED
                                    ? "Update cancelled" : "Update failed" + (why == null ? "" : ": " + why));
                        }
                    }
                }, new android.content.IntentFilter(action), RECEIVER_NOT_EXPORTED);
                android.app.PendingIntent done = android.app.PendingIntent.getBroadcast(this, id,
                        new Intent(action).setPackage(getPackageName()),
                        android.app.PendingIntent.FLAG_MUTABLE | android.app.PendingIntent.FLAG_UPDATE_CURRENT);
                session.commit(done.getIntentSender());
            }
        } catch (Exception e) {
            Native.notice("Update failed: " + e.getMessage());
        }
    }

    /** Shown over the lock screen: "Show over the lock screen" or "Pop up over the lock screen". */
    private static boolean overLock() {
        return "1".equals(Native.setting("lock_player")) || "1".equals(Native.setting("lock_popup"));
    }

    /** The floating remote and the lock-screen pop-up need "Display over other apps": its settings page, if not yet allowed. */
    private static final int BT_PERMISSION = 77;
    private static final int MIC_PERMISSION = 78;

    /** Called from Rust: measures the room/car (asks for the mic first). */
    /** Called from Rust: show ("") or set ("<codec type> [LDAC quality]") the Bluetooth codec through Shizuku (#167),
     *  which runs ShellCodec from this APK with the shell's rights. The answer comes back as a notice. */
    public void btCodec(String args) {
        new Thread(() -> {
            try {
                if (!rikka.shizuku.Shizuku.pingBinder()) {
                    Native.notice("Shizuku isn't running: install Shizuku from the Play Store, start it, then try again");
                    return;
                }
                if (rikka.shizuku.Shizuku.checkSelfPermission() != PackageManager.PERMISSION_GRANTED) {
                    rikka.shizuku.Shizuku.addRequestPermissionResultListener(new rikka.shizuku.Shizuku.OnRequestPermissionResultListener() {
                        @Override public void onRequestPermissionResult(int code, int result) {
                            rikka.shizuku.Shizuku.removeRequestPermissionResultListener(this);
                            if (result == PackageManager.PERMISSION_GRANTED) btCodec(args);
                            else Native.notice("Shizuku access refused: the codec stays as it is");
                        }
                    });
                    rikka.shizuku.Shizuku.requestPermission(79);
                    return;
                }
                String cmd = "CLASSPATH=" + getApplicationInfo().sourceDir + " app_process / app.carplayer.ShellCodec " + args.replaceAll("[^0-9 ]", "");
                // newProcess is private in Shizuku 13 but still there; it's how a client runs a command as the shell
                java.lang.reflect.Method m = rikka.shizuku.Shizuku.class.getDeclaredMethod("newProcess", String[].class, String[].class, String.class);
                m.setAccessible(true);
                java.lang.Process p = (java.lang.Process) m.invoke(null, new String[] {"sh", "-c", cmd}, null, null);
                String out = "";
                try (java.io.BufferedReader r = new java.io.BufferedReader(new java.io.InputStreamReader(p.getInputStream()))) {
                    for (String l; (l = r.readLine()) != null; ) if (l.startsWith("OK ") || l.startsWith("ERR ")) out = l;
                }
                p.waitFor();
                Native.notice(out.startsWith("OK ") ? out.substring(3) : out.isEmpty() ? "The codec change didn't answer" : out.substring(4));
            } catch (Throwable t) {
                Native.notice("Shizuku: " + t);
            }
        }, "bt-codec").start();
    }

    public void measureRoom(String unused) {
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[] {Manifest.permission.RECORD_AUDIO}, MIC_PERMISSION);
            return;
        }
        if (measuring.compareAndSet(false, true)) new Thread(this::measure, "measure").start();
    }

    private final java.util.concurrent.atomic.AtomicBoolean measuring = new java.util.concurrent.atomic.AtomicBoolean();

    /** Plays the sweep on whatever the music plays on (the car over Bluetooth) and records it with the phone's own mic. */
    private void measure() {
        final int rate = 48000;
        android.media.AudioManager vol = getSystemService(android.media.AudioManager.class);
        if (vol.isStreamMute(android.media.AudioManager.STREAM_MUSIC) || vol.getStreamVolume(android.media.AudioManager.STREAM_MUSIC) == 0) {
            Native.notice("The media volume is off: turn it up to a normal listening level, then measure");
            measuring.set(false);
            return;
        }
        Native.cmd(1, 0); // pause the music
        Native.notice("Measuring: you'll hear a rising tone for 5 seconds; keep quiet…");
        float[] out = Native.roomSweep(rate); // silence, the sweep, silence
        float[] rec = new float[out.length + rate]; // and a second more: Bluetooth's delay
        android.media.AudioRecord r = null;
        android.media.AudioTrack t = null;
        try {
            android.media.AudioManager am = getSystemService(android.media.AudioManager.class);
            // raw mic, no noise suppression or auto gain, where the phone offers it
            int src = "true".equals(am.getProperty(android.media.AudioManager.PROPERTY_SUPPORT_AUDIO_SOURCE_UNPROCESSED))
                    ? android.media.MediaRecorder.AudioSource.UNPROCESSED : android.media.MediaRecorder.AudioSource.VOICE_RECOGNITION;
            r = new android.media.AudioRecord.Builder().setAudioSource(src)
                    .setAudioFormat(new android.media.AudioFormat.Builder().setEncoding(android.media.AudioFormat.ENCODING_PCM_FLOAT)
                            .setSampleRate(rate).setChannelMask(android.media.AudioFormat.CHANNEL_IN_MONO).build())
                    .setBufferSizeInBytes(rate * 4).build();
            // the phone's mic, never the car's or a headset's
            for (android.media.AudioDeviceInfo d : am.getDevices(android.media.AudioManager.GET_DEVICES_INPUTS)) {
                if (d.getType() == android.media.AudioDeviceInfo.TYPE_BUILTIN_MIC) r.setPreferredDevice(d);
            }
            t = new android.media.AudioTrack.Builder()
                    .setAudioAttributes(new android.media.AudioAttributes.Builder().setUsage(android.media.AudioAttributes.USAGE_MEDIA)
                            .setContentType(android.media.AudioAttributes.CONTENT_TYPE_MUSIC).build())
                    .setAudioFormat(new android.media.AudioFormat.Builder().setEncoding(android.media.AudioFormat.ENCODING_PCM_FLOAT)
                            .setSampleRate(rate).setChannelMask(android.media.AudioFormat.CHANNEL_OUT_MONO).build())
                    .setTransferMode(android.media.AudioTrack.MODE_STREAM).setBufferSizeInBytes(rate * 4).build();
            r.startRecording();
            t.play();
            final android.media.AudioTrack track = t;
            Thread writer = new Thread(() -> track.write(out, 0, out.length, android.media.AudioTrack.WRITE_BLOCKING), "sweep");
            writer.start();
            int got = 0;
            while (got < rec.length) {
                int n = r.read(rec, got, rec.length - got, android.media.AudioRecord.READ_BLOCKING);
                if (n <= 0) break;
                got += n;
            }
            writer.join();
            // only what was recorded: a read that failed part way is "stopped early", not a quiet sweep
            Native.roomMeasured(got == rec.length ? rec : java.util.Arrays.copyOf(rec, got), rate);
        } catch (Throwable e) {
            android.util.Log.w("carplayer", "measure", e);
            Native.notice("Couldn't measure: " + e.getMessage());
        } finally {
            if (t != null) t.release();
            if (r != null) r.release();
            measuring.set(false);
        }
    }

    /** The format line wants the Bluetooth codec, which Android only tells apps with "Nearby devices". */
    public void requestBluetooth(String unused) {
        runOnUiThread(() -> {
            if (checkSelfPermission(android.Manifest.permission.BLUETOOTH_CONNECT) != PackageManager.PERMISSION_GRANTED) {
                requestPermissions(new String[] {android.Manifest.permission.BLUETOOTH_CONNECT}, BT_PERMISSION);
            }
        });
    }

    /** The setting "Play when Bluetooth audio connects": "1" on, "0" off. */
    public void playOnBluetooth(String on) {
        BluetoothReceiver.enable(this, "1".equals(on));
        if ("1".equals(on)) requestBluetooth("");
    }

    public void requestOverlay(String unused) {
        runOnUiThread(() -> {
            if (android.provider.Settings.canDrawOverlays(this)) return;
            Native.notice("Find Snowbeat in the list, allow it to display over other apps, then come back");
            startActivity(new Intent(android.provider.Settings.ACTION_MANAGE_OVERLAY_PERMISSION, Uri.parse("package:" + getPackageName())));
        });
    }

    /** Static, like the share it is for: both outlive the window. */
    private static android.net.wifi.WifiManager.MulticastLock multicast;
    private static final int LAN_PERMISSION = 7;

    /** "1": hold a multicast lock so DLNA searches reach the network share; "0": let go. */
    public void multicastLock(String on) {
        runOnUiThread(() -> {
            if (multicast == null) {
                multicast = getApplicationContext().getSystemService(android.net.wifi.WifiManager.class).createMulticastLock("snowbeat-share");
                multicast.setReferenceCounted(false);
            }
            // newer Android blocks the local network, both ways, until the user allows it
            String lan = "android.permission.ACCESS_LOCAL_NETWORK";
            if ("1".equals(on) && checkSelfPermission(lan) != PackageManager.PERMISSION_GRANTED) {
                requestPermissions(new String[] {lan}, LAN_PERMISSION);
            }
            if ("1".equals(on)) multicast.acquire();
            else if (multicast.isHeld()) multicast.release();
        });
    }

    public void requestAllFiles(String unused) {
        runOnUiThread(() -> {
            if (android.os.Environment.isExternalStorageManager()) {
                Native.notice("Snowbeat can already read every file; tap Rescan");
                return;
            }
            Native.notice("Allow Snowbeat access to all files, come back and tap Rescan");
            startActivity(new Intent(android.provider.Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, Uri.parse("package:" + getPackageName())));
        });
    }

    /** "kind\npath": kind is ringtone, notification or alarm. */
    public void setSound(String arg) {
        String[] a = arg.split("\n", 2);
        if (a.length < 2) return;
        runOnUiThread(() -> {
            if (!android.provider.Settings.System.canWrite(this)) {
                Native.notice("Allow Snowbeat to modify system settings, then try again");
                startActivity(new Intent(android.provider.Settings.ACTION_MANAGE_WRITE_SETTINGS, Uri.parse("package:" + getPackageName())));
                return;
            }
            Uri u = mediaUri(a[1]);
            if (u == null) {
                Native.notice("Android doesn't list this file yet; try again after a rescan");
                return;
            }
            int type = "alarm".equals(a[0]) ? android.media.RingtoneManager.TYPE_ALARM
                : "notification".equals(a[0]) ? android.media.RingtoneManager.TYPE_NOTIFICATION
                : android.media.RingtoneManager.TYPE_RINGTONE;
            try {
                android.media.RingtoneManager.setActualDefaultRingtoneUri(this, type, u);
                Native.notice("Set as " + a[0] + " sound");
            } catch (RuntimeException e) {
                Native.notice("Couldn't set it: " + e.getMessage());
            }
        });
    }

    /** Reads Android's MediaStore playlists (other players' lists) and hands them to the app to save as M3U. */
    @SuppressWarnings("deprecation") // MediaStore.Audio.Playlists is deprecated but still where other players keep them
    public void importSystemPlaylists(String unused) {
        new Thread(() -> {
            StringBuilder out = new StringBuilder();
            android.content.ContentResolver cr = getContentResolver();
            String[] cols = {android.provider.MediaStore.Audio.Playlists._ID, android.provider.MediaStore.Audio.Playlists.NAME};
            try (android.database.Cursor c = cr.query(android.provider.MediaStore.Audio.Playlists.EXTERNAL_CONTENT_URI, cols, null, null, null)) {
                while (c != null && c.moveToNext()) {
                    long id = c.getLong(0);
                    StringBuilder line = new StringBuilder(c.getString(1).replace('\t', ' ').replace('\n', ' '));
                    Uri members = android.provider.MediaStore.Audio.Playlists.Members.getContentUri("external", id);
                    String[] mc = {android.provider.MediaStore.Audio.Playlists.Members.DATA};
                    try (android.database.Cursor m = cr.query(members, mc, null, null, android.provider.MediaStore.Audio.Playlists.Members.PLAY_ORDER)) {
                        while (m != null && m.moveToNext()) {
                            String p = m.getString(0);
                            if (p != null) line.append('\t').append(p);
                        }
                    }
                    out.append(line).append('\n');
                }
            } catch (RuntimeException e) {
                Native.notice("Couldn't read Android's playlists: " + e.getMessage());
                return;
            }
            Native.importPlaylists(out.toString());
        }, "import-playlists").start();
    }

    public void showOutputSwitcher(String unused) {
        runOnUiThread(() -> android.media.MediaRouter2.getInstance(this).showSystemOutputSwitcher());
    }

    public void requestDelete(String joined) {
        new Thread(() -> { // a look-up for each song
            ArrayList<Uri> uris = new ArrayList<>();
            for (String p : joined.split("\n")) {
                Uri u = mediaUri(p);
                if (u != null) uris.add(u);
            }
            runOnUiThread(() -> askToDelete(uris));
        }, "delete-lookup").start();
    }

    private void askToDelete(ArrayList<Uri> uris) {
        if (uris.isEmpty()) {
            Native.filesDeleted(0);
            return;
        }
        try {
            pendingDeleteCount = uris.size();
            startIntentSenderForResult(MediaStore.createDeleteRequest(getContentResolver(), uris).getIntentSender(),
                    REQ_DELETE, null, 0, 0, 0);
        } catch (Exception e) {
            Native.filesDeleted(0);
        }
    }

    private static final int REQ_BACKUP = 42, REQ_RESTORE = 43, REQ_LASTFM = 44, REQ_COVER = 45, REQ_WRITE = 46, REQ_TEXT = 47, REQ_SF = 48, REQ_PLUGIN = 49;
    private static String pendingTextKind;

    /** Called from Rust: the system file picker for a SoundFont (.sf2), copied into the app (it can't read other files). */
    public void pickSoundFont(String unused) {
        runOnUiThread(() -> startActivityForResult(new Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE).setType("*/*"), REQ_SF));
    }

    /** Called from Rust: the file picker for a decoder plug-in (.so); it's copied into the app's own plug-ins folder,
     *  the only place it can be loaded from. */
    public void pickPlugin(String unused) {
        runOnUiThread(() -> startActivityForResult(new Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE).setType("*/*"), REQ_PLUGIN));
    }

    /** The system file picker for a text file; its contents go back to the app as Native.textPicked(kind, …). */
    public void pickText(String kind) {
        runOnUiThread(() -> {
            pendingTextKind = kind;
            Intent i = new Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE).setType("text/*");
            startActivityForResult(i, REQ_TEXT);
        });
    }
    /** Files waiting for write permission: their MediaStore uri and the staged new contents. Static, as this window may
     *  be replaced by another while Android's question is open, and the answer goes to that one. */
    private static final ArrayList<Uri> pendingWriteUris = new ArrayList<>();
    private static final ArrayList<String> pendingWriteFiles = new ArrayList<>();
    private static final ArrayList<String> pendingWriteSongs = new ArrayList<>();
    /** Android's question about them is open. */
    private static boolean writeAsked;

    /** "path\tstaged\n…": asks to change these files (one system dialog), then copies the staged contents in. */
    public void writeFiles(String joined) {
        // Rust calls from a thread of its own, so these look-ups (one a song) don't hold up the window
        ArrayList<Uri> uris = new ArrayList<>();
        ArrayList<String> files = new ArrayList<>(), songs = new ArrayList<>();
        for (String line : joined.split("\n")) {
            String[] f = line.split("\t", 2);
            Uri u = f.length == 2 ? mediaUri(f[0]) : null;
            if (u != null) {
                uris.add(u);
                files.add(f[1]);
                songs.add(f[0]);
            }
        }
        runOnUiThread(() -> {
            if (uris.isEmpty() || isFinishing() || isDestroyed()) {
                Native.filesWritten(0);
                return;
            }
            pendingWriteUris.clear();
            pendingWriteFiles.clear();
            pendingWriteSongs.clear();
            pendingWriteUris.addAll(uris);
            pendingWriteFiles.addAll(files);
            pendingWriteSongs.addAll(songs);
            try {
                writeAsked = true;
                startIntentSenderForResult(MediaStore.createWriteRequest(getContentResolver(), pendingWriteUris).getIntentSender(),
                        REQ_WRITE, null, 0, 0, 0);
            } catch (Exception e) {
                writeAsked = false;
                Native.filesWritten(0);
            }
        });
    }
    private static String pendingCoverFolder;

    /** Android's photo picker (no permission needed); the chosen image becomes the folder's cover. */
    public void pickCover(String folder) {
        runOnUiThread(() -> {
            pendingCoverFolder = folder;
            Intent i = new Intent(android.provider.MediaStore.ACTION_PICK_IMAGES).setType("image/*");
            startActivityForResult(i, REQ_COVER);
        });
    }

    /** Called from Rust: "backup" opens Save as, "restore" opens a file to load. Answers through Native. */
    public void pickBackupFile(String mode) {
        runOnUiThread(() -> {
            Intent i;
            if ("backup".equals(mode)) {
                i = new Intent(Intent.ACTION_CREATE_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE).setType("application/octet-stream")
                        .putExtra(Intent.EXTRA_TITLE, "snowbeat-backup-" + new java.text.SimpleDateFormat("yyyy-MM-dd", java.util.Locale.US).format(new java.util.Date()) + ".sqlite");
            } else {
                i = new Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE).setType("*/*")
                        .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, "lastfm".equals(mode));
            }
            try {
                startActivityForResult(i, "backup".equals(mode) ? REQ_BACKUP : "lastfm".equals(mode) ? REQ_LASTFM : REQ_RESTORE);
            } catch (Exception e) {
                Native.notice("No file picker available");
            }
        });
    }

    /** Copies the picked Last.fm CSVs (by their own names) into a folder and hands it to Rust. */
    private void importLastfm(Intent data) {
        ArrayList<Uri> uris = new ArrayList<>();
        if (data.getClipData() != null) {
            for (int k = 0; k < data.getClipData().getItemCount(); k++) uris.add(data.getClipData().getItemAt(k).getUri());
        } else if (data.getData() != null) {
            uris.add(data.getData());
        }
        new Thread(() -> {
            File dir = new File(getCacheDir(), "lastfm-import");
            dir.mkdirs();
            try {
                for (Uri u : uris) {
                    String name = "file.csv";
                    try (Cursor c = getContentResolver().query(u, new String[] {android.provider.OpenableColumns.DISPLAY_NAME}, null, null, null)) {
                        if (c != null && c.moveToFirst()) name = new File(c.getString(0)).getName();
                    }
                    try (InputStream in = getContentResolver().openInputStream(u); OutputStream out = new FileOutputStream(new File(dir, name))) {
                        copy(in, out);
                    }
                }
                Native.importLastfm(dir.getPath());
            } catch (Exception e) {
                Native.notice("Could not read the Last.fm files: " + e.getMessage());
            }
        }, "lastfm-copy").start();
    }

    private static void copy(InputStream in, OutputStream out) throws java.io.IOException {
        byte[] buf = new byte[1 << 16];
        for (int n; (n = in.read(buf)) > 0; ) out.write(buf, 0, n);
    }

    @Override
    protected void onActivityResult(int req, int result, Intent data) {
        super.onActivityResult(req, result, data);
        if (req == REQ_DELETE) Native.filesDeleted(result == RESULT_OK ? pendingDeleteCount : 0);
        if (req == REQ_PLUGIN) {
            if (result != RESULT_OK || data == null || data.getData() == null) return;
            Uri uri = data.getData();
            new Thread(() -> {
                String name = "plugin.so";
                try (android.database.Cursor c = getContentResolver().query(uri, new String[] {android.provider.OpenableColumns.DISPLAY_NAME}, null, null, null)) {
                    if (c != null && c.moveToFirst()) name = c.getString(0);
                }
                name = name.replaceAll("[^A-Za-z0-9._-]", "_");
                if (!name.endsWith(".so")) {
                    Native.notice(name + " isn't a plug-in (.so)");
                    return;
                }
                File dir = new File(getFilesDir(), "plugins");
                dir.mkdirs();
                File out = new File(dir, name), tmp = new File(dir, name + ".part");
                try (InputStream in = getContentResolver().openInputStream(uri); OutputStream o = new FileOutputStream(tmp)) {
                    copy(in, o);
                } catch (Exception e) {
                    tmp.delete();
                    Native.notice("Couldn't copy " + name + ": " + e.getMessage());
                    return;
                }
                if (!tmp.renameTo(out)) {
                    tmp.delete();
                    Native.notice("Couldn't keep " + name);
                    return;
                }
                out.setReadOnly(); // code the app loads shouldn't stay writable
                Native.pluginPicked(out.getPath());
            }, "plugin-copy").start();
            return;
        }
        if (req == REQ_SF) {
            if (result != RESULT_OK || data == null || data.getData() == null) return;
            Uri uri = data.getData();
            new Thread(() -> {
                String name = "SoundFont";
                try (android.database.Cursor c = getContentResolver().query(uri, new String[] {android.provider.OpenableColumns.DISPLAY_NAME}, null, null, null)) {
                    if (c != null && c.moveToFirst()) name = c.getString(0);
                }
                File out = new File(getFilesDir(), "soundfont.sf2"), tmp = new File(getFilesDir(), "soundfont.sf2.part");
                try (InputStream in = getContentResolver().openInputStream(uri); OutputStream o = new FileOutputStream(tmp)) {
                    copy(in, o);
                } catch (Exception e) {
                    tmp.delete();
                    Native.notice("Couldn't copy " + name + ": " + e.getMessage());
                    return;
                }
                if (!tmp.renameTo(out)) {
                    Native.notice("Couldn't keep " + name);
                    return;
                }
                Native.soundFontPicked(name, out.getPath());
            }, "sf2-copy").start();
            return;
        }
        if (req == REQ_TEXT) {
            String kind = pendingTextKind;
            if (result != RESULT_OK || data == null || data.getData() == null || kind == null) return;
            Uri uri = data.getData();
            new Thread(() -> {
                String name = "file";
                try (android.database.Cursor c = getContentResolver().query(uri, new String[] {android.provider.OpenableColumns.DISPLAY_NAME}, null, null, null)) {
                    if (c != null && c.moveToFirst()) name = c.getString(0);
                }
                try (InputStream in = getContentResolver().openInputStream(uri)) {
                    byte[] b = in.readNBytes(256 * 1024); // a text file, not a song
                    Native.textPicked(kind, name, new String(b, java.nio.charset.StandardCharsets.UTF_8));
                } catch (Exception e) {
                    Native.notice("Couldn't read " + name + ": " + e.getMessage());
                }
            }, "text-pick").start();
            return;
        }
        if (req == REQ_WRITE) {
            writeAsked = false;
            ArrayList<Uri> uris = new ArrayList<>(pendingWriteUris);
            ArrayList<String> files = new ArrayList<>(pendingWriteFiles);
            ArrayList<String> songs = new ArrayList<>(pendingWriteSongs);
            if (result != RESULT_OK) {
                Native.filesWritten(0);
                return;
            }
            new Thread(() -> {
                int n = 0;
                for (int k = 0; k < uris.size(); k++) {
                    try {
                        File staged = new File(files.get(k));
                        if (new File(songs.get(k)).getUsableSpace() < staged.length()) throw new IOException("not enough free space");
                        // opening the song empties it: from here until it's whole again the staged copy is the only
                        // good one, and its name says so (CoreContext.finish_tag_writes puts it in next time)
                        File busy = new File(staged.getPath().replaceFirst("\\.bin$", ".busy"));
                        if (!staged.equals(busy) && !staged.renameTo(busy)) throw new IOException("can't rename the staged copy");
                        try (InputStream in = new FileInputStream(busy); OutputStream o = getContentResolver().openOutputStream(uris.get(k), "wt")) {
                            copy(in, o);
                        }
                        busy.delete();
                        n++;
                    } catch (Exception e) {
                        Native.notice("Couldn't save tags: " + e.getMessage());
                    }
                }
                Native.filesWritten(n);
            }, "tag-write").start();
            return;
        }
        if (req == REQ_COVER) {
            String folder = pendingCoverFolder;
            pendingCoverFolder = null;
            if (result != RESULT_OK || data == null || data.getData() == null || folder == null) return;
            Uri uri = data.getData();
            new Thread(() -> {
                File dir = new File(getFilesDir(), "covers");
                dir.mkdirs();
                File out = new File(dir, Integer.toHexString(folder.hashCode()) + "-" + System.currentTimeMillis() + ".jpg");
                // re-saved as a JPEG of at most 1000 px: the photo picker may hand over HEIC or WebP, and phone photos are huge
                try (InputStream in = getContentResolver().openInputStream(uri); OutputStream o = new FileOutputStream(out)) {
                    android.graphics.Bitmap bmp = android.graphics.BitmapFactory.decodeStream(in);
                    if (bmp == null) throw new java.io.IOException("not an image Android can read");
                    float k = Math.min(1f, 1000f / Math.max(bmp.getWidth(), bmp.getHeight()));
                    if (k < 1f) bmp = android.graphics.Bitmap.createScaledBitmap(bmp, Math.round(bmp.getWidth() * k), Math.round(bmp.getHeight() * k), true);
                    bmp.compress(android.graphics.Bitmap.CompressFormat.JPEG, 90, o);
                    Native.setCover(folder, out.getPath());
                } catch (Exception e) {
                    Native.notice("Couldn't read that image: " + e.getMessage());
                }
            }, "cover-copy").start();
            return;
        }
        if (req == REQ_LASTFM && result == RESULT_OK && data != null) {
            importLastfm(data);
            return;
        }
        if ((req != REQ_BACKUP && req != REQ_RESTORE) || result != RESULT_OK || data == null || data.getData() == null) return;
        Uri uri = data.getData();
        new Thread(() -> {
            try {
                if (req == REQ_BACKUP) {
                    String snap = Native.backupSnapshot();
                    if (snap.isEmpty()) throw new java.io.IOException("snapshot failed");
                    try (InputStream in = new FileInputStream(snap); OutputStream out = getContentResolver().openOutputStream(uri, "wt")) {
                        copy(in, out);
                    }
                    new File(snap).delete();
                    Native.notice("Backup saved");
                } else {
                    File tmp = new File(getCacheDir(), "restore-in.sqlite");
                    try (InputStream in = getContentResolver().openInputStream(uri); OutputStream out = new FileOutputStream(tmp)) {
                        copy(in, out);
                    }
                    if (Native.stageRestore(tmp.getPath())) runOnUiThread(this::closeForRestore);
                }
            } catch (Exception e) {
                Native.notice((req == REQ_BACKUP ? "Backup failed: " : "Could not read the backup: ") + e.getMessage());
            }
        }, "backup-copy").start();
    }

    /** The staged backup replaces the library when the process next starts, so the whole app closes now. */
    private void closeForRestore() {
        android.widget.Toast.makeText(this, "Backup restored. Open Snowbeat again to use it.", android.widget.Toast.LENGTH_LONG).show();
        stopService(new Intent(this, PlaybackService.class));
        finishAndRemoveTask();
        // at once: a closed app is frozen within moments, and a delayed exit never runs
        android.os.Process.killProcess(android.os.Process.myPid());
    }

    @Override
    protected void onCreate(Bundle b) {
        activeInstance = new WeakReference<>(this);
        String music = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_MUSIC).getPath();
        Native.init(getFilesDir().getPath(), music);
        super.onCreate(b);

        setupInsetsAndBars();
        // targetSdk 36 gets no onBackPressed or BACK key (predictive back): ask the UI, else keep playing in the background
        getOnBackInvokedDispatcher().registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, () -> {
            if (!Native.back()) moveTaskToBack(true);
        });
        // opened again from Recents, Android hands back what the task was first started with, played long ago
        boolean again = b != null || (getIntent().getFlags() & Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0;
        pendingSearch = again ? null : getIntent();

        for (String p : PERMS) {
            if (checkSelfPermission(p) != PackageManager.PERMISSION_GRANTED) {
                requestPermissions(PERMS, 1);
                break;
            }
        }
    }

    private void setupInsetsAndBars() {
        View decor = getWindow().getDecorView();
        decor.setOnApplyWindowInsetsListener((v, insets) -> {
            Insets top = insets.getInsets(WindowInsets.Type.statusBars() | WindowInsets.Type.displayCutout());
            Insets bot = insets.getInsets(WindowInsets.Type.navigationBars() | WindowInsets.Type.ime());
            android.util.Log.i("Snowbeat", "insets top " + top.top + " bottom " + bot.bottom + " navVisible " + insets.isVisible(WindowInsets.Type.navigationBars()));
            Native.setSystemInsets(Math.max(0, top.top), Math.max(0, bot.bottom));
            return insets;
        });
        applyNavMode(Native.isAutoHideNav());
        decor.requestApplyInsets();
    }

    private void applyNavMode(boolean autoHide) {
        WindowInsetsController ctrl = getWindow().getInsetsController();
        if (ctrl == null) return;
        if (autoHide) {
            ctrl.setSystemBarsBehavior(WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
            ctrl.hide(WindowInsets.Type.navigationBars());
        } else {
            ctrl.show(WindowInsets.Type.navigationBars());
        }
        getWindow().getDecorView().requestApplyInsets();
    }

    static void syncNavBarFromSettings(boolean autoHide) {
        MainActivity act = activeInstance.get();
        if (act != null) {
            act.runOnUiThread(() -> act.applyNavMode(autoHide));
        }
    }

    /** Long-press volume keys: the press being held, and whether it already skipped. */
    private boolean volHeld, volSkipped;

    /** With "vol_skip" on: a long press of volume up/down skips to the next/previous song, a short press
     * changes the volume as usual. Only while the app is on screen: Android gives apps no volume keys otherwise. */
    @Override
    public boolean dispatchKeyEvent(android.view.KeyEvent e) {
        int k = e.getKeyCode();
        // media keys (headset, car, keyboard) while Snowbeat is in front: NativeActivity would hand them to the UI,
        // which ignores them, so they never reached the media session
        if (android.view.KeyEvent.isMediaSessionKey(k)) {
            getSystemService(android.media.AudioManager.class).dispatchMediaKeyEvent(e);
            return true;
        }
        if (k != android.view.KeyEvent.KEYCODE_VOLUME_UP && k != android.view.KeyEvent.KEYCODE_VOLUME_DOWN) {
            return super.dispatchKeyEvent(e);
        }
        boolean up = k == android.view.KeyEvent.KEYCODE_VOLUME_UP;
        if (e.getAction() == android.view.KeyEvent.ACTION_DOWN) {
            if (e.getRepeatCount() == 0) {
                volHeld = "1".equals(Native.setting("vol_skip"));
                volSkipped = false;
            }
            if (!volHeld) return super.dispatchKeyEvent(e);
            if (!volSkipped && e.getEventTime() - e.getDownTime() >= android.view.ViewConfiguration.getLongPressTimeout()) {
                volSkipped = true;
                Native.cmd(up ? Native.NEXT : Native.PREV, 0);
                getWindow().getDecorView().performHapticFeedback(android.view.HapticFeedbackConstants.LONG_PRESS);
            }
            return true;
        }
        if (e.getAction() == android.view.KeyEvent.ACTION_UP && volHeld) {
            volHeld = false;
            if (!volSkipped) {
                android.media.AudioManager am = getSystemService(android.media.AudioManager.class);
                am.adjustStreamVolume(android.media.AudioManager.STREAM_MUSIC,
                        up ? android.media.AudioManager.ADJUST_RAISE : android.media.AudioManager.ADJUST_LOWER,
                        android.media.AudioManager.FLAG_SHOW_UI);
            }
            return true;
        }
        return super.dispatchKeyEvent(e);
    }

    /** Hidden: gives back the covers and thumbnails, for all the time the music plays on behind other apps. Before
     *  super, which hands the stop to the native window: that draws one last frame, and drawing is what frees them. */
    @Override
    protected void onStop() {
        Native.trimMemory();
        super.onStop();
        new Thread(Native::purge, "purge").start();
    }

    /** Swiped away with Android's question about writing tags still open: no answer comes any more. */
    @Override
    protected void onDestroy() {
        if (isFinishing() && writeAsked) {
            writeAsked = false;
            Native.filesWritten(0);
        }
        super.onDestroy();
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus) {
            applyNavMode(Native.isAutoHideNav());
        }
    }

    private void reportNight(android.content.res.Configuration c) {
        int mode = c.uiMode & android.content.res.Configuration.UI_MODE_NIGHT_MASK;
        Native.setNight(mode == android.content.res.Configuration.UI_MODE_NIGHT_YES);
    }

    @Override
    public void onConfigurationChanged(android.content.res.Configuration c) {
        super.onConfigurationChanged(c);
        reportNight(c); // uiMode is in configChanges, so dark mode switching arrives here
    }

    @Override
    protected void onPause() {
        super.onPause();
        inFront = false;
        if (PlaybackService.live != null) PlaybackService.live.updateRemote();
        setShowWhenLocked(overLock()); // the screen going off pauses first
    }

    @Override
    protected void onResume() {
        super.onResume();
        activeInstance = new WeakReference<>(this);
        applyNavMode(Native.isAutoHideNav());
        if (pendingUpdate != null && getPackageManager().canRequestPackageInstalls()) installUpdate(pendingUpdate);
        inFront = true;
        if (PlaybackService.live != null) PlaybackService.live.updateRemote();
        // "Show over the lock screen": waking the phone shows Snowbeat instead of the lock screen (unlocking stays the system's)
        setShowWhenLocked(overLock());
        String rot = Native.setting("rotation");
        setRotation(rot == null ? "" : rot);
        reportNight(getResources().getConfiguration());
        // created while the phone was locked, onCreate counts as background (BackgroundServiceStartNotAllowedException)
        try {
            startService(new Intent(this, PlaybackService.class)); // MediaSession and status watcher live
        } catch (IllegalStateException e) {
            android.util.Log.w("Snowbeat", "service start deferred: " + e.getMessage());
        }
        forwardVoiceSearch(pendingSearch);
        pendingSearch = null;
    }

    @Override
    public void onRequestPermissionsResult(int code, String[] perms, int[] results) {
        super.onRequestPermissionsResult(code, perms, results);
        if (code == LAN_PERMISSION) {
            // refused before, Android doesn't ask again: the app's own permission page is the way back
            if (results.length > 0 && results[0] != PackageManager.PERMISSION_GRANTED) {
                Native.notice("To share music, allow Snowbeat on the local network: Permissions → Nearby devices / Local network");
                startActivity(new Intent(android.provider.Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:" + getPackageName())));
            }
            return;
        }
        if (code == MIC_PERMISSION) {
            if (results.length > 0 && results[0] == PackageManager.PERMISSION_GRANTED) measureRoom("");
            else Native.notice("Measuring needs the microphone");
            return;
        }
        if (code == BT_PERMISSION) { // the format line's Bluetooth codec, not the music folder
            if (PlaybackService.live != null) PlaybackService.live.reportOutput();
            return;
        }
        for (int r : results) {
            if (r == PackageManager.PERMISSION_GRANTED) {
                Native.rescan();
                break;
            }
        }
    }

    @Override
    protected void onNewIntent(Intent i) {
        super.onNewIntent(i);
        pendingSearch = i; // onResume follows
    }

    /** "Play X on Snowbeat" from Gemini/Assistant on the phone arrives here; the service does the search. */
    private void forwardVoiceSearch(Intent i) {
        if (i == null) return;
        Intent s;
        if (MediaStore.INTENT_ACTION_MEDIA_PLAY_FROM_SEARCH.equals(i.getAction())) {
            s = new Intent(this, PlaybackService.class).setAction(PlaybackService.PLAY_SEARCH);
        } else if (PlaybackService.PLAY_ITEM.equals(i.getAction())) {
            s = new Intent(this, PlaybackService.class).setAction(PlaybackService.PLAY_ITEM); // a launcher shortcut
        } else {
            return;
        }
        if (i.getExtras() != null) s.putExtras(i.getExtras());
        try {
            startForegroundService(s);
        } catch (IllegalStateException e) { // Android 12+ refuses it while the phone is asleep: no crash, no song
            android.util.Log.w("Snowbeat", "voice search refused: " + e);
        }
        setIntent(new Intent(this, MainActivity.class)); // a recreated activity must not search again
    }
}
