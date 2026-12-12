//! Unix GUI-thread stack capture for the stall watchdog.
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;
const MAX_FRAMES: usize = 64;
pub(super) type Thread = libc::pthread_t;
unsafe extern "C" {
    // <execinfo.h> (glibc, libSystem); async-signal-safe once warmed up.
    fn backtrace(buffer: *mut *mut c_void, size: i32) -> i32;
}

// Filled by the signal handler on the GUI thread, read by the watchdog. A
// signal handler can only reach process-wide state.
static mut FRAMES: [*mut c_void; MAX_FRAMES] = [std::ptr::null_mut(); MAX_FRAMES];
static FRAME_COUNT: AtomicI32 = AtomicI32::new(0);
static CAPTURED: AtomicBool = AtomicBool::new(false);

extern "C" fn capture_stack(_signal: i32) {
    // SAFETY: only this handler writes FRAMES, and the watchdog reads it
    // only after CAPTURED is set.
    let count = unsafe { backtrace(std::ptr::addr_of_mut!(FRAMES).cast(), MAX_FRAMES as i32) };
    FRAME_COUNT.store(count, Ordering::SeqCst);
    CAPTURED.store(true, Ordering::SeqCst);
}

#[cfg(target_os = "linux")]
fn stack_signal() -> i32 {
    libc::SIGRTMIN() + 7
}

/// macOS has no real-time signals; nothing else here uses SIGUSR2.
#[cfg(not(target_os = "linux"))]
fn stack_signal() -> i32 {
    libc::SIGUSR2
}

pub(super) fn install() -> Thread {
    // Warm backtrace() so its first call (which loads libgcc) never
    // happens inside the signal handler.
    let mut warm = [std::ptr::null_mut(); 4];
    unsafe { backtrace(warm.as_mut_ptr(), warm.len() as i32) };
    // SAFETY: installs a handler that only calls backtrace and stores atomics.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = capture_stack as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = libc::SA_RESTART;
        if libc::sigaction(stack_signal(), &action, std::ptr::null_mut()) != 0 {
            eprintln!(
                "StallMonitor: cannot install the stack handler: {}",
                std::io::Error::last_os_error()
            );
        }
    }
    unsafe { libc::pthread_self() }
}
pub(super) fn capture_gui_stack(gui_thread: &Thread) -> Vec<usize> {
    CAPTURED.store(false, Ordering::SeqCst);
    // SAFETY: the GUI thread lives as long as the monitor.
    if unsafe { libc::pthread_kill(*gui_thread, stack_signal()) } != 0 {
        return Vec::new();
    }
    for _ in 0..20 {
        if CAPTURED.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    if !CAPTURED.load(Ordering::SeqCst) {
        return Vec::new();
    }
    let count = FRAME_COUNT
        .load(Ordering::SeqCst)
        .clamp(0, MAX_FRAMES as i32) as usize;
    // SAFETY: the handler finished writing before setting CAPTURED.
    let frames = unsafe { *std::ptr::addr_of!(FRAMES) };
    frames[..count]
        .iter()
        .map(|frame| *frame as usize)
        .collect()
}
