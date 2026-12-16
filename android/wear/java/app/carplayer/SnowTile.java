package app.carplayer;

import static androidx.wear.protolayout.ColorBuilders.argb;
import static androidx.wear.protolayout.DimensionBuilders.dp;
import static androidx.wear.protolayout.DimensionBuilders.expand;
import static androidx.wear.protolayout.DimensionBuilders.sp;

import android.content.Context;

import androidx.concurrent.futures.ResolvableFuture;
import androidx.wear.protolayout.ActionBuilders;
import androidx.wear.protolayout.LayoutElementBuilders;
import androidx.wear.protolayout.LayoutElementBuilders.Box;
import androidx.wear.protolayout.LayoutElementBuilders.Column;
import androidx.wear.protolayout.LayoutElementBuilders.LayoutElement;
import androidx.wear.protolayout.LayoutElementBuilders.Row;
import androidx.wear.protolayout.LayoutElementBuilders.Spacer;
import androidx.wear.protolayout.LayoutElementBuilders.Text;
import androidx.wear.protolayout.ModifiersBuilders;
import androidx.wear.protolayout.ResourceBuilders;
import androidx.wear.protolayout.TimelineBuilders;
import androidx.wear.tiles.RequestBuilders;
import androidx.wear.tiles.TileBuilders;
import androidx.wear.tiles.TileService;

import com.google.android.gms.wearable.Wearable;
import com.google.common.util.concurrent.ListenableFuture;

import java.nio.charset.StandardCharsets;

/** The Snowbeat tile: what the phone is playing, with previous / play-pause / next and 👍. A button sends its id to
 *  the phone (WearListener there); the phone's /snowbeat/now answer then redraws the tile via WatchListener. */
public class SnowTile extends TileService {
    private static final String RES = "1";
    private static final int TEXT = 0xFFFFFFFF, DIM = 0xFFAAB4C8, BUTTON = 0xFF24324A;

    @Override
    protected ListenableFuture<TileBuilders.Tile> onTileRequest(RequestBuilders.TileRequest req) {
        String click = req.getCurrentState().getLastClickableId();
        if (!click.isEmpty() && !NowListener.control(click)) send(this, "/snowbeat/cmd", click);
        // ask the phone what's playing (after a button, give it a moment to act); the tile only redraws when the
        // answer differs from what it shows, so asking on every draw can't loop
        new android.os.Handler(android.os.Looper.getMainLooper()).postDelayed(() -> ask(this), click.isEmpty() ? 0 : 700);
        String[] now = getSharedPreferences("now", MODE_PRIVATE).getString("now", "0\nSnowbeat\non your phone").split("\n", 3);
        boolean playing = "1".equals(now[0]);
        if ("toggle".equals(click)) playing = !playing; // until the phone's own update arrives
        ResolvableFuture<TileBuilders.Tile> f = ResolvableFuture.create();
        f.set(new TileBuilders.Tile.Builder()
            .setResourcesVersion(RES)
            .setTileTimeline(TimelineBuilders.Timeline.fromLayoutElement(
                layout(now.length > 1 ? now[1] : "", now.length > 2 ? now[2] : "", playing)))
            .build());
        return f;
    }

    @Override
    protected ListenableFuture<ResourceBuilders.Resources> onTileResourcesRequest(RequestBuilders.ResourcesRequest req) {
        ResourceBuilders.Resources.Builder r = new ResourceBuilders.Resources.Builder().setVersion(RES);
        int[] ids = {R.drawable.ic_skip_prev, R.drawable.ic_play, R.drawable.ic_pause, R.drawable.ic_skip_next, R.drawable.thumb_up};
        String[] names = {"prev", "play", "pause", "next", "like"};
        for (int i = 0; i < ids.length; i++) {
            r.addIdToImageMapping(names[i], new ResourceBuilders.ImageResource.Builder()
                .setAndroidResourceByResId(new ResourceBuilders.AndroidImageResourceByResId.Builder().setResourceId(ids[i]).build())
                .build());
        }
        ResolvableFuture<ResourceBuilders.Resources> f = ResolvableFuture.create();
        f.set(r.build());
        return f;
    }

