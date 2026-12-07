package tv.subcult.surfcult;

import android.app.Activity;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.view.KeyEvent;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.WindowManager;

import java.io.File;
import java.io.IOException;
import java.nio.file.Files;

import is.xyz.mpv.MPVLib;

/**
 * Player spike: libmpv on a SurfaceView, options and a URL from the intent,
 * playback stats and key codes in logcat (tag "surfcult").
 *
 * Options come from intent extras, or from spike.txt ("url=" and "opts="
 * lines) in /sdcard/Android/data/tv.subcult.surfcult/files/.
 */
public final class MainActivity extends Activity implements SurfaceHolder.Callback {
    private static final String TAG = "surfcult";
    private static final String[] STATS = {
        "hwdec-current", "video-params/pixelformat", "width", "height",
        "container-fps", "estimated-vf-fps", "display-fps",
        "frame-drop-count", "decoder-frame-drop-count",
        "mistimed-frame-count", "vo-delayed-frame-count", "avsync",
    };

    private final Handler handler = new Handler(Looper.getMainLooper());
    private String url;
    private boolean started;

    private final Runnable stats = this::logStats;

    private void logStats() {
        StringBuilder line = new StringBuilder("stats");
        for (String p : STATS) {
            line.append(' ').append(p).append('=').append(MPVLib.getPropertyString(p));
        }
        Log.i(TAG, line.toString());
        handler.postDelayed(stats, 2000);
    }

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        SurfaceView view = new SurfaceView(this);
        setContentView(view);

        url = getIntent().getStringExtra("url");
        String opts = getIntent().getStringExtra("opts");
        // Without extras, read "url=" and "opts=" lines from spike.txt in the
        // app's external files directory.
        File conf = new File(getExternalFilesDir(null), "spike.txt");
        if (url == null && conf.exists()) {
            try {
                for (String line : Files.readAllLines(conf.toPath())) {
                    if (line.startsWith("url=")) url = line.substring(4).trim();
                    if (line.startsWith("opts=")) opts = line.substring(5).trim();
                }
            } catch (IOException e) {
                Log.e(TAG, "cannot read " + conf, e);
            }
        }

        MPVLib.create(getApplicationContext());
        set("config", "no");
        // vo=gpu composites as black on the Fire TV; gpu-next shows.
        set("vo", "gpu-next");
        set("egl-output-format", "rgba8");
        set("gpu-context", "android");
        set("opengl-es", "yes");
        set("hwdec", "mediacodec-copy");
        set("hwdec-codecs", "h264,hevc,mpeg4,mpeg2video,vp8,vp9,av1");
        set("ao", "audiotrack,opensles");
        set("idle", "yes");
        set("keep-open", "no");
        set("ytdl", "no");
        set("gpu-shader-cache-dir", getCacheDir().getPath());
        set("input-ipc-server", getFilesDir().getPath() + "/mpv.sock");
        if (opts != null) {
            for (String kv : opts.split(";")) {
                int eq = kv.indexOf('=');
                if (eq > 0) set(kv.substring(0, eq), kv.substring(eq + 1));
            }
        }
        MPVLib.init();
        set("force-window", "no");
        view.getHolder().addCallback(this);
    }

    private static void set(String name, String value) {
        int r = MPVLib.setOptionString(name, value);
        Log.i(TAG, "option " + name + "=" + value + (r < 0 ? " FAILED " + r : ""));
    }

    @Override
    public void surfaceCreated(SurfaceHolder holder) {
        MPVLib.attachSurface(holder.getSurface());
        MPVLib.setOptionString("force-window", "yes");
        if (!started && url != null) {
            started = true;
            MPVLib.command(new String[] {"loadfile", url});
        } else {
            MPVLib.setPropertyString("vo", "gpu-next");
        }
        handler.postDelayed(stats, 2000);
    }

    @Override
    public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
        MPVLib.setPropertyString("android-surface-size", width + "x" + height);
        Log.i(TAG, "surface " + width + "x" + height);
    }

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {
        handler.removeCallbacks(stats);
        MPVLib.setPropertyString("vo", "null");
        MPVLib.setPropertyString("force-window", "no");
        MPVLib.detachSurface();
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        Log.i(TAG, "key action=" + event.getAction()
                + " code=" + event.getKeyCode()
                + " name=" + KeyEvent.keyCodeToString(event.getKeyCode())
                + " scan=" + event.getScanCode());
        if (event.getKeyCode() == KeyEvent.KEYCODE_BACK) {
            return super.dispatchKeyEvent(event);
        }
        return true;
    }

    @Override
    protected void onDestroy() {
        handler.removeCallbacks(stats);
        MPVLib.destroy();
        super.onDestroy();
    }
}
