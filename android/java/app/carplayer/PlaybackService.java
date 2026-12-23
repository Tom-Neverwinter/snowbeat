package app.carplayer;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.SearchManager;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.ServiceInfo;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.media.AudioAttributes;
import android.media.AudioFocusRequest;
import android.media.AudioManager;
import android.media.MediaDescription;
import android.media.MediaMetadata;
import android.media.Rating;
import android.media.browse.MediaBrowser.MediaItem;
import android.media.session.MediaSession;
import android.media.session.PlaybackState;
import android.os.Bundle;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.provider.MediaStore;
import android.service.media.MediaBrowserService;
import android.util.Log;
import java.util.ArrayList;
import java.util.List;

/** The player as Android sees it: a MediaSession (notification, lock screen, Bluetooth and Android Auto controls,
 *  with Like/Dislike as custom actions and embedded/folder album art) and a SQLite-backed browse tree for Android Auto.
 *  It forwards everything to the Rust CoreContext and mirrors the engine's status back. */
public class PlaybackService extends MediaBrowserService {
    /** Play a library id (extra "id"): launcher shortcuts and the Quick Settings tile. */
    static final String PLAY_ITEM = "app.carplayer.PLAY_ITEM";
    /** The playback state, for the Quick Settings tile. */
    static volatile int lastState = PlaybackState.STATE_NONE;
    /** The cover the widget shows, kept for state-only updates. */
    private Bitmap widgetArt;
    static final String PLAY_SEARCH = "app.carplayer.PLAY_SEARCH", LIKE = "app.carplayer.LIKE", DISLIKE = "app.carplayer.DISLIKE",
        A_SHUFFLE = "app.carplayer.SHUFFLE", A_REPEAT = "app.carplayer.REPEAT", BACK10 = "app.carplayer.BACK10", FWD10 = "app.carplayer.FWD10",
        STOP = "app.carplayer.STOP";
    private static final String TAG = "Snowbeat", CHANNEL = "playback", ROOT = "root", SHUFFLE = "shuffle";
    /** After a reboot the system asks for the most recent item (EXTRA_RECENT) to show the player in its carousel. */
    // "_recent": the library's "recent" node is Recently Added
    private static final String RECENT_ROOT = "_recent", RESUME = "resume", TABS_ROOT = "_tabs";
    static final String MEDIA_BUTTON = "app.carplayer.MEDIA_BUTTON";
    static final String BT_CONNECTED = "app.carplayer.BT_CONNECTED";

    private MediaSession session;
    private AudioManager audio;
    private AudioFocusRequest focus;
    /** False once destroyed: the status thread stops, so a dead instance can't take audio focus from the live one. */
    private volatile boolean alive = true;
    private final Handler main = new Handler(Looper.getMainLooper());
    /** Paused this long, the notification goes; the session stays, so system media controls can still resume. */
    private static final long CLEAR_PAUSED_MS = 15 * 60 * 1000;
    private final Runnable clearPausedNotification = this::clearPausedNotification;

    private void clearPausedNotification() {
        if (state != PlaybackState.STATE_PLAYING) getSystemService(NotificationManager.class).cancel(1);
    }
    private boolean foreground, resumeOnGain, noisyOn, hasFocus, lastAutoHideNav = true;
    /** Paused because the media volume hit zero (setting pause_at_zero); turning it up plays again. */
    private boolean pausedAtZero;
    /** Android has no public volume listener; this system broadcast is the long-standing way apps hear volume changes. */
    private final android.content.BroadcastReceiver volumeReceiver = new android.content.BroadcastReceiver() {
        @Override
        public void onReceive(Context c, Intent i) {
            if (i.getIntExtra("android.media.EXTRA_VOLUME_STREAM_TYPE", -1) == AudioManager.STREAM_MUSIC) onVolumeChanged();
        }
    };
    private volatile boolean pauseOnNoisy = true;
    private int state;
    private long lastPos, lastPosAt, lastQueueId = -1;
    private boolean showingError;
    /** From onPrepareFromSearch: {voice id, what was asked for}, played by the next onPlay. */
    private String[] preparedSearch;
    private String artPath = "", lastTrackPath = "";
    private Bitmap artBitmap;

    /** Wired headset plugged in: play, when the setting play_on_headset is on. The sticky first delivery is skipped. */
    private final BroadcastReceiver headsetPlug = new BroadcastReceiver() {
        @Override
        public void onReceive(android.content.Context c, Intent i) {
            if (isInitialStickyBroadcast() || i.getIntExtra("state", 0) != 1) return;
            if ("1".equals(Native.setting("play_on_headset")) && state != PlaybackState.STATE_PLAYING) callback.onPlay();
        }
    };

    /** Bluetooth audio (A2DP) connected: play, when play_on_bt is on. Devices already there at registration are skipped. */
    private long btWatchFrom;
    private final android.media.AudioDeviceCallback btAudio = new android.media.AudioDeviceCallback() {
        @Override
        public void onAudioDevicesRemoved(android.media.AudioDeviceInfo[] removed) {
            reportOutput();
        }

        @Override
        public void onAudioDevicesAdded(android.media.AudioDeviceInfo[] added) {
            reportOutput();
            if (SystemClock.elapsedRealtime() < btWatchFrom) return; // the initial report of what's connected now
            for (android.media.AudioDeviceInfo d : added) {
                if (d.isSink() && (d.getType() == android.media.AudioDeviceInfo.TYPE_BLUETOOTH_A2DP
                        || d.getType() == android.media.AudioDeviceInfo.TYPE_BLE_HEADSET || d.getType() == android.media.AudioDeviceInfo.TYPE_BLE_SPEAKER)) {
                    // a moment for the car or headset to take the audio route before we start
                    main.postDelayed(() -> {
                        if ("1".equals(Native.setting("play_on_bt")) && state != PlaybackState.STATE_PLAYING) callback.onPlay();
                    }, 1500);
                    return;
                }
            }
        }
    };

    /** Settings → "Bit-perfect USB DAC output" (Android 14+): asks Android's mixer to pass our samples to the USB DAC
     *  untouched (no resampling, no volume), at the rate the engine plays at; the engine then reopens its output so
     *  the new mode applies. Android's volume no longer acts: the DAC's own volume (or Snowbeat's) does. */
    private int bpRate, bpTick;
    private String lastRate = "";
    private android.media.AudioDeviceInfo bpDevice;

    private static int bpRank(android.media.AudioMixerAttributes m) {
        switch (m.getFormat().getEncoding()) {
            case android.media.AudioFormat.ENCODING_PCM_FLOAT: return 3;
            case android.media.AudioFormat.ENCODING_PCM_32BIT: return 2;
            case android.media.AudioFormat.ENCODING_PCM_16BIT: return 1;
            default: return 0; // 24-bit packed and others: the engine doesn't write those
        }
    }

