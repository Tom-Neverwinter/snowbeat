//! PSF / MiniPSF (PlayStation sound rips): the game's own sound driver runs on our PlayStation emulator
//! ([`cpu`], [`bios`], [`spu`]). Loading follows the PSF spec: zlib PS-X EXE, `_lib`/`_libN` chaining,
//! `length`/`fade`/`volume`/`_refresh` tags.

mod bios;
mod cpu;
mod gauss;
mod spu;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::codecs::{FormatDecoder, OpenedCustom};
use crate::decode::Tags;
use cpu::Psx;

const RATE: u32 = 44_100;
pub const EXTENSIONS: [&str; 2] = ["psf", "minipsf"];
/// Untagged rips play this long, then fade.
const DEFAULT_LEN_MS: u64 = 180_000;
const DEFAULT_FADE_MS: u64 = 10_000;

pub fn is_psf1(head: &[u8]) -> bool {
    head.len() >= 4 && &head[..4] == b"PSF\x01"
}

struct File {
    program: Vec<u8>,
    tags: HashMap<String, String>,
}

/// Reads one PSF1 file: the inflated program and its tags (names lower-cased; repeated lines joined).
fn read(path: &Path, want_program: bool) -> Result<File, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let bad = || format!("{}: not a PSF1 file", path.display());
    if !is_psf1(&bytes) || bytes.len() < 16 {
        return Err(bad());
    }
    let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap()) as usize;
    let (reserved, n) = (u32_at(4), u32_at(8));
    let start = 16usize.checked_add(reserved).ok_or_else(bad)?;
    let end = start.checked_add(n).filter(|&e| e <= bytes.len()).ok_or_else(bad)?;
    let program = if want_program && n > 0 {
        miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&bytes[start..end], 0x20_0800)
            .map_err(|e| format!("{}: bad PSF program ({e:?})", path.display()))?
    } else {
        Vec::new()
    };
    let mut tags: HashMap<String, String> = HashMap::new();
    if bytes.len() >= end + 5 && &bytes[end..end + 5] == b"[TAG]" {
        let text = String::from_utf8_lossy(&bytes[end + 5..]);
        for line in text.split('\n') {
            if let Some((k, v)) = line.split_once('=') {
                let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
                match tags.get_mut(&k) {
                    Some(old) => {
                        old.push('\n');
                        old.push_str(v);
                    }
                    None => {
                        tags.insert(k, v.to_string());
                    }
                }
            }
        }
    }
    Ok(File { program, tags })
}

/// "seconds.decimal", "m:s.d" or "h:m:s.d" (comma as a decimal point too) in milliseconds.
fn parse_time(s: &str) -> Option<u64> {
    let mut ms = 0f64;
    for part in s.trim().replace(',', ".").split(':') {
        ms = ms * 60.0 + part.trim().parse::<f64>().ok()?;
    }
    (ms >= 0.0).then_some((ms * 1000.0) as u64)
}

