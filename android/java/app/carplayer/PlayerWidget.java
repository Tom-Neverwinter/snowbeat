package app.carplayer;

import android.app.PendingIntent;
import android.appwidget.AppWidgetManager;
import android.appwidget.AppWidgetProvider;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.graphics.Bitmap;
import android.view.KeyEvent;
import android.widget.RemoteViews;

/** Home-screen widget: cover, title and artist, previous / play-pause / next. PlaybackService pushes each change. */
public class PlayerWidget extends AppWidgetProvider {
    private static String title = "Snowbeat", artist = "";
    private static boolean playing;
    private static Bitmap art;

    @Override
    public void onUpdate(Context c, AppWidgetManager m, int[] ids) {
        m.updateAppWidget(ids, views(c));
    }

    /** The service's now-playing, shown on every placed widget. */
    static void show(Context c, String t, String a, boolean isPlaying, Bitmap cover) {
        title = t == null || t.isEmpty() ? "Snowbeat" : t;
        artist = a == null ? "" : a;
        playing = isPlaying;
        art = cover;
        AppWidgetManager m = AppWidgetManager.getInstance(c);
        int[] ids = m.getAppWidgetIds(new ComponentName(c, PlayerWidget.class));
        if (ids.length > 0) m.updateAppWidget(ids, views(c));
    }

    /** One layout per size: 4×1 row, 4×2 with a big cover, 2×2 square; the launcher picks by the widget's size. */
    private static RemoteViews views(Context c) {
        // a RemoteViews bitmap goes over binder: keep it small
        if (art != null && art.getWidth() > 192) art = Bitmap.createScaledBitmap(art, 192, Math.max(1, 192 * art.getHeight() / art.getWidth()), true);
        java.util.Map<android.util.SizeF, RemoteViews> m = new java.util.HashMap<>();
        m.put(new android.util.SizeF(110, 110), layout(c, R.layout.widget_small));
        m.put(new android.util.SizeF(250, 40), layout(c, R.layout.widget));
        m.put(new android.util.SizeF(250, 110), layout(c, R.layout.widget_tall));
        return new RemoteViews(m);
    }

    private static RemoteViews layout(Context c, int id) {
        RemoteViews v = new RemoteViews(c.getPackageName(), id);
        v.setTextViewText(R.id.w_title, title);
        v.setTextViewText(R.id.w_artist, artist);
        if (art != null) v.setImageViewBitmap(R.id.w_art, art);
        else v.setImageViewResource(R.id.w_art, R.drawable.ic_album);
        v.setImageViewResource(R.id.w_play, playing ? android.R.drawable.ic_media_pause : android.R.drawable.ic_media_play);
        v.setOnClickPendingIntent(R.id.w_prev, key(c, KeyEvent.KEYCODE_MEDIA_PREVIOUS));
        v.setOnClickPendingIntent(R.id.w_play, key(c, playing ? KeyEvent.KEYCODE_MEDIA_PAUSE : KeyEvent.KEYCODE_MEDIA_PLAY));
        v.setOnClickPendingIntent(R.id.w_next, key(c, KeyEvent.KEYCODE_MEDIA_NEXT));
        Intent open = new Intent(c, MainActivity.class).setFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_SINGLE_TOP);
        v.setOnClickPendingIntent(R.id.w_root, PendingIntent.getActivity(c, 0, open, PendingIntent.FLAG_IMMUTABLE));
        return v;
    }

    /** The same path as a headset key: the service handles it through the media session. */
    private static PendingIntent key(Context c, int code) {
        Intent i = new Intent(c, PlaybackService.class)
            .setAction(PlaybackService.MEDIA_BUTTON)
            .putExtra(Intent.EXTRA_KEY_EVENT, new KeyEvent(KeyEvent.ACTION_DOWN, code));
        return PendingIntent.getForegroundService(c, code, i, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
    }
}
