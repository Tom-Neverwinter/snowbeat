package app.carplayer;

import android.content.ComponentName;
import android.media.MediaMetadata;
import android.media.session.MediaController;
import android.media.session.MediaSessionManager;
import android.media.session.PlaybackState;
import android.service.notification.NotificationListenerService;

import androidx.wear.tiles.TileService;

import java.util.ArrayList;
import java.util.List;

/** The song for the tile, read from the watch's own copy of Snowbeat's media session (what the watch's media
 *  controls show). Needed where the watch's Play services won't pass the phone's messages to this app. Runs once
 *  notification access is granted: adb shell cmd notification allow_listener app.carplayer/app.carplayer.NowListener */
public class NowListener extends NotificationListenerService {
    private MediaSessionManager msm;
    /** The watch's copy of Snowbeat's session, while one is active. */
    private static volatile MediaController current;
    private final List<MediaController> watched = new ArrayList<>();
    private final MediaController.Callback changed = new MediaController.Callback() {
        @Override
        public void onMetadataChanged(MediaMetadata m) {
            update();
        }

        @Override
        public void onPlaybackStateChanged(PlaybackState s) {
            update();
        }
    };
    private final MediaSessionManager.OnActiveSessionsChangedListener sessions = list -> watch(list);

    @Override
    public void onListenerConnected() {
        msm = getSystemService(MediaSessionManager.class);
        ComponentName me = new ComponentName(this, NowListener.class);
        msm.addOnActiveSessionsChangedListener(sessions, me);
        watch(msm.getActiveSessions(me));
    }

    @Override
    public void onListenerDisconnected() {
        if (msm != null) msm.removeOnActiveSessionsChangedListener(sessions);
        watch(null);
    }

    private void watch(List<MediaController> list) {
        for (MediaController c : watched) c.unregisterCallback(changed);
        watched.clear();
        if (list != null) {
            // the bridged session is owned by the watch's media app; its tag names the phone app
            for (MediaController c : list) {
                if (c.getPackageName().equals(getPackageName()) || String.valueOf(c.getTag()).contains(getPackageName())) {
                    c.registerCallback(changed);
                    watched.add(c);
                }
            }
        }
        current = watched.isEmpty() ? null : watched.get(0);
        update();
    }

    /** A tile button through the watch's copy of the session; false when there is none (or for 👍, which only the
     *  phone app understands), so the tile messages the phone instead. */
    static boolean control(String click) {
        MediaController c = current;
        if (c == null) return false;
        MediaController.TransportControls t = c.getTransportControls();
        PlaybackState s = c.getPlaybackState();
        boolean playing = s != null && (s.getState() == PlaybackState.STATE_PLAYING || s.getState() == PlaybackState.STATE_BUFFERING);
        switch (click) {
            case "toggle" -> {
                if (playing) t.pause();
                else t.play();
            }
            case "next" -> t.skipToNext();
            case "prev" -> t.skipToPrevious();
            default -> {
                return false;
            }
        }
        return true;
    }

    private void update() {
        if (watched.isEmpty()) return;
        MediaController c = watched.get(0);
        MediaMetadata m = c.getMetadata();
        if (m == null) return;
        PlaybackState s = c.getPlaybackState();
        String title = String.valueOf(m.getText(MediaMetadata.METADATA_KEY_TITLE));
        CharSequence artist = m.getText(MediaMetadata.METADATA_KEY_ARTIST);
        // the watch's copy of a playing session reports BUFFERING
        boolean playing = s != null && (s.getState() == PlaybackState.STATE_PLAYING || s.getState() == PlaybackState.STATE_BUFFERING);
        String now = (playing ? "1" : "0") + "\n" + title + "\n" + (artist == null ? "" : artist);
        android.content.SharedPreferences p = getSharedPreferences("now", MODE_PRIVATE);
        if (now.equals(p.getString("now", ""))) return;
        p.edit().putString("now", now).apply();
        TileService.getUpdater(this).requestUpdate(SnowTile.class);
    }
}
