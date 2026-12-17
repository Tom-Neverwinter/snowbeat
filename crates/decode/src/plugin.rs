//! Decoder plug-ins: native libraries (`.so` / `.dll` / `.dylib`) in the app's own `plugins` folder that play more
//! formats. A plug-in runs inside Snowbeat with all of its rights, so only ones the user added by hand are loaded,
//! and only from the app's private folder.
//!
//! A plug-in exports five C functions (see `crates/plugin-example` for a complete one):
//!
//! ```c
//! // "Name\text,ext": its name, a tab, then the file extensions it plays (lower case, no dots)
//! const char *snowbeat_plugin_info(void);
//! // opens a file (UTF-8 path); fills in its sample rate, channel count and length in frames (0 = not known);
//! // NULL if it can't play it
//! void *snowbeat_open(const char *path, uint32_t *rate, uint32_t *channels, uint64_t *frames);
//! // up to `frames` frames of interleaved float samples; how many it wrote, 0 at the end, < 0 on an error
//! intptr_t snowbeat_read(void *handle, float *out, uintptr_t frames);
//! // to this frame; 0 if it did
//! int32_t snowbeat_seek(void *handle, uint64_t frame);
//! void snowbeat_close(void *handle);
//! ```

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::codecs::{FormatDecoder, OpenedCustom};

type InfoFn = unsafe extern "C" fn() -> *const c_char;
type OpenFn = unsafe extern "C" fn(*const c_char, *mut u32, *mut u32, *mut u64) -> *mut c_void;
type ReadFn = unsafe extern "C" fn(*mut c_void, *mut f32, usize) -> isize;
type SeekFn = unsafe extern "C" fn(*mut c_void, u64) -> i32;
type CloseFn = unsafe extern "C" fn(*mut c_void);

/// A loaded plug-in.
pub struct Plugin {
    pub name: String,
    pub extensions: Vec<String>,
    pub file: PathBuf,
    open: OpenFn,
    read: ReadFn,
    seek: SeekFn,
    close: CloseFn,
}

static PLUGINS: RwLock<Vec<Arc<Plugin>>> = RwLock::new(Vec::new());

#[cfg(unix)]
mod sys {
    use std::ffi::{c_char, c_int, c_void};
    unsafe extern "C" {
        fn dlopen(file: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
        fn dlerror() -> *const c_char;
    }
    const RTLD_NOW: c_int = 2;
    pub unsafe fn open(path: &std::path::Path) -> Result<*mut c_void, String> {
        use std::os::unix::ffi::OsStrExt;
        let p = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let h = unsafe { dlopen(p.as_ptr(), RTLD_NOW) };
        if h.is_null() {
            let e = unsafe { dlerror() };
            return Err(if e.is_null() { "can't load it".into() } else { unsafe { std::ffi::CStr::from_ptr(e) }.to_string_lossy().into_owned() });
        }
        Ok(h)
    }
    pub unsafe fn sym(h: *mut c_void, name: &std::ffi::CStr) -> *mut c_void {
        unsafe { dlsym(h, name.as_ptr()) }
    }
}

#[cfg(windows)]
mod sys {
    use std::ffi::{c_char, c_void};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
        fn GetLastError() -> u32;
    }
    pub unsafe fn open(path: &std::path::Path) -> Result<*mut c_void, String> {
        use std::os::windows::ffi::OsStrExt;
        let w: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let h = unsafe { LoadLibraryW(w.as_ptr()) };
        if h.is_null() { Err(format!("can't load it (Windows error {})", unsafe { GetLastError() })) } else { Ok(h) }
    }
    pub unsafe fn sym(h: *mut c_void, name: &std::ffi::CStr) -> *mut c_void {
        unsafe { GetProcAddress(h, name.as_ptr()) }
    }
}

fn is_library(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "so" | "dll" | "dylib"))
}

