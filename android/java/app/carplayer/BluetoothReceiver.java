package app.carplayer;

import android.bluetooth.BluetoothProfile;
import android.content.BroadcastReceiver;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;

/** "Play when Bluetooth audio connects" while the player's service isn't running, which is the usual state when getting
 *  into the car: Android stops the service about a minute after a pause. Needs "Nearby devices"; that broadcast also
 *  lets the app start its foreground service from the background. Off in the manifest, on with the setting. */
public class BluetoothReceiver extends BroadcastReceiver {
    @Override
    public void onReceive(Context c, Intent i) {
        if (!"android.bluetooth.a2dp.profile.action.CONNECTION_STATE_CHANGED".equals(i.getAction())) return;
        if (i.getIntExtra(BluetoothProfile.EXTRA_STATE, 0) != BluetoothProfile.STATE_CONNECTED) return;
        if (PlaybackService.live != null) return; // it hears of the new output by itself
        try {
            c.startForegroundService(new Intent(c, PlaybackService.class).setAction(PlaybackService.BT_CONNECTED));
        } catch (IllegalStateException e) {
            android.util.Log.w("Snowbeat", "Bluetooth start refused: " + e.getMessage());
        }
    }

    static void enable(Context c, boolean on) {
        c.getPackageManager().setComponentEnabledSetting(new ComponentName(c, BluetoothReceiver.class),
            on ? PackageManager.COMPONENT_ENABLED_STATE_ENABLED : PackageManager.COMPONENT_ENABLED_STATE_DEFAULT, PackageManager.DONT_KILL_APP);
    }
}
