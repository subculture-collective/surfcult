package is.xyz.mpv;

import android.content.Context;
import android.util.Log;
import android.view.Surface;

/**
 * The JNI surface of mpv-android's libplayer.so. The native code looks these
 * names up, so the package, class and signatures must match mpv-android's
 * MPVLib.kt.
 */
public final class MPVLib {
    static {
        System.loadLibrary("mpv");
        System.loadLibrary("player");
    }

    public static native void create(Context appctx);
    public static native void init();
    public static native void destroy();
    public static native void attachSurface(Surface surface);
    public static native void detachSurface();
    public static native void command(String[] cmd);
    public static native int setOptionString(String name, String value);
    public static native Integer getPropertyInt(String property);
    public static native Double getPropertyDouble(String property);
    public static native String getPropertyString(String property);
    public static native void setPropertyString(String property, String value);
    public static native void observeProperty(String property, int format);

    public static void eventProperty(String property) {}
    public static void eventProperty(String property, long value) {}
    public static void eventProperty(String property, boolean value) {}
    public static void eventProperty(String property, double value) {}
    public static void eventProperty(String property, String value) {}

    public static void event(int eventId) {
        Log.i("surfcult-mpv", "event " + eventId);
    }

    public static void logMessage(String prefix, int level, String text) {
        // 30 is warn; 40 info. Keep info so we see VO and hwdec choices.
        if (level <= 40) {
            Log.i("surfcult-mpv", "[" + prefix + "] " + text.trim());
        }
    }
}