/// Loads one plug-in (once: a file already loaded is skipped). Its name and extensions, or why not.
pub fn load(file: &Path) -> Result<(String, Vec<String>), String> {
    if let Some(p) = PLUGINS.read().unwrap().iter().find(|p| p.file == file) {
        return Ok((p.name.clone(), p.extensions.clone()));
    }
    // shortcut: a library stays loaded until the app closes (removing it takes effect next start)
    let h = unsafe { sys::open(file) }?;
    let sym = |n: &CStr| {
        let f = unsafe { sys::sym(h, n) };
        if f.is_null() { Err(format!("it isn't a Snowbeat plug-in (no {})", n.to_string_lossy())) } else { Ok(f) }
    };
    let info: InfoFn = unsafe { std::mem::transmute(sym(c"snowbeat_plugin_info")?) };
    let p = Plugin {
        open: unsafe { std::mem::transmute::<*mut c_void, OpenFn>(sym(c"snowbeat_open")?) },
        read: unsafe { std::mem::transmute::<*mut c_void, ReadFn>(sym(c"snowbeat_read")?) },
        seek: unsafe { std::mem::transmute::<*mut c_void, SeekFn>(sym(c"snowbeat_seek")?) },
        close: unsafe { std::mem::transmute::<*mut c_void, CloseFn>(sym(c"snowbeat_close")?) },
        name: String::new(),
        extensions: Vec::new(),
        file: file.to_path_buf(),
    };
    let text = unsafe { info() };
    if text.is_null() {
        return Err("it didn't say what it plays".into());
    }
    let text = unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned();
    let (name, exts) = text.split_once('\t').unwrap_or((&text, ""));
    let extensions: Vec<String> = exts.split(',').map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase()).filter(|e| !e.is_empty()).collect();
    if extensions.is_empty() {
        return Err("it didn't say what it plays".into());
    }
    let p = Plugin { name: name.trim().to_string(), extensions: extensions.clone(), ..p };
    let name = p.name.clone();
    PLUGINS.write().unwrap().push(Arc::new(p));
    Ok((name, extensions))
}

/// Loads every library in `dir`: per file, its name and extensions or why it didn't load.
pub fn load_dir(dir: &Path) -> Vec<(PathBuf, Result<(String, Vec<String>), String>)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| is_library(p)).collect();
    files.sort();
    files.into_iter().map(|f| (f.clone(), load(&f))).collect()
}

/// The loaded plug-ins: name, extensions, file.
pub fn loaded() -> Vec<(String, Vec<String>, PathBuf)> {
    PLUGINS.read().unwrap().iter().map(|p| (p.name.clone(), p.extensions.clone(), p.file.clone())).collect()
}

/// A plug-in plays files with this (lower-case) extension.
pub fn claims(ext: &str) -> bool {
    PLUGINS.read().unwrap().iter().any(|p| p.extensions.iter().any(|e| e == ext))
}

/// Opens `path` with the first plug-in that claims its extension and can play it.
pub fn try_open(path: &Path) -> Option<Result<OpenedCustom, String>> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mine: Vec<Arc<Plugin>> = PLUGINS.read().unwrap().iter().filter(|p| p.extensions.contains(&ext)).cloned().collect();
    if mine.is_empty() {
        return None;
    }
    let c = CString::new(path.to_string_lossy().as_bytes()).ok()?;
    for p in mine {
        let (mut rate, mut channels, mut frames) = (0u32, 0u32, 0u64);
        let h = unsafe { (p.open)(c.as_ptr(), &mut rate, &mut channels, &mut frames) };
        if h.is_null() {
            continue;
        }
        if rate == 0 || !(1..=8).contains(&channels) {
            unsafe { (p.close)(h) };
            return Some(Err(format!("{}: {} gave a bad format ({rate} Hz, {channels} channels)", path.display(), p.name)));
        }
        let dec = PluginDecoder { plugin: p, handle: h, rate, channels: channels as u16, buf: vec![0.0; 4096 * channels as usize] };
        return Some(Ok(OpenedCustom { dec: Box::new(dec), rate, frames: (frames > 0).then_some(frames), tags: Default::default() }));
    }
    None
}

struct PluginDecoder {
    plugin: Arc<Plugin>,
    handle: *mut c_void,
    rate: u32,
    channels: u16,
    buf: Vec<f32>,
}

