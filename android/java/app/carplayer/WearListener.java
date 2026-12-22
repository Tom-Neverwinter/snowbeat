package app.carplayer;

import android.content.Context;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;

import com.google.android.gms.wearable.MessageEvent;
import com.google.android.gms.wearable.Wearable;
import com.google.android.gms.wearable.WearableListenerService;

import java.nio.charset.StandardCharsets;

/** The phone end of the watch link (Google's Wearable Data Layer messages): the watch tile's buttons come in on
 *  /snowbeat/cmd, and what is playing goes back as the reply to the tile's /snowbeat/ask request (and as a /snowbeat/now message on each change, where Play services allows it). */
public class WearListener extends WearableListenerService {
    static final String CMD = "/snowbeat/cmd", ASK = "/snowbeat/ask", NOW = "/snowbeat/now";
    private static volatile String title = "", artist = "";
    private static volatile boolean playing;

    @Override
    public void onMessageReceived(MessageEvent e) {
        if (!CMD.equals(e.getPath())) return;
        String c = new String(e.getData(), StandardCharsets.UTF_8);
        // shortcut: dropped when Snowbeat isn't running; starting it from the watch would need a foreground start
        new Handler(Looper.getMainLooper()).post(() -> {
            if (PlaybackService.live != null) PlaybackService.live.watchCommand(c);
        });
    }

    /** The watch tile asking what's playing: answered as the reply to its request. A message from the phone was
     *  refused by Play services on the test watch ("Target is NOT valid"), but replies get through. */
    @Override
    public com.google.android.gms.tasks.Task<byte[]> onRequest(String nodeId, String path, byte[] request) {
        return com.google.android.gms.tasks.Tasks.forResult(ASK.equals(path) ? now() : new byte[0]);
    }

    /** Empty when nothing has played since the app started: the tile then keeps the last song it showed. */
    private static byte[] now() {
        if (title.isEmpty()) return new byte[0];
        return ((playing ? "1" : "0") + "\n" + title + "\n" + artist).getBytes(StandardCharsets.UTF_8);
    }

    /** Called on a track or play/pause change. */
    static void publish(Context c, String t, String a, boolean p) {
        title = t;
        artist = a;
        playing = p;
        send(c);
    }

    /** "1\ntitle\nartist" to every connected watch; a phone without Play services or a watch just logs it. */
    private static void send(Context c) {
        try {
            byte[] b = now();
            if (b.length == 0) return;
            Wearable.getNodeClient(c).getConnectedNodes()
                .addOnSuccessListener(nodes -> {
                    for (com.google.android.gms.wearable.Node n : nodes) Wearable.getMessageClient(c).sendMessage(n.getId(), NOW, b)
                        .addOnFailureListener(x -> Log.i("CarPlayer", "watch message: " + x));
                })
                .addOnFailureListener(x -> Log.i("CarPlayer", "watch: " + x));
        } catch (Throwable t) {
            Log.i("CarPlayer", "watch: " + t);
        }
    }
}