/// Loads `path` and its libraries into the machine's RAM; returns the PC and SP to start at.
fn load(psx: &mut Psx, path: &Path, depth: u32, refresh: &mut Option<u32>) -> Result<(u32, u32), String> {
    if depth > 10 {
        return Err(format!("{}: _lib chain too deep", path.display()));
    }
    let f = read(path, true)?;
    if refresh.is_none() {
        *refresh = f.tags.get("_refresh").and_then(|r| r.parse().ok());
    }
    let p = &f.program;
    if p.len() < 0x800 || &p[..8] != b"PS-X EXE" {
        return Err(format!("{}: no PS-X EXE inside", path.display()));
    }
    let word = |o: usize| u32::from_le_bytes(p[o..o + 4].try_into().unwrap());
    let mut regs = (word(0x10), word(0x30));
    if depth == 0 && refresh.is_none() {
        let region = String::from_utf8_lossy(&p[0x4C..0x80.min(p.len())]).to_string();
        if region.contains("Europe") {
            *refresh = Some(50);
        }
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    // beside the file or below it; never `//computer/share`, where Windows would sign in to a stranger's computer
    let lib = |name: &str| dir.join(name.replace('\\', "/").trim_start_matches('/'));
    if let Some(name) = f.tags.get("_lib") {
        regs = load(psx, &lib(name), depth + 1, refresh)?;
    }
    let (text, size) = (word(0x18), word(0x1C) as usize);
    let body = &p[0x800..(0x800 + size).min(p.len())];
    let at = (text & 0x1F_FFFF) as usize;
    let n = body.len().min(psx.ram.len().saturating_sub(at));
    psx.ram[at..at + n].copy_from_slice(&body[..n]);
    for i in 2.. {
        let Some(name) = f.tags.get(&format!("_lib{i}")) else { break };
        load(psx, &lib(name), depth + 1, refresh)?;
    }
    Ok(regs)
}

/// A machine with the rip loaded, about to run its first instruction.
fn boot(path: &Path) -> Result<Box<Psx>, String> {
    let mut refresh = None;
    let mut psx = Box::new(Psx::new(false));
    let (pc, sp) = load(&mut psx, path, 0, &mut refresh)?;
    if refresh == Some(50) {
        let ram = std::mem::take(&mut psx.ram);
        psx = Box::new(Psx::new(true));
        psx.ram = ram;
        psx.install_stubs();
    }
    let sp = if sp == 0 { 0x801F_FFF0 } else { sp };
    psx.r[29] = sp;
    psx.r[30] = sp;
    psx.set_pc(pc);
    Ok(psx)
}

pub fn open(path: &Path) -> Result<OpenedCustom, String> {
    let f = read(path, false)?;
    let t = |k: &str| f.tags.get(k).cloned().unwrap_or_default();
    let len = f.tags.get("length").and_then(|s| parse_time(s)).unwrap_or(DEFAULT_LEN_MS);
    let fade = f.tags.get("fade").and_then(|s| parse_time(s)).unwrap_or(if f.tags.contains_key("length") { 0 } else { DEFAULT_FADE_MS });
    let vol = f.tags.get("volume").and_then(|v| v.trim().parse::<f32>().ok()).unwrap_or(1.0);
    let ms = |m: u64| m * RATE as u64 / 1000;
    let tags = Tags {
        title: t("title"),
        artist: t("artist"),
        album: t("game"),
        genre: t("genre"),
        year: t("year").trim().get(..4).and_then(|y| y.parse().ok()).unwrap_or(0),
        track: t("track").trim().parse().unwrap_or(0),
        ..Tags::default()
    };
    let (fade_at, end) = (ms(len), ms(len + fade));
    let dec = PsfDecoder { path: path.to_path_buf(), psx: None, start: None, pos: 0, fade_at, end, vol };
    Ok(OpenedCustom { dec: Box::new(dec), rate: RATE, frames: Some(end), tags })
}

struct PsfDecoder {
    path: PathBuf,
    /// Booted on the first block, so scanning the library doesn't run the emulator.
    psx: Option<Box<Psx>>,
    /// The machine as it booted, for seeking backwards.
    start: Option<Box<Psx>>,
    pos: u64,
    fade_at: u64,
    end: u64,
    vol: f32,
}

impl PsfDecoder {
    fn machine(&mut self) -> Option<&mut Psx> {
        if self.psx.is_none() {
            match boot(&self.path) {
                Ok(p) => {
                    self.start = Some(p.clone());
                    self.psx = Some(p);
                }
                Err(e) => {
                    crate::log(&e);
                    self.end = 0;
                    return None;
                }
            }
        }
        self.psx.as_deref_mut()
    }
}

impl FormatDecoder for PsfDecoder {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        if self.pos >= self.end {
            return None;
        }
        let n = 2048.min(self.end - self.pos);
        let (pos, fade_at, end, vol) = (self.pos, self.fade_at, self.end, self.vol);
        let psx = self.machine()?;
        let mut out = Vec::with_capacity(n as usize * 2);
        for i in 0..n {
            let (l, r) = psx.sample();
            let p = pos + i;
            let g = if p < fade_at { vol } else { vol * (end - p) as f32 / (end - fade_at).max(1) as f32 };
            out.push(l as f32 / 32768.0 * g);
            out.push(r as f32 / 32768.0 * g);
        }
        self.pos += n;
        Some(out)
    }

    /// shortcut: seeking runs the emulator from the start (or from here) to the target, about 10x real
    /// time on a phone; save states every few seconds if that is too slow.
    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let target = (ms * RATE as u64 / 1000).min(self.end);
        if self.machine().is_none() {
            return Err(format!("{}: can't start", self.path.display()));
        }
        if target < self.pos {
            self.psx = self.start.clone();
            self.pos = 0;
        }
        let psx = self.psx.as_deref_mut().unwrap();
        while self.pos < target {
            psx.sample();
            self.pos += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_parse() {
        assert_eq!(parse_time("1:02.5"), Some(62_500));
        assert_eq!(parse_time("10"), Some(10_000));
        assert_eq!(parse_time("1:00:00,25"), Some(3_600_250));
        assert_eq!(parse_time("x"), None);
    }

    /// Every rip in testfiles/psf (or $PSF_DIR, e.g. on a phone) boots and makes sound in its first 20 seconds.
    #[test]
    #[ignore = "needs testfiles/psf"]
    fn test_files_make_sound() {
        let dir = std::env::var("PSF_DIR").map(PathBuf::from).unwrap_or_else(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testfiles/psf"));
        let mut files = vec![];
        let mut stack = vec![dir];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| EXTENSIONS.contains(&x.to_ascii_lowercase().to_str().unwrap())) {
                    files.push(p);
                }
            }
        }
        files.sort();
        let only = std::env::var("PSF_ONLY").ok();
        let mut silent = vec![];
        for p in files.iter().filter(|p| only.as_ref().is_none_or(|o| p.to_string_lossy().contains(o.as_str()))) {
            let mut o = open(p).unwrap();
            let t = std::time::Instant::now();
            let mut peak = 0f32;
            for _ in 0..(20 * RATE / 2048) {
                let Some(b) = o.dec.next_stereo() else { break };
                peak = b.iter().fold(peak, |m, x| m.max(x.abs()));
            }
            eprintln!("{:>6.2} peak  {:>5.1}s  {}", peak, t.elapsed().as_secs_f32(), p.display());
            if peak < 0.01 {
                silent.push(p.clone());
            }
        }
        assert!(silent.is_empty(), "silent: {silent:#?}");
    }
}
