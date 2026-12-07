package tv.subcult.surfcult;

/** The Rust side, libsurfcult_android.so (android/jni). */
final class Native {
    static {
        System.loadLibrary("surfcult_android");
    }

    private Native() {}

    /**
     * Runs the TV until {@link #stop} or a quit key. Blocks. Returns 0 after
     * a normal stop, 1 after an error, 2 without SURFCULT_FILES_DIR, 3 after
     * a panic. Details are in logcat, tag "surfcult".
     */
    static native int run();

    /** A key press, as a Linux key code. */
    static native void key(int code);

    /** Asks {@link #run} to return. */
    static native void stop();
}
