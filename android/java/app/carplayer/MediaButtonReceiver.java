package app.carplayer;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;

/** Media buttons (Bluetooth, car, headset) when our process isn't running: hand the key to PlaybackService.
 *  A media-button broadcast lets the app start its foreground service from the background. */
public class MediaButtonReceiver extends BroadcastReceiver {
    @Override
    public void onReceive(Context c, Intent i) {
        if (!Intent.ACTION_MEDIA_BUTTON.equals(i.getAction())) return;
        try {
            c.startForegroundService(new Intent(c, PlaybackService.class).setAction(PlaybackService.MEDIA_BUTTON).putExtras(i));
        } catch (IllegalStateException e) { // another app sent it, not a real key: Android refuses the start
            android.util.Log.w("Snowbeat", "media button refused: " + e.getMessage());
        }
    }
}
