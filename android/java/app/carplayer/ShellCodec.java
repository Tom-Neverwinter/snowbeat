package app.carplayer;

import android.bluetooth.BluetoothAdapter;
import android.bluetooth.BluetoothDevice;
import android.bluetooth.BluetoothProfile;
import android.content.AttributionSource;
import android.content.Context;
import android.content.ContextWrapper;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;

/**
 * Runs as the shell user, started through Shizuku with app_process and this APK as its class path (#167): shows or
 * sets the Bluetooth codec of the device playing, which takes BLUETOOTH_PRIVILEGED, a right only the shell and the
 * system have. Arguments: none (show), or a codec type (0 SBC, 1 AAC, 2 aptX, 3 aptX HD, 4 LDAC) and for LDAC its
 * quality (1000 = 990 kbps, 1001 = 660, 1002 = 330, 1003 = best effort). Prints one line: "OK <codec>" or "ERR <why>".
 */
public final class ShellCodec {
    private static Context shellContext() throws Exception {
        Class<?> at = Class.forName("android.app.ActivityThread");
        // Bluetooth is a mainline module: its service lookup is wired up here, as in an app process
        at.getDeclaredMethod("initializeMainlineModules").invoke(null);
        Constructor<?> c = at.getDeclaredConstructor();
        c.setAccessible(true);
        Object thread = c.newInstance();
        Field f = at.getDeclaredField("sCurrentActivityThread");
        f.setAccessible(true);
        f.set(null, thread);
        Context sys = (Context) at.getDeclaredMethod("getSystemContext").invoke(thread);
        return new ContextWrapper(sys) {
            @Override public String getPackageName() { return "com.android.shell"; }
            @Override public String getOpPackageName() { return "com.android.shell"; }
            @Override public AttributionSource getAttributionSource() { return new AttributionSource.Builder(Process.SHELL_UID).setPackageName("com.android.shell").build(); }
            @Override public Context getApplicationContext() { return this; }
        };
    }

    public static void main(String[] args) throws Exception {
        Looper.prepareMainLooper();
        Context ctx = shellContext();
        BluetoothAdapter ad = BluetoothAdapter.getDefaultAdapter();
        if (ad == null) {
            System.out.println("ERR Bluetooth isn't available");
            return;
        }
        ad.getProfileProxy(ctx, new BluetoothProfile.ServiceListener() {
            public void onServiceConnected(int p, BluetoothProfile proxy) {
                String r;
                try {
                    r = work(proxy, args);
                } catch (Throwable t) {
                    Throwable c = t.getCause() != null ? t.getCause() : t;
                    r = "ERR " + c.getClass().getSimpleName() + ": " + c.getMessage();
                }
                System.out.println(r);
                System.exit(0);
            }
            public void onServiceDisconnected(int p) {}
        }, BluetoothProfile.A2DP);
        new Handler(Looper.getMainLooper()).postDelayed(() -> { System.out.println("ERR Bluetooth didn't answer"); System.exit(1); }, 5000);
        Looper.loop();
    }

    private static String describe(Object cfg) throws Exception {
        int type = (int) cfg.getClass().getMethod("getCodecType").invoke(cfg);
        String[] names = {"SBC", "AAC", "aptX", "aptX HD", "LDAC"};
        String n = type >= 0 && type < names.length ? names[type] : "codec " + type;
        if (type == 4) {
            long q = (long) cfg.getClass().getMethod("getCodecSpecific1").invoke(cfg);
            n += q == 1000 ? " 990 kbps" : q == 1001 ? " 660 kbps" : q == 1002 ? " 330 kbps" : " best effort";
        }
        int rate = (int) cfg.getClass().getMethod("getSampleRate").invoke(cfg);
        int bits = (int) cfg.getClass().getMethod("getBitsPerSample").invoke(cfg);
        // the SAMPLE_RATE_* and BITS_PER_SAMPLE_* flags
        String[] rates = {"44.1", "48", "88.2", "96", "176.4", "192"};
        int r = Integer.numberOfTrailingZeros(rate), b = Integer.numberOfTrailingZeros(bits);
        if (rate != 0 && r < rates.length) n += ", " + rates[r] + " kHz";
        if (bits != 0 && b < 3) n += ", " + (16 + 8 * b) + "-bit";
        return n;
    }

    private static String work(Object p, String[] args) throws Exception {
        Class<?> pc = p.getClass();
        BluetoothDevice dev = (BluetoothDevice) pc.getMethod("getActiveDevice").invoke(p);
        if (dev == null) return "ERR no Bluetooth headphones or car are playing";
        Object st = pc.getMethod("getCodecStatus", BluetoothDevice.class).invoke(p, dev);
        if (st == null) return "ERR " + dev.getName() + " didn't say its codec";
        if (args.length == 0) return "OK " + dev.getName() + ": " + describe(st.getClass().getMethod("getCodecConfig").invoke(st));
        int want = Integer.parseInt(args[0]);
        boolean can = false;
        for (Object c : (java.util.List<?>) st.getClass().getMethod("getCodecsSelectableCapabilities").invoke(st))
            can |= (int) c.getClass().getMethod("getCodecType").invoke(c) == want;
        if (!can) return "ERR " + dev.getName() + " can't use that codec";
        Class<?> b = Class.forName("android.bluetooth.BluetoothCodecConfig$Builder");
        Object bl = b.getConstructor().newInstance();
        b.getMethod("setCodecType", int.class).invoke(bl, want);
        b.getMethod("setCodecPriority", int.class).invoke(bl, 1000000); // CODEC_PRIORITY_HIGHEST
        if (args.length >= 2) b.getMethod("setCodecSpecific1", long.class).invoke(bl, Long.parseLong(args[1]));
        Object cfg = b.getMethod("build").invoke(bl);
        pc.getMethod("setCodecConfigPreference", BluetoothDevice.class, cfg.getClass()).invoke(p, dev, cfg);
        // the switch takes a moment; report what it settled on
        for (int i = 0; i < 15; i++) {
            Thread.sleep(200);
            st = pc.getMethod("getCodecStatus", BluetoothDevice.class).invoke(p, dev);
            Object now = st.getClass().getMethod("getCodecConfig").invoke(st);
            if ((int) now.getClass().getMethod("getCodecType").invoke(now) == want && i >= 4) return "OK " + dev.getName() + ": " + describe(now);
        }
        return "OK " + dev.getName() + " stayed on " + describe(st.getClass().getMethod("getCodecConfig").invoke(st));
    }
}
