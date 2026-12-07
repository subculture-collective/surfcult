package tv.subcult.surfcult;

import android.app.Activity;
import android.os.Bundle;
import android.system.ErrnoException;
import android.system.Os;
import android.util.Log;
import android.view.KeyEvent;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.WindowManager;
import android.widget.Toast;

import java.io.File;
import java.io.IOException;
import java.nio.file.Files;

import is.xyz.mpv.MPVLib;

/**
 * The TV: libmpv on a full-screen SurfaceView, driven by surfcult's Rust
 * run loop over MPV's IPC socket at files/run/mpv.sock.
 *
 * Settings are environment variables: SURFCULT_FILES_DIR (set here) and
 * the KEY=VALUE lines of files/surfcult.env, such as SURFCULT_JELLYFIN_URL
 * and SURFCULT_JELLYFIN_API_KEY_FILE. The config and database are
 * files/channels.toml and files/surfcult.db.
 *
 * Leaving the app stops the TV and ends the process; opening it starts a
 * new one.
 */
public final class MainActivity extends Activity implements SurfaceHolder.Callback {
    private static final String TAG = "surfcult";

    private Thread tv;
    private boolean stopping;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        SurfaceView view = new SurfaceView(this);
        setContentView(view);

        File files = getFilesDir();
        File run = new File(files, "run");
        try {
            setEnvironment(files);
            run.mkdirs();
            // The player refuses a runtime directory others can open.
            Os.chmod(run.getPath(), 0700);
        } catch (IOException | ErrnoException e) {
            Log.e(TAG, "cannot prepare the environment", e);
        }

        MPVLib.create(getApplicationContext());
        set("config", "no");
        set("profile", "fast");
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
        set("prefetch-playlist", "yes");
        set("ytdl", "no");
        set("gpu-shader-cache-dir", getCacheDir().getPath());
        set("input-ipc-server", new File(run, "mpv.sock").getPath());
        MPVLib.init();
        set("force-window", "no");
        view.getHolder().addCallback(this);
    }

    /** Sets SURFCULT_FILES_DIR and the variables in files/surfcult.env. */
    private static void setEnvironment(File files) throws IOException, ErrnoException {
        Os.setenv("SURFCULT_FILES_DIR", files.getPath(), true);
        File env = new File(files, "surfcult.env");
        if (!env.exists()) {
            return;
        }
        for (String line : Files.readAllLines(env.toPath())) {
            line = line.trim();
            int eq = line.indexOf('=');
            if (line.isEmpty() || line.startsWith("#") || eq <= 0) {
                continue;
            }
            Os.setenv(line.substring(0, eq).trim(), line.substring(eq + 1).trim(), true);
        }
    }

    private static void set(String name, String value) {
        if (MPVLib.setOptionString(name, value) < 0) {
            Log.w(TAG, "MPV refused the option " + name + "=" + value);
        }
    }

    @Override
    public void surfaceCreated(SurfaceHolder holder) {
        MPVLib.attachSurface(holder.getSurface());
        MPVLib.setOptionString("force-window", "yes");
        if (tv == null) {
            // The run loop starts once MPV has a surface to draw on.
            tv = new Thread(this::runTv, "surfcult-tv");
            tv.start();
        } else {
            MPVLib.setPropertyString("vo", "gpu-next");
        }
    }

    private void runTv() {
        int status = Native.run();
        Log.i(TAG, "the TV stopped with status " + status);
        runOnUiThread(() -> {
            if (!stopping) {
                if (status != 0) {
                    Toast.makeText(this, "surfcult stopped; see logcat", Toast.LENGTH_LONG).show();
                }
                finishAndRemoveTask();
            }
        });
    }

    @Override
    public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
        MPVLib.setPropertyString("android-surface-size", width + "x" + height);
    }

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {
        MPVLib.setPropertyString("vo", "null");
        MPVLib.setPropertyString("force-window", "no");
        MPVLib.detachSurface();
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        switch (event.getKeyCode()) {
            case KeyEvent.KEYCODE_VOLUME_UP:
            case KeyEvent.KEYCODE_VOLUME_DOWN:
            case KeyEvent.KEYCODE_VOLUME_MUTE:
            case KeyEvent.KEYCODE_HOME:
                return super.dispatchKeyEvent(event);
            default:
                break;
        }
        if (event.getAction() == KeyEvent.ACTION_DOWN && event.getRepeatCount() == 0) {
            int code = linuxCode(event);
            Log.i(TAG, "key " + KeyEvent.keyCodeToString(event.getKeyCode()) + " scan "
                    + event.getScanCode() + " sent as " + code);
            if (code > 0) {
                Native.key(code);
            }
        }
        return true;
    }

    /**
     * The Linux key code of a key event: its scan code, or for a key with
     * none (a virtual or Bluetooth key), the code of its Android key code.
     */
    private static int linuxCode(KeyEvent event) {
        int scan = event.getScanCode();
        if (scan > 0) {
            return scan;
        }
        int key = event.getKeyCode();
        if (key >= KeyEvent.KEYCODE_1 && key <= KeyEvent.KEYCODE_9) {
            return 2 + key - KeyEvent.KEYCODE_1; // KEY_1 is 2
        }
        switch (key) {
            case KeyEvent.KEYCODE_0: return 11;
            case KeyEvent.KEYCODE_DPAD_UP: return 103;
            case KeyEvent.KEYCODE_DPAD_DOWN: return 108;
            case KeyEvent.KEYCODE_DPAD_LEFT: return 105;
            case KeyEvent.KEYCODE_DPAD_RIGHT: return 106;
            case KeyEvent.KEYCODE_DPAD_CENTER: return 352; // KEY_OK
            case KeyEvent.KEYCODE_ENTER: return 28;
            case KeyEvent.KEYCODE_BACK: return 158;
            case KeyEvent.KEYCODE_MENU: return 139;
            case KeyEvent.KEYCODE_GUIDE: return 362;
            case KeyEvent.KEYCODE_INFO: return 358;
            case KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE: return 164;
            case KeyEvent.KEYCODE_CHANNEL_UP: return 402;
            case KeyEvent.KEYCODE_CHANNEL_DOWN: return 403;
            default: return 0;
        }
    }

    @Override
    protected void onStop() {
        super.onStop();
        // Leaving the app stops the TV: no sound from a hidden screen.
        stopping = true;
        Native.stop();
        if (tv != null) {
            try {
                tv.join(5000);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }
        MPVLib.destroy();
        finishAndRemoveTask();
        // The Rust side's worker threads end with the process.
        android.os.Process.killProcess(android.os.Process.myPid());
    }
}