    /** Requests "1\ntitle\nartist" from the phone (WearListener.onRequest); a new answer redraws the tile. */
    static void ask(Context c) {
        Wearable.getNodeClient(c).getConnectedNodes().addOnSuccessListener(nodes -> {
            for (com.google.android.gms.wearable.Node n : nodes) {
                Wearable.getMessageClient(c).sendRequest(n.getId(), "/snowbeat/ask", new byte[0]).addOnSuccessListener(b -> {
                    String now = new String(b, StandardCharsets.UTF_8);
                    android.content.SharedPreferences p = c.getSharedPreferences("now", MODE_PRIVATE);
                    if (now.isEmpty() || now.equals(p.getString("now", ""))) return;
                    p.edit().putString("now", now).apply();
                    TileService.getUpdater(c).requestUpdate(SnowTile.class);
                });
            }
        });
    }

    /** A message to every connected phone: a button's id ("toggle", "next", "prev", "like") on /snowbeat/cmd. */
    static void send(Context c, String path, String body) {
        byte[] b = body.getBytes(StandardCharsets.UTF_8);
        Wearable.getNodeClient(c).getConnectedNodes().addOnSuccessListener(nodes -> {
            for (com.google.android.gms.wearable.Node n : nodes) Wearable.getMessageClient(c).sendMessage(n.getId(), path, b);
        });
    }

    private static LayoutElement layout(String title, String artist, boolean playing) {
        Row buttons = new Row.Builder()
            .setVerticalAlignment(LayoutElementBuilders.VERTICAL_ALIGN_CENTER)
            .addContent(button("prev", "prev", 40))
            .addContent(new Spacer.Builder().setWidth(dp(6)).build())
            .addContent(button("toggle", playing ? "pause" : "play", 52))
            .addContent(new Spacer.Builder().setWidth(dp(6)).build())
            .addContent(button("next", "next", 40))
            .build();
        Column col = new Column.Builder()
            .setHorizontalAlignment(LayoutElementBuilders.HORIZONTAL_ALIGN_CENTER)
            .addContent(text(title, 15, TEXT, 2))
            .addContent(text(artist, 12, DIM, 1))
            .addContent(new Spacer.Builder().setHeight(dp(10)).build())
            .addContent(buttons)
            .addContent(new Spacer.Builder().setHeight(dp(8)).build())
            .addContent(button("like", "like", 36))
            .build();
        return new Box.Builder().setWidth(expand()).setHeight(expand())
            .setModifiers(new ModifiersBuilders.Modifiers.Builder()
                .setPadding(new ModifiersBuilders.Padding.Builder().setStart(dp(12)).setEnd(dp(12)).build())
                .build())
            .addContent(col).build();
    }

    private static LayoutElement text(String s, float size, int color, int lines) {
        return new Text.Builder().setText(s).setMaxLines(lines)
            .setFontStyle(new LayoutElementBuilders.FontStyle.Builder().setSize(sp(size)).setColor(argb(color)).build())
            .build();
    }

    private static LayoutElement button(String id, String image, float size) {
        return new Box.Builder().setWidth(dp(size)).setHeight(dp(size))
            .setModifiers(new ModifiersBuilders.Modifiers.Builder()
                .setClickable(new ModifiersBuilders.Clickable.Builder().setId(id)
                    .setOnClick(new ActionBuilders.LoadAction.Builder().build()).build())
                .setBackground(new ModifiersBuilders.Background.Builder().setColor(argb(BUTTON))
                    .setCorner(new ModifiersBuilders.Corner.Builder().setRadius(dp(size / 2)).build()).build())
                .build())
            .addContent(new LayoutElementBuilders.Image.Builder().setResourceId(image)
                .setWidth(dp(size * 0.55f)).setHeight(dp(size * 0.55f))
                .setColorFilter(new LayoutElementBuilders.ColorFilter.Builder().setTint(argb(TEXT)).build())
                .build())
            .build();
    }
}
