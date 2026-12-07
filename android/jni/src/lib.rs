//! JNI entry points for `tv.subcult.surfcult.Native`.
//!
//! The functions take and return plain integers, so no JNI calls are needed.
//! Settings come from the environment the app sets with `Os.setenv` before
//! it calls [`run`]: `SURFCULT_FILES_DIR`, the app's private files
//! directory, and the variables `surfcult run` reads on the Pi.
//!
//! Everything surfcult writes to stderr goes to logcat, tag `surfcult`.

use std::ffi::{CString, c_char, c_int, c_void};
use std::io::{BufRead, BufReader};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once, PoisonError, mpsc};

/// Where [`key`] sends codes while [`run`] runs.
static KEYS: Mutex<Option<mpsc::Sender<u16>>> = Mutex::new(None);
/// Set by [`stop`]; the run loop checks it every step.
static STOP: AtomicBool = AtomicBool::new(false);
static LOGCAT: Once = Once::new();

const FILES_ENV: &str = "SURFCULT_FILES_DIR";
const ANDROID_LOG_INFO: c_int = 4;

#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

unsafe extern "C" {
    fn dup2(old: c_int, new: c_int) -> c_int;
}

/// `int Native.run()`: runs the TV until [`stop`] or a quit key. Blocks; the
/// app calls it on its own thread. Returns 0 after a normal stop, 1 after an
/// error (logged), 2 without `SURFCULT_FILES_DIR` and 3 after a panic.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tv_subcult_surfcult_Native_run(_env: *mut c_void, _class: *mut c_void) -> c_int {
    LOGCAT.call_once(stderr_to_logcat);
    let Some(dir) = std::env::var_os(FILES_ENV) else {
        eprintln!("surfcult: {FILES_ENV} is not set");
        return 2;
    };
    let (send, codes) = mpsc::channel();
    *KEYS.lock().unwrap_or_else(PoisonError::into_inner) = Some(send);
    STOP.store(false, Ordering::Relaxed);
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        surfcult::run::app::run_android(Path::new(&dir), codes, &STOP)
    }));
    *KEYS.lock().unwrap_or_else(PoisonError::into_inner) = None;
    match result {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            eprintln!("surfcult run: {e}");
            1
        }
        Err(_) => 3,
    }
}

/// `void Native.key(int code)`: a key press, as a Linux key code.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tv_subcult_surfcult_Native_key(
    _env: *mut c_void,
    _class: *mut c_void,
    code: c_int,
) {
    let Ok(code) = u16::try_from(code) else {
        return;
    };
    if let Some(keys) = KEYS.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
        let _ = keys.send(code);
    }
}

/// `void Native.stop()`: asks [`run`] to stop after its current step.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tv_subcult_surfcult_Native_stop(_env: *mut c_void, _class: *mut c_void) {
    STOP.store(true, Ordering::Relaxed);
}

/// Points stderr at a socket whose lines a thread writes to logcat. Android
/// sends an app's stderr nowhere.
fn stderr_to_logcat() {
    let Ok((write, read)) = UnixStream::pair() else {
        return;
    };
    // SAFETY: both descriptors are open; dup2 replaces fd 2 atomically.
    if unsafe { dup2(write.as_raw_fd(), 2) } < 0 {
        return;
    }
    drop(OwnedFd::from(write));
    let tag = c"surfcult";
    let _ = std::thread::Builder::new()
        .name("surfcult-logcat".into())
        .spawn(move || {
            for line in BufReader::new(read).lines() {
                let Ok(line) = line else { return };
                let Ok(text) = CString::new(line.replace('\0', " ")) else {
                    continue;
                };
                // SAFETY: both strings are NUL-terminated and outlive the call.
                unsafe { __android_log_write(ANDROID_LOG_INFO, tag.as_ptr(), text.as_ptr()) };
            }
        });
}