    private void bitPerfect(int rate) {
        if (android.os.Build.VERSION.SDK_INT < 34) return;
        android.media.AudioDeviceInfo usb = null;
        if ("1".equals(Native.setting("bit_perfect")) && rate > 0) {
            for (android.media.AudioDeviceInfo d : audio.getDevices(android.media.AudioManager.GET_DEVICES_OUTPUTS)) {
                int t = d.getType();
                if (t == android.media.AudioDeviceInfo.TYPE_USB_HEADSET || t == android.media.AudioDeviceInfo.TYPE_USB_DEVICE) usb = d;
            }
        }
        android.media.AudioAttributes media = new android.media.AudioAttributes.Builder().setUsage(android.media.AudioAttributes.USAGE_MEDIA).build();
        if (usb == null) {
            if (bpDevice != null) {
                try { audio.clearPreferredMixerAttributes(media, bpDevice); } catch (Throwable t) { Log.i(TAG, "bit-perfect off: " + t); }
                bpDevice = null;
                bpRate = 0;
                Native.cmd(10, 0); // back to float through the mixer
            }
            return;
        }
        if (rate == bpRate && bpDevice != null && bpDevice.getId() == usb.getId()) return;
        bpRate = rate;
        bpDevice = usb;
        android.media.AudioMixerAttributes pick = null;
        for (android.media.AudioMixerAttributes m : audio.getSupportedMixerAttributes(usb)) {
            if (m.getMixerBehavior() != android.media.AudioMixerAttributes.MIXER_BEHAVIOR_BIT_PERFECT || m.getFormat().getSampleRate() != rate || bpRank(m) == 0) continue;
            // the engine's own float, else 32-bit, else 16-bit: the engine then plays in exactly that format
            if (pick == null || bpRank(m) > bpRank(pick)) pick = m;
        }
        if (pick == null) {
            // the last rate's format would still hold: this song cut to its bits
            try { audio.clearPreferredMixerAttributes(media, usb); } catch (Throwable t) { Log.i(TAG, "bit-perfect off: " + t); }
            Native.cmd(10, 0);
            Log.i(TAG, "bit-perfect: " + usb.getProductName() + " has no bit-perfect mode at " + rate + " Hz");
            Native.notice("Bit-perfect: the DAC doesn't offer " + rate + " Hz; playing through Android's mixer");
            return;
        }
        try {
            boolean ok = audio.setPreferredMixerAttributes(media, usb, pick);
            Log.i(TAG, "bit-perfect " + rate + " Hz " + pick.getFormat() + ": " + ok);
            // the engine reopens in the DAC's format (bit-perfect only takes a stream that matches it exactly)
            // the engine (re)opens in the DAC's format; under a bit-perfect crossfade it is waiting for this to open
            if (ok) Native.cmd(10, pick.getFormat().getEncoding());
        } catch (Throwable t) {
            Log.i(TAG, "bit-perfect: " + t);
        }
    }

    /** Tells the app where the sound goes now (media follows Bluetooth, then wired/USB headphones, then the speaker):
     *  "kind|description", the description for the format line ("Space A40 · LDAC 96 kHz/24-bit 990 kbps"). */
    void reportOutput() {
        String kind = "speaker", name = "Phone speaker";
        for (android.media.AudioDeviceInfo d : audio.getDevices(android.media.AudioManager.GET_DEVICES_OUTPUTS)) {
            int t = d.getType();
            if (t == android.media.AudioDeviceInfo.TYPE_BLUETOOTH_A2DP || t == android.media.AudioDeviceInfo.TYPE_BLE_HEADSET
                    || t == android.media.AudioDeviceInfo.TYPE_BLE_SPEAKER) {
                kind = "bt";
                name = String.valueOf(d.getProductName());
                break;
            }
            if (t == android.media.AudioDeviceInfo.TYPE_WIRED_HEADPHONES || t == android.media.AudioDeviceInfo.TYPE_WIRED_HEADSET) {
                kind = "wired";
                name = "Headphones";
            } else if (t == android.media.AudioDeviceInfo.TYPE_USB_HEADSET || t == android.media.AudioDeviceInfo.TYPE_USB_DEVICE) {
                kind = "wired";
                name = "USB " + d.getProductName();
            }
        }
        if ("bt".equals(kind)) {
            String c = btCodec();
            name += c.isEmpty() ? " · Bluetooth" : " · " + c;
        }
        Log.i(TAG, "output: " + kind + "|" + name);
        Native.setOutput(kind + "|" + name);
    }

    // The Bluetooth codec Android negotiated: only with the "Nearby devices" permission, and getCodecStatus isn't in
    // the public SDK, so it's looked up by name; if Android refuses, the line just says "Bluetooth".
    private android.bluetooth.BluetoothA2dp a2dp;
    private boolean a2dpAsked;
    /** The codec from Android's last codec-change broadcast (sent when a Bluetooth device connects). */
    private String lastCodec = "";

    private String btCodec() {
        if (checkSelfPermission(android.Manifest.permission.BLUETOOTH_CONNECT) != android.content.pm.PackageManager.PERMISSION_GRANTED) return "";
        if (a2dp == null) {
            android.bluetooth.BluetoothManager bm = getSystemService(android.bluetooth.BluetoothManager.class);
            if (!a2dpAsked && bm != null && bm.getAdapter() != null) {
                a2dpAsked = true;
                bm.getAdapter().getProfileProxy(this, new android.bluetooth.BluetoothProfile.ServiceListener() {
                    @Override
                    public void onServiceConnected(int profile, android.bluetooth.BluetoothProfile proxy) {
                        a2dp = (android.bluetooth.BluetoothA2dp) proxy;
                        reportOutput();
                    }

                    @Override
                    public void onServiceDisconnected(int profile) {
                        a2dp = null;
                        a2dpAsked = false;
                    }
                }, android.bluetooth.BluetoothProfile.A2DP);
            }
            return "";
        }
        try {
            android.bluetooth.BluetoothDevice dev = null;
            for (android.bluetooth.BluetoothDevice d : a2dp.getConnectedDevices()) {
                if (dev == null || a2dp.isA2dpPlaying(d)) dev = d;
            }
            if (dev == null) {
                Log.i(TAG, "Bluetooth codec: no A2DP device connected");
                lastCodec = "";
                return "";
            }
            if (!lastCodec.isEmpty()) return lastCodec;
            Object st = android.bluetooth.BluetoothA2dp.class.getMethod("getCodecStatus", android.bluetooth.BluetoothDevice.class).invoke(a2dp, dev);
            if (st == null) Log.i(TAG, "Bluetooth codec: Android returned no codec status");
            return st == null ? "" : codecText(((android.bluetooth.BluetoothCodecStatus) st).getCodecConfig());
        } catch (Throwable t) {
            Log.i(TAG, "Bluetooth codec: " + (t.getCause() != null ? t.getCause() : t));
            return lastCodec;
        }
    }