// the handle is only used from the one thread that owns the decoder at a time
unsafe impl Send for PluginDecoder {}

impl PluginDecoder {
    fn read(&mut self) -> Option<&[f32]> {
        let ch = self.channels as usize;
        let n = unsafe { (self.plugin.read)(self.handle, self.buf.as_mut_ptr(), self.buf.len() / ch) };
        (n > 0).then(|| &self.buf[..(n as usize).min(self.buf.len() / ch) * ch])
    }
}

impl FormatDecoder for PluginDecoder {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        let ch = self.channels as usize;
        let s = self.read()?;
        Some(match ch {
            1 => s.iter().flat_map(|&x| [x, x]).collect(),
            2 => s.to_vec(),
            _ => crate::decode::downmix_to_stereo(s, ch),
        })
    }

    fn next_native(&mut self) -> Option<Vec<f32>> {
        if self.channels <= 2 {
            return self.next_stereo();
        }
        self.read().map(|s| s.to_vec())
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let frame = ms * self.rate as u64 / 1000;
        if unsafe { (self.plugin.seek)(self.handle, frame) } == 0 { Ok(()) } else { Err(format!("{} can't seek", self.plugin.name)) }
    }

    fn channels(&self) -> u16 {
        self.channels
    }
}

impl Drop for PluginDecoder {
    fn drop(&mut self) {
        unsafe { (self.plugin.close)(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds the example plug-in (its own target folder: this `cargo test` holds the usual one) and its library path.
    fn example_plugin() -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let target = root.join("target/plugin-test");
        let ok = std::process::Command::new(env!("CARGO"))
            .args(["build", "-q", "-p", "snowbeat-plugin-example", "--target-dir"])
            .arg(&target)
            .current_dir(&root)
            .status()
            .unwrap()
            .success();
        assert!(ok, "the example plug-in didn't build");
        let name = if cfg!(windows) { "snowbeat_plugin_example.dll" } else if cfg!(target_os = "macos") { "libsnowbeat_plugin_example.dylib" } else { "libsnowbeat_plugin_example.so" };
        target.join("debug").join(name)
    }

    #[test]
    fn a_plugin_plays_its_files() {
        let lib = example_plugin();
        let dir = std::env::temp_dir().join(format!("snowbeat-plugin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // not a plug-in: refused with a reason, nothing loaded
        std::fs::write(dir.join("junk.dll"), b"not a library").unwrap();
        assert!(load(&dir.join("junk.dll")).is_err());

        let (name, exts) = load(&lib).unwrap();
        assert_eq!((name.as_str(), exts), ("Sine tones (example)", vec!["sinetone".to_string()]));
        assert!(claims("sinetone") && !claims("mp3"));
        assert_eq!(load(&lib).unwrap().0, name, "loading it again is harmless");
        assert_eq!(loaded().len(), 1);

        let song = dir.join("a.sinetone");
        std::fs::write(&song, "1000 2").unwrap();
        let mut d = crate::decode::Decoder::open(&song).unwrap();
        assert_eq!((d.rate, d.frames), (48_000, Some(96_000)));
        let mut all = Vec::new();
        while let Some(b) = d.next() {
            all.extend(b);
        }
        assert_eq!(all.len(), 96_000 * 2, "mono comes out as stereo, every frame");
        // 1 kHz: 2000 sign changes a second per channel
        let left: Vec<f32> = all.iter().step_by(2).copied().collect();
        let crossings = left.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
        assert!(crossings.abs_diff(4000) < 10, "{crossings}");
        d.seek(1500).unwrap();
        let rest: usize = std::iter::from_fn(|| d.next()).map(|b| b.len()).sum();
        assert_eq!(rest, 24_000 * 2, "seeking to 1.5 s leaves 0.5 s");

        // a file the plug-in can't read falls through to the usual decoders (which can't either)
        std::fs::write(dir.join("bad.sinetone"), "nonsense").unwrap();
        assert!(crate::decode::Decoder::open(&dir.join("bad.sinetone")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
