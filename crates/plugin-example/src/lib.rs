//! A complete Snowbeat decoder plug-in, to copy for a real one (the C interface is in player-decode's `plugin.rs`).
//! It plays `.sinetone` files: a text file `440 2.5` is a 440 Hz tone, 2.5 seconds long, mono at 48 kHz.
//! Build it with `cargo build --release -p snowbeat-plugin-example` (for the phone: `--target aarch64-linux-android`)
//! and add the `.so`/`.dll` in Settings › Plug-ins.

use std::ffi::{CStr, c_char, c_void};

const RATE: u32 = 48_000;

struct Tone {
    hz: f32,
    frames: u64,
    pos: u64,
}

#[unsafe(no_mangle)]
pub extern "C" fn snowbeat_plugin_info() -> *const c_char {
    c"Sine tones (example)\tsinetone".as_ptr()
}

/// # Safety
/// `path` is a NUL-terminated string and the out pointers are valid, as Snowbeat passes them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snowbeat_open(path: *const c_char, rate: *mut u32, channels: *mut u32, frames: *mut u64) -> *mut c_void {
    let Ok(path) = unsafe { CStr::from_ptr(path) }.to_str() else { return std::ptr::null_mut() };
    let Ok(text) = std::fs::read_to_string(path) else { return std::ptr::null_mut() };
    let mut w = text.split_whitespace().map(|v| v.parse::<f32>());
    let (Some(Ok(hz)), Some(Ok(secs))) = (w.next(), w.next()) else { return std::ptr::null_mut() };
    if !(1.0..=20_000.0).contains(&hz) || !(0.0..=3600.0).contains(&secs) {
        return std::ptr::null_mut();
    }
    let n = (secs * RATE as f32) as u64;
    unsafe {
        *rate = RATE;
        *channels = 1;
        *frames = n;
    }
    Box::into_raw(Box::new(Tone { hz, frames: n, pos: 0 })).cast()
}

/// # Safety
/// `h` came from `snowbeat_open` and `out` holds `frames` floats.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snowbeat_read(h: *mut c_void, out: *mut f32, frames: usize) -> isize {
    let t = unsafe { &mut *h.cast::<Tone>() };
    let n = (frames as u64).min(t.frames - t.pos) as usize;
    let out = unsafe { std::slice::from_raw_parts_mut(out, n) };
    for (i, s) in out.iter_mut().enumerate() {
        *s = 0.25 * (std::f32::consts::TAU * t.hz * (t.pos + i as u64) as f32 / RATE as f32).sin();
    }
    t.pos += n as u64;
    n as isize
}

/// # Safety
/// `h` came from `snowbeat_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snowbeat_seek(h: *mut c_void, frame: u64) -> i32 {
    let t = unsafe { &mut *h.cast::<Tone>() };
    t.pos = frame.min(t.frames);
    0
}

/// # Safety
/// `h` came from `snowbeat_open` and isn't used after this.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snowbeat_close(h: *mut c_void) {
    drop(unsafe { Box::from_raw(h.cast::<Tone>()) });
}