    static String codecText(android.bluetooth.BluetoothCodecConfig c) {
        if (c == null) return "";
        String s;
        switch (c.getCodecType()) {
            case android.bluetooth.BluetoothCodecConfig.SOURCE_CODEC_TYPE_SBC: s = "SBC"; break;
            case android.bluetooth.BluetoothCodecConfig.SOURCE_CODEC_TYPE_AAC: s = "AAC"; break;
            case android.bluetooth.BluetoothCodecConfig.SOURCE_CODEC_TYPE_APTX: s = "aptX"; break;
            case android.bluetooth.BluetoothCodecConfig.SOURCE_CODEC_TYPE_APTX_HD: s = "aptX HD"; break;
            case android.bluetooth.BluetoothCodecConfig.SOURCE_CODEC_TYPE_LDAC: s = "LDAC"; break;
            case android.bluetooth.BluetoothCodecConfig.SOURCE_CODEC_TYPE_LC3: s = "LC3"; break;
            case android.bluetooth.BluetoothCodecConfig.SOURCE_CODEC_TYPE_OPUS: s = "Opus"; break;
            default: s = "Bluetooth"; // LHDC and other vendor codecs
        }
        int r = c.getSampleRate();
        String rate = r == android.bluetooth.BluetoothCodecConfig.SAMPLE_RATE_44100 ? "44.1"
            : r == android.bluetooth.BluetoothCodecConfig.SAMPLE_RATE_48000 ? "48"
            : r == android.bluetooth.BluetoothCodecConfig.SAMPLE_RATE_88200 ? "88.2"
            : r == android.bluetooth.BluetoothCodecConfig.SAMPLE_RATE_96000 ? "96"
            : r == android.bluetooth.BluetoothCodecConfig.SAMPLE_RATE_176400 ? "176.4"
            : r == android.bluetooth.BluetoothCodecConfig.SAMPLE_RATE_192000 ? "192" : "";
        int b = c.getBitsPerSample();
        String bits = b == android.bluetooth.BluetoothCodecConfig.BITS_PER_SAMPLE_24 ? "/24-bit"
            : b == android.bluetooth.BluetoothCodecConfig.BITS_PER_SAMPLE_32 ? "/32-bit" : "";
        if (!rate.isEmpty()) s += " " + rate + " kHz" + bits;
        if (c.getCodecType() == android.bluetooth.BluetoothCodecConfig.SOURCE_CODEC_TYPE_LDAC) {
            long q = c.getCodecSpecific1(); // LDAC's quality mode
            s += q == 1000 ? " 990 kbps" : q == 1001 ? " 660 kbps" : q == 1002 ? " 330 kbps" : " adaptive";
        }
        if (c.getChannelMode() == android.bluetooth.BluetoothCodecConfig.CHANNEL_MODE_MONO) s += " mono";
        return s;
    }

    /** The headset or car switched codec (or its quality): redo the format line. */
    private final BroadcastReceiver codecChanged = new BroadcastReceiver() {
        @Override
        public void onReceive(Context c, Intent i) {
            // the broadcast carries the codec, which apps can't ask for directly (getCodecStatus is refused)
            android.bluetooth.BluetoothCodecStatus st = i.getParcelableExtra(android.bluetooth.BluetoothCodecStatus.EXTRA_CODEC_STATUS, android.bluetooth.BluetoothCodecStatus.class);
            if (st != null) lastCodec = codecText(st.getCodecConfig());
            Log.i(TAG, "Bluetooth codec from broadcast: " + lastCodec);
            reportOutput();
        }
    };

    /** Car mode (Android Auto connected) on and off, for the car profile. */
    /** Settings → Audio & Playback → "Floating remote" (needs "Display over other apps"). */
    private FloatingRemote remote;

    /** "Pop up over the lock screen": the screen going off while playing brings Snowbeat up over the lock screen
     *  (starting a screen from the background needs "Display over other apps"). */
    private final BroadcastReceiver screenOff = new BroadcastReceiver() {
        @Override
        public void onReceive(Context c, Intent i) {
            if (state != PlaybackState.STATE_PLAYING || MainActivity.inFront || !"1".equals(Native.setting("lock_popup"))
                    || !android.provider.Settings.canDrawOverlays(PlaybackService.this)) return;
            try {
                startActivity(new Intent(PlaybackService.this, MainActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
            } catch (RuntimeException e) {
                Log.w(TAG, "lock-screen pop-up: " + e.getMessage());
            }
        }
    };

    private final BroadcastReceiver carMode = new BroadcastReceiver() {
        @Override
        public void onReceive(android.content.Context c, Intent i) {
            Native.setCarMode(android.app.UiModeManager.ACTION_ENTER_CAR_MODE.equals(i.getAction()));
        }
    };

    /** Music added, removed or changed anywhere (MTP copy, download, another app): rescan once things settle. */
    private final Runnable rescan = Native::rescan;
    private final android.database.ContentObserver mediaChanged = new android.database.ContentObserver(main) {
        @Override
        public void onChange(boolean selfChange) {
            main.removeCallbacks(rescan);
            main.postDelayed(rescan, 15_000); // a copy of many files fires many changes
        }
    };

    private final BroadcastReceiver noisy = new BroadcastReceiver() {
        @Override
        public void onReceive(Context c, Intent i) {
            // headphones unplugged or Bluetooth dropped: pause when configured rather than blast out of phone speaker
            if (pauseOnNoisy) {
                resumeOnGain = false; // on hold for a call: it mustn't go on from the phone's speaker afterwards
                pausedAtZero = false;
                Native.cmd(Native.PAUSE, 0);
            }
        }
    };

    /** The running service, for MainActivity to refresh the floating remote when it comes and goes (main thread). */
    static PlaybackService live;

    @Override
    public void onCreate() {
        super.onCreate();
        live = this;
        String music = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_MUSIC).getPath();
        Native.init(getFilesDir().getPath(), music);
        audio = getSystemService(AudioManager.class);
        focus = focusRequest();
        getSystemService(NotificationManager.class).createNotificationChannel(new NotificationChannel(CHANNEL, "Playback", NotificationManager.IMPORTANCE_LOW));
        session = new MediaSession(this, TAG);
        session.setCallback(callback);
        remote = new FloatingRemote(this, session.getController());
        // a Bluetooth/car play button reaches us even after our process has died
        session.setMediaButtonBroadcastReceiver(new android.content.ComponentName(this, MediaButtonReceiver.class));
        session.setRatingType(Rating.RATING_THUMB_UP_DOWN); // "thumbs up" by voice, next to the custom actions
        session.setSessionActivity(PendingIntent.getActivity(this, 0, new Intent(this, MainActivity.class), PendingIntent.FLAG_IMMUTABLE));
        session.setPlaybackState(playbackState(PlaybackState.STATE_NONE, 0, -1));
        session.setActive(true);
        setSessionToken(session.getSessionToken());
        registerReceiver(volumeReceiver, new IntentFilter("android.media.VOLUME_CHANGED_ACTION"), RECEIVER_NOT_EXPORTED);
        registerReceiver(headsetPlug, new IntentFilter(AudioManager.ACTION_HEADSET_PLUG), RECEIVER_NOT_EXPORTED);
        IntentFilter car = new IntentFilter(android.app.UiModeManager.ACTION_ENTER_CAR_MODE);
        car.addAction(android.app.UiModeManager.ACTION_EXIT_CAR_MODE);
        registerReceiver(carMode, car, RECEIVER_NOT_EXPORTED);
        registerReceiver(screenOff, new IntentFilter(Intent.ACTION_SCREEN_OFF), RECEIVER_NOT_EXPORTED);
        // exported: the Bluetooth process sends it, not "the system"; only it may (a protected broadcast)
        registerReceiver(codecChanged, new IntentFilter("android.bluetooth.a2dp.profile.action.CODEC_CONFIG_CHANGED"), RECEIVER_EXPORTED);
        android.app.UiModeManager ui = getSystemService(android.app.UiModeManager.class);
        if (ui != null && ui.getCurrentModeType() == android.content.res.Configuration.UI_MODE_TYPE_CAR) Native.setCarMode(true);
        btWatchFrom = SystemClock.elapsedRealtime() + 2000;
        BluetoothReceiver.enable(this, "1".equals(Native.setting("play_on_bt")));
        audio.registerAudioDeviceCallback(btAudio, main);
        getContentResolver().registerContentObserver(android.provider.MediaStore.Audio.Media.EXTERNAL_CONTENT_URI, true, mediaChanged);
        Thread w = new Thread(this::watch, "status");
        w.setDaemon(true);
        w.start();
    }

    /** Mirrors the engine's status into the session, on the main thread, whenever it changes. */
    private void watch() {
        long seq = -1;
        long lastQueueSeq = -1;
        long lastWindowBucket = -1;
        boolean lastLiked = false;
        while (alive) {
            try {
                // a change of song or state, or a like, ends the wait; only an open window needs to see more, quickly
                boolean seen = MainActivity.inFront;
                final String raw = Native.waitStatus(seq, seen ? 1000 : 10000);
                if (raw == null || raw.isEmpty()) continue;
                final String[] f = raw.split("\t", -1);
                if (f.length < 10) continue;
                long s = Long.parseLong(f[0]);
                boolean uiPlay = f.length > 11 && "1".equals(f[11]);
                if (f.length > 13) {
                    pauseOnNoisy = "1".equals(f[13]);
                }
                if (f.length > 14) {
                    boolean autoHide = "1".equals(f[14]);
                    if (autoHide != lastAutoHideNav) {
                        lastAutoHideNav = autoHide;
                        MainActivity.syncNavBarFromSettings(autoHide);
                    }
                }
                // on a rate change, and every few seconds for the setting and the DAC coming and going
                if (f.length > 15 && (!f[15].equals(lastRate) || !seen || ++bpTick % 5 == 0)) {
                    lastRate = f[15];
                    bitPerfect(Integer.parseInt(f[15]));
                }
                // a like doesn't move the engine's seq, but the notification's thumb shows it
                boolean likedNow = "1".equals(f[10]);
                if (s == seq && !uiPlay && likedNow == lastLiked) continue;
                seq = s;
                lastLiked = likedNow;

                long idx = Long.parseLong(f[2]);
                long qSeq = f.length > 12 ? Long.parseLong(f[12]) : s;
                long bucket = idx / 50;
                final List<MediaSession.QueueItem> q;
                if (qSeq != lastQueueSeq || bucket != lastWindowBucket) {
                    lastQueueSeq = qSeq;
                    lastWindowBucket = bucket;
                    q = buildQueueItems();
                } else {
                    q = null;
                }

                final String trackPath = f[5];
                Bitmap art = null;
                try {
                    art = loadArtIfChanged(trackPath);
                } catch (Throwable t) { // a cover too big for memory: the song shows without it
                    Log.w(TAG, "cover: " + t);
                }
                final Bitmap bmp = art;
                main.post(() -> {
                    if (!alive) return;
                    try {
                        apply(f, bmp, q);
                    } catch (Throwable t) {
                        Log.e(TAG, "apply status error", t);
                    }
                });
            } catch (Throwable t) {
                Log.e(TAG, "watch status error", t);
                try {
                    Thread.sleep(250);
                } catch (InterruptedException ignored) {
                }
            }
        }
    }

    /** Decodes and downscales cover art off the main thread so MediaMetadata Binder IPC stays well under 1 MB. */
    private synchronized Bitmap loadArtIfChanged(String path) {
        if (path.equals(artPath)) return artBitmap;
        artPath = path;
        artBitmap = null;
        if (path.isEmpty()) return null;
        byte[] raw = Native.art(path);
        if (raw == null || raw.length == 0) return null;
        // a 6000 x 6000 cover is 144 MB decoded: read it at a fraction of its size, still at least what we show
        BitmapFactory.Options o = new BitmapFactory.Options();
        o.inJustDecodeBounds = true;
        BitmapFactory.decodeByteArray(raw, 0, raw.length, o);
        o.inJustDecodeBounds = false;
        o.inSampleSize = Integer.highestOneBit(Math.max(1, Math.max(o.outWidth, o.outHeight) / 384));
        Bitmap decoded = BitmapFactory.decodeByteArray(raw, 0, raw.length, o);
        if (decoded == null) return null;
        int w = decoded.getWidth(), h = decoded.getHeight();
        int max = Math.max(w, h);
        if (max > 384) {
            int nw = Math.max(1, w * 384 / max);
            int nh = Math.max(1, h * 384 / max);
            Bitmap scaled = Bitmap.createScaledBitmap(decoded, nw, nh, true);
            if (scaled != decoded) decoded.recycle();
            artBitmap = scaled;
        } else {
            artBitmap = decoded;
        }
        return artBitmap;
    }

    private static List<MediaSession.QueueItem> buildQueueItems() {
        String raw = Native.queueItems();
        List<MediaSession.QueueItem> out = new ArrayList<>();
        if (raw == null || raw.isEmpty()) return out;
        for (String line : raw.split("\n")) {
            String[] cols = line.split("\t", -1);
            if (cols.length < 3) continue;
            long idx = Long.parseLong(cols[0]);
            MediaDescription desc = new MediaDescription.Builder()
                .setMediaId(cols[0])
                .setTitle(cols[1])
                .setSubtitle(cols[2].isEmpty() ? null : cols[2])
                .build();
            out.add(new MediaSession.QueueItem(desc, idx));
        }
        return out;
    }

    /** A button on the watch tile, sent by WearListener on the main thread. */
    void watchCommand(String c) {
        if ("toggle".equals(c)) {
            if (state == PlaybackState.STATE_PLAYING) callback.onPause();
            else callback.onPlay();
        } else if ("next".equals(c)) callback.onSkipToNext();
        else if ("prev".equals(c)) callback.onSkipToPrevious();
        else if ("like".equals(c)) callback.onCustomAction(LIKE, null);
    }

    /** The floating remote shows while a song is loaded (playing or paused), the setting is on and Snowbeat isn't in front. */
    void updateRemote() {
        if (MainActivity.inFront) remote.dismissed = false;
        remote.update("1".equals(Native.setting("float_remote")) && !MainActivity.inFront && state != PlaybackState.STATE_STOPPED,
            state == PlaybackState.STATE_PLAYING);
    }

    private void apply(String[] f, Bitmap bmp, List<MediaSession.QueueItem> queue) {
        int st = Integer.parseInt(f[1]);
        long idx = Long.parseLong(f[2]);
        long pos = Long.parseLong(f[3]), dur = Long.parseLong(f[4]);
        boolean uiPlay = f.length > 11 && "1".equals(f[11]);
        if (!f[9].isEmpty()) Log.w(TAG, "engine: " + f[9]);
        int was = state;
        state = st == 1 ? PlaybackState.STATE_PLAYING : st == 2 ? PlaybackState.STATE_PAUSED : PlaybackState.STATE_STOPPED;
        if (state != was) {
            lastState = state;
            android.service.quicksettings.TileService.requestListeningState(this, new android.content.ComponentName(this, PlayerTile.class));
        }
        updateRemote(); // every status update: also follows Snowbeat going to the background and back

        MediaMetadata.Builder mb = new MediaMetadata.Builder()
            .putString(MediaMetadata.METADATA_KEY_MEDIA_ID, f[5])
            .putString(MediaMetadata.METADATA_KEY_TITLE, f[6])
            .putString(MediaMetadata.METADATA_KEY_ARTIST, f[7])
            .putString(MediaMetadata.METADATA_KEY_ALBUM, f[8])
            .putLong(MediaMetadata.METADATA_KEY_DURATION, dur);
        liked = "1".equals(f[10]);
        if ("1".equals(f[10])) mb.putRating(MediaMetadata.METADATA_KEY_USER_RATING, Rating.newThumbRating(true));
        if (bmp != null) {
            mb.putBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART, bmp);
            mb.putBitmap(MediaMetadata.METADATA_KEY_DISPLAY_ICON, bmp);
        }
        if (queue != null) {
            session.setQueue(queue);
            session.setQueueTitle("Queue");
        }
        session.setMetadata(mb.build());
        long qLenActive = idx >= 0 ? idx : -1;
        lastPos = pos;
        lastPosAt = SystemClock.elapsedRealtime();
        lastQueueId = qLenActive;
        showingError = false;
        session.setPlaybackState(playbackState(state, pos, qLenActive));
        if (state != was || !f[5].equals(lastTrackPath)) WearListener.publish(this, f[6], f[7], state == PlaybackState.STATE_PLAYING);
        if (state != was || !f[5].equals(lastTrackPath) || bmp != null) PlayerWidget.show(this, f[6], f[7], state == PlaybackState.STATE_PLAYING, bmp != null ? bmp : f[5].equals(lastTrackPath) ? widgetArt : null);
        if (bmp != null || !f[5].equals(lastTrackPath)) widgetArt = bmp;
        if (state != was || !f[5].equals(lastTrackPath)) broadcastNowPlaying(f, pos, dur, !f[5].equals(lastTrackPath));
        if (!f[5].equals(lastTrackPath)) {
            if (state == PlaybackState.STATE_PLAYING && !f[6].isEmpty() && "1".equals(Native.setting("speak_track"))) {
                say(f[7].isEmpty() ? f[6] : f[6] + ", by " + f[7]);
            }
            lastTrackPath = f[5];
            // Refresh Android Auto's root browse view so Current Album / Artist / Folder links reflect the playing song.
            notifyChildrenChanged(ROOT);
        }
        if (state != was && state != PlaybackState.STATE_PAUSED) {
            resumeOnGain = false; // played or stopped by hand: no longer on hold for a call
            pausedAtZero = false;
        }
        Notification n = notification(f[6], f[7], bmp);
        main.removeCallbacks(clearPausedNotification);
        if (state == PlaybackState.STATE_PLAYING) {
            if (uiPlay || !hasFocus) takeFocus();
            if (!noisyOn) {
                registerReceiver(noisy, new IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY), RECEIVER_NOT_EXPORTED);
                noisyOn = true;
            }
            try {
                if (!foreground) startForegroundService(new Intent(this, PlaybackService.class));
                startForeground(1, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK);
                foreground = true;
            } catch (Throwable t) {
                Log.w(TAG, "foreground promotion deferred: " + t.getMessage());
                getSystemService(NotificationManager.class).notify(1, n);
            }
            return;
        }
        // the engine idle before anything has played: leave foreground alone so Android 17 does not mute pending start
        if (state == PlaybackState.STATE_STOPPED && (was == PlaybackState.STATE_NONE || was == PlaybackState.STATE_STOPPED)) {
            if (!f[9].isEmpty()) nothingPlays(); // it tried, and none of the songs would play
            return;
        }
        if (state == PlaybackState.STATE_PAUSED && (resumeOnGain || pausedAtZero) && foreground) {
            // a call or navigation prompt: keep the foreground service, or Android 17 silences the resume afterwards
            getSystemService(NotificationManager.class).notify(1, n);
            return;
        }
        if (noisyOn) {
            try {
                unregisterReceiver(noisy);
            } catch (IllegalArgumentException ignored) {
            }
            noisyOn = false;
        }
        foreground = false;
        if (state == PlaybackState.STATE_PAUSED) {
            stopForeground(STOP_FOREGROUND_DETACH);
            getSystemService(NotificationManager.class).notify(1, n);
            main.postDelayed(clearPausedNotification, CLEAR_PAUSED_MS);
        } else {
            stopForeground(STOP_FOREGROUND_REMOVE);
            audio.abandonAudioFocusRequest(focus);
            hasFocus = false;
        }
    }

    /** The de-facto "now playing" broadcast (com.android.music.*) that Tasker, scrobblers and widgets listen for. */
    private void broadcastNowPlaying(String[] f, long pos, long dur, boolean newTrack) {
        Intent i = new Intent(newTrack ? "com.android.music.metachanged" : "com.android.music.playstatechanged")
            .putExtra("track", f[6]).putExtra("artist", f[7]).putExtra("album", f[8])
            .putExtra("duration", dur).putExtra("position", pos)
            .putExtra("playing", state == PlaybackState.STATE_PLAYING).putExtra("package", getPackageName());
        sendBroadcast(i);
        if ("1".equals(Native.setting("scrobble_apps"))) broadcastToScrobblers(f, dur, newTrack);
    }

    /** Settings → Last.fm → "Tell scrobbler apps what's playing": the two scrobbler APIs, sent to each app by package
     *  (apps don't receive custom implicit broadcasts since Android 8). */
    private void broadcastToScrobblers(String[] f, long durMs, boolean newTrack) {
        boolean playing = state == PlaybackState.STATE_PLAYING;
        // Simple Last.fm Scrobbler: 0 start, 1 resume, 2 pause, 3 complete
        int sls = newTrack ? (playing ? 0 : 2) : (playing ? 1 : 2);
        sendBroadcast(new Intent("com.adam.aslfms.notify.playstatechanged").setPackage("com.adam.aslfms")
            .putExtra("state", sls).putExtra("app-name", "Snowbeat").putExtra("app-package", getPackageName())
            .putExtra("artist", f[7]).putExtra("album", f[8]).putExtra("track", f[6]).putExtra("duration", (int) (durMs / 1000)));
        sendBroadcast(new Intent("net.jjc1138.android.scrobbler.action.MUSIC_STATUS").setPackage("net.jjc1138.android.scrobbler")
            .putExtra("playing", playing).putExtra("artist", f[7]).putExtra("album", f[8]).putExtra("track", f[6])
            .putExtra("secs", (int) (durMs / 1000)).putExtra("source", "P"));
    }

    /** The song playing now is liked (from the last status line). */
    private boolean liked;

    private PlaybackState playbackState(int st, long pos, long queueId) {
        PlaybackState.Builder b = new PlaybackState.Builder()
            .setActions(PlaybackState.ACTION_PLAY | PlaybackState.ACTION_PAUSE | PlaybackState.ACTION_PLAY_PAUSE | PlaybackState.ACTION_STOP
                | PlaybackState.ACTION_SKIP_TO_NEXT | PlaybackState.ACTION_SKIP_TO_PREVIOUS | PlaybackState.ACTION_SEEK_TO
                | PlaybackState.ACTION_SKIP_TO_QUEUE_ITEM | PlaybackState.ACTION_PLAY_FROM_MEDIA_ID | PlaybackState.ACTION_PLAY_FROM_SEARCH
                | PlaybackState.ACTION_PREPARE_FROM_SEARCH | PlaybackState.ACTION_SET_RATING)
            .setState(st, pos, st == PlaybackState.STATE_PLAYING ? 1f : 0f);
        // the buttons the user picked (Settings), in order; the phone's notification shows the first two
        String pick = Native.setting("notif_buttons");
        for (String k : (pick.isEmpty() ? "like,dislike" : pick).split(",")) {
            switch (k) {
                // filled once liked (the system tints these one colour, so the shape shows the state)
                case "like": b.addCustomAction(new PlaybackState.CustomAction.Builder(LIKE, liked ? "Liked" : "Like",
                        liked ? R.drawable.thumb_up : R.drawable.thumb_up_outline).build()); break;
                case "dislike": b.addCustomAction(new PlaybackState.CustomAction.Builder(DISLIKE, "Dislike", R.drawable.thumb_down_outline).build()); break;
                case "shuffle": b.addCustomAction(new PlaybackState.CustomAction.Builder(A_SHUFFLE, "Shuffle", R.drawable.ic_shuffle).build()); break;
                case "repeat": b.addCustomAction(new PlaybackState.CustomAction.Builder(A_REPEAT, "Repeat", R.drawable.ic_repeat).build()); break;
                case "back10": b.addCustomAction(new PlaybackState.CustomAction.Builder(BACK10, "Back 10 seconds", R.drawable.ic_replay10).build()); break;
                case "fwd10": b.addCustomAction(new PlaybackState.CustomAction.Builder(FWD10, "Forward 10 seconds", R.drawable.ic_forward10).build()); break;
                case "stop": b.addCustomAction(new PlaybackState.CustomAction.Builder(STOP, "Stop", R.drawable.ic_stop).build()); break;
                default: break;
            }
        }
        if (queueId >= 0) b.setActiveQueueItemId(queueId);
        return b.build();
    }

    private Notification notification(String title, String artist, Bitmap bmp) {
        Notification.Builder b = new Notification.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.ic_media_play)
            .setContentTitle(title.isEmpty() ? "Playing" : title)
            .setContentText(artist)
            .setContentIntent(session.getController().getSessionActivity())
            .setStyle(new Notification.MediaStyle().setMediaSession(session.getSessionToken()))
            .setVisibility(Notification.VISIBILITY_PUBLIC);
        if (bmp != null) b.setLargeIcon(bmp);
        return b.build();
    }

    private void onFocus(int change) {
        // opt-in: other apps (navigation, other players) neither pause nor stop us
        if (change != AudioManager.AUDIOFOCUS_GAIN && "1".equals(Native.setting("keep_over_others"))) return;
        if (change == AudioManager.AUDIOFOCUS_GAIN) {
            hasFocus = true;
            if (resumeOnGain) Native.cmd(Native.PLAY, 0);
            resumeOnGain = false;
        } else if (change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT) {
            resumeOnGain = state == PlaybackState.STATE_PLAYING;
            Native.cmd(Native.PAUSE, 0);
        } else if (change == AudioManager.AUDIOFOCUS_LOSS) {
            hasFocus = false;
            resumeOnGain = false;
            Native.cmd(Native.PAUSE, 0);
        }
    }

    /** no_duck: we take the "duck" notice ourselves and ignore it, so Android doesn't lower our volume. */
    private AudioFocusRequest focusRequest() {
        return new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(new AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA).setContentType(AudioAttributes.CONTENT_TYPE_MUSIC).build())
            .setWillPauseWhenDucked("1".equals(Native.setting("no_duck")))
            .setOnAudioFocusChangeListener(this::onFocus, main)
            .build();
    }

    private boolean takeFocus() {
        if (!hasFocus) focus = focusRequest(); // picks up a changed no_duck setting
        hasFocus = audio.requestAudioFocus(focus) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED;
        if (!hasFocus) Log.w(TAG, "audio focus refused (AUDIOFOCUS_REQUEST_FAILED)");
        return hasFocus;
    }

    /** Android 15+ grants audio focus only to a visible app or a foreground service: become one before asking. */
    private void ensureForeground() {
        if (foreground) return;
        try {
            startForegroundService(new Intent(this, PlaybackService.class));
            startForeground(1, notification("", "Starting", null), ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK);
            foreground = true;
        } catch (Throwable t) {
            Log.w(TAG, "foreground start refused: " + t.getMessage());
        }
    }

    private boolean startAudio() {
        ensureForeground();
        if (takeFocus()) return true;
        nothingPlays(); // during a call: no "Starting" left behind
        return false;
    }

    /** The voice id the Rust library understands: focus, artist, album, title, genre and the spoken query. */
    static String voiceId(String query, Bundle e) {
        String[] f = {
            e == null ? null : e.getString(MediaStore.EXTRA_MEDIA_FOCUS),
            e == null ? null : e.getString(MediaStore.EXTRA_MEDIA_ARTIST),
            e == null ? null : e.getString(MediaStore.EXTRA_MEDIA_ALBUM),
            e == null ? null : e.getString(MediaStore.EXTRA_MEDIA_TITLE),
            e == null ? null : e.getString(MediaStore.EXTRA_MEDIA_GENRE),
            query
        };
        StringBuilder b = new StringBuilder("voice");
        for (String v : f) b.append('\u001f').append(v == null ? "" : v.replace('\u001f', ' ').replace('\u001e', ' '));
        return b.toString();
    }

    private void playSearch(String id, String asked) {
        if (!startAudio()) return;
        session.setPlaybackState(playbackState(PlaybackState.STATE_CONNECTING, 0, -1));
        new Thread(() -> {
            if (!Native.playItem(id)) main.post(() -> showNotFound(asked));
        }, "search").start();
    }

    /** A request to play came to nothing: undoes {@link #startAudio}, or the other app's music stays stopped and
     *  "Starting" stays in the notifications. */
    private void nothingPlays() {
        if (state == PlaybackState.STATE_PLAYING || resumeOnGain || pausedAtZero) return; // or on hold during a call
        if (foreground) {
            stopForeground(state == PlaybackState.STATE_PAUSED ? STOP_FOREGROUND_DETACH : STOP_FOREGROUND_REMOVE);
            foreground = false;
        }
        if (hasFocus) audio.abandonAudioFocusRequest(focus);
        hasFocus = false;
    }

    /** Android Auto and Gemini read this message out; the old state comes back after a few seconds. */
    private void showNotFound(String asked) {
        String what = asked == null || asked.trim().isEmpty() ? "that" : "\u201c" + asked.trim() + "\u201d";
        Log.w(TAG, "voice search found nothing for " + what);
        showingError = true;
        session.setPlaybackState(new PlaybackState.Builder(playbackState(state, lastPos, lastQueueId))
            .setState(PlaybackState.STATE_ERROR, lastPos, 0f)
            .setErrorMessage("Couldn't find " + what + " in your music")
            .build());
        nothingPlays();
        main.postDelayed(() -> {
            if (!showingError) return;
            showingError = false;
            long pos = lastPos + (state == PlaybackState.STATE_PLAYING ? SystemClock.elapsedRealtime() - lastPosAt : 0);
            session.setPlaybackState(playbackState(state, pos, lastQueueId));
        }, 5000);
    }

    private void playNodeAsync(String nodeId) {
        if (!startAudio()) return;
        new Thread(() -> {
            if (!Native.playItem(nodeId)) {
                Log.w(TAG, "nothing playable for " + nodeId);
                main.post(this::nothingPlays);
            }
        }, "queue").start();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int id) {
        String action = intent == null ? null : intent.getAction();
        if (MEDIA_BUTTON.equals(action)) {
            android.view.KeyEvent k = intent.getParcelableExtra(Intent.EXTRA_KEY_EVENT, android.view.KeyEvent.class);
            ensureForeground(); // started with startForegroundService: must promote even if the key isn't Play
            if (k != null) session.getController().dispatchMediaButtonEvent(k);
            main.postDelayed(this::nothingPlays, 3000);
        } else if (BT_CONNECTED.equals(action)) {
            ensureForeground();
            // a moment for the car or headset to take the audio route before we start
            main.postDelayed(() -> {
                if (state == PlaybackState.STATE_PLAYING) return;
                if ("1".equals(Native.setting("play_on_bt"))) callback.onPlay();
                else nothingPlays();
            }, 1500);
        } else if (PLAY_ITEM.equals(action)) {
            String item = intent.getStringExtra("id");
            if (RESUME.equals(item) || item == null) callback.onPlay();
            else playNodeAsync(item);
        } else if (PLAY_SEARCH.equals(action)) {
            String q = intent.getStringExtra(SearchManager.QUERY);
            playSearch(voiceId(q, intent.getExtras()), q);
        }
        return START_NOT_STICKY;
    }

    /** The lists name every song and its file, so they're for this app, the system's (Android Auto, Bluetooth, Assistant,
     *  the media controls) and apps that may read the music anyway. Android has checked that pkg is uid's. */
    private boolean mayBrowse(String pkg, int uid) {
        if (uid == android.os.Process.myUid() || uid == android.os.Process.SYSTEM_UID) return true;
        try {
            android.content.pm.PackageManager pm = getPackageManager();
            return "com.google.android.projection.gearhead".equals(pkg)
                || (pm.getApplicationInfo(pkg, 0).flags & android.content.pm.ApplicationInfo.FLAG_SYSTEM) != 0
                || pm.checkPermission(android.Manifest.permission.READ_MEDIA_AUDIO, pkg) == android.content.pm.PackageManager.PERMISSION_GRANTED;
        } catch (android.content.pm.PackageManager.NameNotFoundException e) {
            return false;
        }
    }

    @Override
    public BrowserRoot onGetRoot(String pkg, int uid, Bundle hints) {
        if (!mayBrowse(pkg, uid)) {
            Log.w(TAG, "browsing refused to " + pkg);
            return null;
        }
        if ("com.google.android.projection.gearhead".equals(pkg) && "1".equals(Native.setting("play_on_car"))) {
            main.postDelayed(() -> {
                if (state != PlaybackState.STATE_PLAYING) callback.onPlay();
            }, 1500);
        }
        if (hints != null && hints.getBoolean(BrowserRoot.EXTRA_RECENT)) {
            Bundle extras = new Bundle();
            extras.putBoolean(BrowserRoot.EXTRA_RECENT, true);
            return new BrowserRoot(RECENT_ROOT, extras);
        }
        return new BrowserRoot("1".equals(Native.setting("car_tabs")) ? TABS_ROOT : ROOT, null);
    }

    @Override
    public void onLoadChildren(String parent, Result<List<MediaItem>> result) {
        result.detach();
        if (RECENT_ROOT.equals(parent)) {
            new Thread(() -> {
                // the restored session's metadata arrives from the engine shortly after a cold start
                MediaMetadata m = null;
                for (int i = 0; i < 20 && (m = session.getController().getMetadata()) == null; i++) SystemClock.sleep(100);
                List<MediaItem> items = new ArrayList<>();
                if (m != null && m.getDescription().getTitle() != null) {
                    MediaDescription d = m.getDescription();
                    items.add(new MediaItem(new MediaDescription.Builder().setMediaId(RESUME).setTitle(d.getTitle())
                        .setSubtitle(d.getSubtitle()).setIconBitmap(d.getIconBitmap()).build(), MediaItem.FLAG_PLAYABLE));
                }
                result.sendResult(items);
            }, "recent").start();
            return;
        }
        new Thread(() -> {
            long t0 = SystemClock.elapsedRealtime();
            List<MediaItem> items = browse(parent == null ? ROOT : parent);
            result.sendResult(items);
            // Android Auto wants a browse answer within 10 s (DR-3); the slow lists show up here
            Log.i(TAG, "browse " + (parent == null ? ROOT : parent.split("\u001f")[0]) + ": " + items.size() + " items in " + (SystemClock.elapsedRealtime() - t0) + " ms");
        }, "browse").start();
    }

    /** A node's items, plus the car's tabs root. */
    private static List<MediaItem> browse(String node) {
        if (TABS_ROOT.equals(node)) {
            // Android Auto shows a root of folders as tabs (up to four): Home, then the first library pages
            List<MediaItem> tabs = new ArrayList<>();
            tabs.add(item(ROOT, "Home", null, MediaItem.FLAG_BROWSABLE));
            String pages = Native.setting("lib_pages");
            if (pages.isEmpty()) pages = "all,albums,artists,folders,genres,playlists";
            for (String pg : pages.split(",")) {
                if (tabs.size() == 4) break;
                String title = PAGE_TITLES.get(pg);
                if (title != null) tabs.add(item(pg, title, null, MediaItem.FLAG_BROWSABLE));
            }
            return tabs;
        }
        // a song list's Shuffle item (all of its songs, with the full count) comes from Native.browse
        return rawBrowse(node);
    }

    private static final java.util.Map<String, String> PAGE_TITLES = java.util.Map.of(
        "all", "Tracks", "albums", "Albums", "artists", "Artists", "folders", "Folders", "genres", "Genres", "playlists", "Playlists");

    private static List<MediaItem> rawBrowse(String node) {
        List<MediaItem> items = new ArrayList<>();
        String raw = Native.browse(node);
        if (raw.isEmpty()) return items;
        for (String line : raw.split("\n")) {
            String[] cols = line.split("\t", -1);
            if (cols.length < 4) continue;
            // an album plays on tap: no track-list page between the menu and the player in the car
            boolean playable = "1".equals(cols[3]) || cols[0].startsWith("album\u001f") || cols[0].startsWith("album_any\u001f");
            String sub = cols[2].isEmpty() ? null : cols[2];
            items.add(item(cols[0], cols[1], sub, playable ? MediaItem.FLAG_PLAYABLE : MediaItem.FLAG_BROWSABLE));
        }
        return items;
    }

    private static MediaItem item(String id, String title, String subtitle, int flags) {
        return new MediaItem(new MediaDescription.Builder().setMediaId(id).setTitle(title).setSubtitle(subtitle).build(), flags);
    }

    private final Callback callback = new Callback();
    /** Presses of a headset's single button, counted until it goes quiet: 1 play/pause, 2 next, 3 previous. */
    private int presses;
    private final Runnable resolvePresses = () -> {
        int n = presses;
        presses = 0;
        boolean gestures = "1".equals(Native.setting("button_gestures"));
        if (n == 1) {
            if (state == PlaybackState.STATE_PLAYING) callback.onPause();
            else callback.onPlay();
        } else if (gestures && n == 2) {
            confirm(Native.rate(1));
        } else if (n == (gestures ? 3 : 2)) {
            callback.onSkipToNext();
        } else if (n >= 3) {
            callback.onSkipToPrevious();
        }
    };

    /** With button gestures on, a next or previous key waits a moment for the key that may follow it. */
    private int pendingKey;
    private final Runnable resolveKey = () -> {
        int k = pendingKey;
        pendingKey = 0;
        if (k == android.view.KeyEvent.KEYCODE_MEDIA_NEXT) callback.onSkipToNext();
        else if (k == android.view.KeyEvent.KEYCODE_MEDIA_PREVIOUS) callback.onSkipToPrevious();
    };

    /** Next twice = thumbs down (which skips), previous then next = undo the last rating; anything else as usual. */
    private void gestureKey(int code) {
        int before = pendingKey;
        main.removeCallbacks(resolveKey);
        pendingKey = 0;
        if (code == android.view.KeyEvent.KEYCODE_MEDIA_NEXT && before == code) {
            confirm(Native.rate(-1));
            return;
        }
        if (code == android.view.KeyEvent.KEYCODE_MEDIA_NEXT && before == android.view.KeyEvent.KEYCODE_MEDIA_PREVIOUS) {
            confirm(Native.undoRating());
            return;
        }
        if (before != 0) {
            pendingKey = before;
            resolveKey.run();
        }
        pendingKey = code;
        main.postDelayed(resolveKey, 500);
    }

    private final class Callback extends MediaSession.Callback {
        @Override
        public boolean onMediaButtonEvent(Intent i) {
            android.view.KeyEvent k = i.getParcelableExtra(Intent.EXTRA_KEY_EVENT, android.view.KeyEvent.class);
            int code = k == null ? 0 : k.getKeyCode();
            if ((code == android.view.KeyEvent.KEYCODE_MEDIA_NEXT || code == android.view.KeyEvent.KEYCODE_MEDIA_PREVIOUS)
                    && "1".equals(Native.setting("button_gestures"))) {
                if (k.getAction() == android.view.KeyEvent.ACTION_DOWN && k.getRepeatCount() == 0) gestureKey(code);
                return true;
            }
            if (code != android.view.KeyEvent.KEYCODE_HEADSETHOOK && code != android.view.KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE) {
                return super.onMediaButtonEvent(i); // dedicated play, pause, next, previous keys act at once
            }
            if (k.getAction() == android.view.KeyEvent.ACTION_DOWN && k.getRepeatCount() == 0) {
                presses++;
                main.removeCallbacks(resolvePresses);
                main.postDelayed(resolvePresses, 450);
            }
            return true;
        }

        @Override
        public void onPlay() {
            if (preparedSearch != null) {
                String[] p = preparedSearch;
                preparedSearch = null;
                playSearch(p[0], p[1]);
                return;
            }
            if (!startAudio()) return;
            if (state == PlaybackState.STATE_PAUSED) Native.cmd(Native.PLAY, 0);
            else playNodeAsync(RESUME); // the saved session (even before the startup restore lands), else shuffle
        }

        @Override
        public void onPlayFromMediaId(String id, Bundle extras) {
            if (RESUME.equals(id)) {
                onPlay();
                return;
            }
            playNodeAsync(id == null || id.isEmpty() ? SHUFFLE : id);
        }

        @Override
        public void onPlayFromSearch(String query, Bundle extras) {
            preparedSearch = null;
            playSearch(voiceId(query, extras), query);
        }

        @Override
        public void onPrepareFromSearch(String query, Bundle extras) {
            preparedSearch = new String[] {voiceId(query, extras), query};
        }

        @Override
        public void onSetRating(Rating r) {
            if (r != null && r.isRated() && r.getRatingStyle() == Rating.RATING_THUMB_UP_DOWN) confirm(Native.rate(r.isThumbUp() ? 1 : -1));
        }

        @Override
        public void onPause() {
            resumeOnGain = false; // paused by hand during a call: stay paused afterwards
            pausedAtZero = false;
            Native.cmd(Native.PAUSE, 0);
        }

        @Override
        public void onStop() {
            Native.cmd(Native.STOP, 0);
        }

        @Override
        public void onSkipToNext() {
            Native.cmd(Native.NEXT, 0);
        }

        @Override
        public void onSkipToPrevious() {
            Native.cmd(Native.PREV, 0);
        }

        @Override
        public void onSkipToQueueItem(long id) {
            if (!startAudio()) return;
            Native.cmd(Native.JUMP, id);
        }

        @Override
        public void onSeekTo(long ms) {
            Native.cmd(Native.SEEK, ms);
        }

        @Override
        public void onCustomAction(String action, Bundle extras) {
            if (LIKE.equals(action)) confirm(Native.rate(1));
            else if (DISLIKE.equals(action)) confirm(Native.rate(-1));
            else if (A_SHUFFLE.equals(action)) Native.cmd(Native.SHUFFLE, 0);
            else if (A_REPEAT.equals(action)) Native.cmd(Native.REPEAT, 0);
            else if (BACK10.equals(action)) Native.cmd(Native.SEEK_BY, -10_000);
            else if (FWD10.equals(action)) Native.cmd(Native.SEEK_BY, 10_000);
            else if (STOP.equals(action)) Native.cmd(Native.STOP, 0);
        }
    }

    // Spoken words over the music (track announcements, 👍/👎 confirmation), started on first use
    private android.speech.tts.TextToSpeech tts;
    private boolean ttsReady;
    private String ttsPending;

    private void say(String text) {
        if (text == null || text.isEmpty()) return;
        if (tts == null) {
            ttsPending = text;
            tts = new android.speech.tts.TextToSpeech(this, status -> {
                ttsReady = status == android.speech.tts.TextToSpeech.SUCCESS;
                if (ttsReady && ttsPending != null) say(ttsPending);
                ttsPending = null;
            });
            tts.setAudioAttributes(new AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_ASSISTANCE_NAVIGATION_GUIDANCE)
                .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH).build());
            return;
        }
        if (ttsReady) tts.speak(text, android.speech.tts.TextToSpeech.QUEUE_FLUSH, null, "snowbeat");
        else ttsPending = text;
    }

    /** Speaks what a 👍/👎 did, when that setting is on. */
    private void confirm(String said) {
        if ("1".equals(Native.setting("speak_rating"))) say(said);
    }

    private void onVolumeChanged() {
        int v = audio.getStreamVolume(AudioManager.STREAM_MUSIC);
        if (v == 0 && state == PlaybackState.STATE_PLAYING && "1".equals(Native.setting("pause_at_zero"))) {
            pausedAtZero = true;
            Native.cmd(Native.PAUSE, 0);
        } else if (v > 0 && pausedAtZero) {
            pausedAtZero = false;
            if (state == PlaybackState.STATE_PAUSED) Native.cmd(Native.PLAY, 0);
        }
    }

    @Override
    public void onDestroy() {
        alive = false;
        if (live == this) live = null;
        if (hasFocus) audio.abandonAudioFocusRequest(focus);
        unregisterReceiver(volumeReceiver);
        unregisterReceiver(headsetPlug);
        audio.unregisterAudioDeviceCallback(btAudio);
        unregisterReceiver(carMode);
        unregisterReceiver(screenOff);
        unregisterReceiver(codecChanged);
        if (a2dp != null) getSystemService(android.bluetooth.BluetoothManager.class).getAdapter().closeProfileProxy(android.bluetooth.BluetoothProfile.A2DP, a2dp);
        remote.remove();
        getContentResolver().unregisterContentObserver(mediaChanged);
        main.removeCallbacks(rescan);
        Native.cmd(Native.STOP, 0);
        if (noisyOn) unregisterReceiver(noisy);
        session.release();
        if (tts != null) tts.shutdown();
        super.onDestroy();
    }
}
