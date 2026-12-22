//! VGM / VGZ (logged sound-chip writes): our own chip emulators replay the log at 44.1 kHz. Chips so far: SN76489
//! (Master System, Game Gear, the Mega Drive's PSG); writes to chips not emulated yet are skipped (and logged once).

mod sn76489;

use std::path::{Path, PathBuf};

use crate::codecs::{FormatDecoder, OpenedCustom};
use crate::decode::Tags;
use sn76489::Psg;

const RATE: u32 = 44_100;
const FADE_MS: u64 = 8_000;

/// The file's bytes, gunzipped if it's a VGZ.
fn load(path: &Path) -> Result<Vec<u8>, String> {
    let f = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let f = if f.starts_with(&[0x1F, 0x8B]) { gunzip(&f).ok_or_else(|| format!("{}: bad gzip data", path.display()))? } else { f };
    if !f.starts_with(b"Vgm ") || f.len() < 0x40 {
        return Err(format!("{}: not a VGM file", path.display()));
    }
    Ok(f)
}

/// gzip (RFC 1952) around raw deflate.
fn gunzip(f: &[u8]) -> Option<Vec<u8>> {
    if f.len() < 18 || f[2] != 8 {
        return None;
    }
    let flags = f[3];
    let mut p = 10;
    if flags & 4 != 0 {
        p += 2 + u16::from_le_bytes([*f.get(p)?, *f.get(p + 1)?]) as usize;
    }
    for bit in [8, 16] {
        if flags & bit != 0 {
            p += f.get(p..)?.iter().position(|&c| c == 0)? + 1;
        }
    }
    if flags & 2 != 0 {
        p += 2;
    }
    miniz_oxide::inflate::decompress_to_vec_with_limit(f.get(p..f.len().checked_sub(8)?)?, 64 << 20).ok()
}

fn u32_at(f: &[u8], o: usize) -> u32 {
    f.get(o..o + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
}

/// GD3 tags: track, game, system, author, date (English, else Japanese).
fn gd3(f: &[u8]) -> Tags {
    let mut t = Tags::default();
    let off = u32_at(f, 0x14) as usize;
    if off == 0 {
        return t;
    }
    let at = 0x14 + off;
    if f.get(at..at + 4) != Some(b"Gd3 ") {
        return t;
    }
    let len = u32_at(f, at + 8) as usize;
    let body = &f[(at + 12).min(f.len())..(at + 12 + len).min(f.len())];
    let words: Vec<u16> = body.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    let s: Vec<String> = words.split(|&w| w == 0).map(String::from_utf16_lossy).collect();
    let pick = |en: usize| s.get(en).filter(|x| !x.trim().is_empty()).or(s.get(en + 1)).map(|x| x.trim().to_string()).unwrap_or_default();
    t.title = pick(0);
    t.album = pick(2);
    t.artist = pick(6);
    t.year = s.get(8).and_then(|d| d.trim().get(..4)).and_then(|y| y.parse().ok()).unwrap_or(0);
    t
}

#[derive(Clone)]
struct Player {
    data: std::sync::Arc<Vec<u8>>,
    pos: usize,
    loop_at: Option<usize>,
    /// There was a wait since the loop point.
    waited: bool,
    wait: u64,
    psg: Option<Psg>,
    psg_step: f64,
    psg_frac: f64,
    dc: [(f32, f32); 2],
    ended: bool,
    warned: Vec<u8>,
}

impl Player {
    fn new(f: std::sync::Arc<Vec<u8>>) -> Self {
        let version = u32_at(&f, 8);
        let start = if version >= 0x150 && u32_at(&f, 0x34) != 0 { 0x34 + u32_at(&f, 0x34) as usize } else { 0x40 };
        let loop_rel = u32_at(&f, 0x1C) as usize;
        let sn_clock = u32_at(&f, 0x0C) & 0x3FFF_FFFF;
        let psg = (sn_clock != 0).then(|| {
            let (fb, width) = if version >= 0x110 { (u16::from_le_bytes([f[0x28], f[0x29]]), f[0x2A]) } else { (0, 0) };
            Psg::new(fb, width)
        });
        Player {
            loop_at: (loop_rel != 0).then_some(0x1C + loop_rel),
            pos: start,
            wait: 0,
            psg_step: sn_clock as f64 / 16.0 / RATE as f64,
            psg,
            psg_frac: 0.0,
            dc: [(0.0, 0.0); 2],
            ended: false,
            waited: false,
            warned: Vec::new(),
            data: f,
        }
    }

    fn byte(&self, o: usize) -> u8 {
        self.data.get(self.pos + o).copied().unwrap_or(0x66)
    }

    fn skip_chip(&mut self, cmd: u8) {
        if !self.warned.contains(&cmd) {
            self.warned.push(cmd);
            crate::log(&format!("vgm: chip command {cmd:#04x} not emulated yet"));
        }
    }

    /// Runs commands until there's a wait.
    fn commands(&mut self) {
        while self.wait == 0 && !self.ended {
            let cmd = self.byte(0);
            let len = match cmd {
                0x4F => {
                    let v = self.byte(1);
                    if let Some(p) = &mut self.psg {
                        p.stereo = v;
                    }
                    2
                }
                0x50 => {
                    let v = self.byte(1);
                    if let Some(p) = &mut self.psg {
                        p.write(v);
                    }
                    2
                }
                0x61 => {
                    self.wait = u16::from_le_bytes([self.byte(1), self.byte(2)]) as u64;
                    3
                }
                0x62 => {
                    self.wait = 735;
                    1
                }
                0x63 => {
                    self.wait = 882;
                    1
                }
                // a loop point past here (a cut-off file reads as 0x66 forever) would spin without end
                // and so would a loop with no wait in it
                0x66 => match self.loop_at.filter(|&l| l < self.pos && self.waited) {
                    Some(l) => {
                        self.waited = false;
                        self.pos = l;
                        continue;
                    }
                    None => {
                        self.ended = true;
                        0
                    }
                },
                0x67 => {
                    let size = u32_at(&self.data, self.pos + 3) as usize & 0x7FFF_FFFF;
                    7 + size
                }
                0x70..=0x7F => {
                    self.wait = (cmd & 15) as u64 + 1;
                    1
                }
                0x80..=0x8F => {
                    self.skip_chip(0x80);
                    self.wait = (cmd & 15) as u64;
                    1
                }
                0x90 | 0x91 | 0x95 => 5,
                0x92 => 6,
                0x93 => 11,
                0x94 => 2,
                0xE0 => 5,
                0x30..=0x3F => {
                    self.skip_chip(cmd);
                    2
                }
                0x40..=0x4E | 0x51..=0x5F | 0xA0..=0xBF => {
                    self.skip_chip(cmd);
                    3
                }
                0xC0..=0xDF => {
                    self.skip_chip(cmd);
                    4
                }
                0xE1..=0xFF => {
                    self.skip_chip(cmd);
                    5
                }
                _ => 1,
            };
            self.waited |= self.wait > 0;
            self.pos += len;
            if self.pos >= self.data.len() {
                self.ended = true;
            }
        }
    }

    fn sample(&mut self) -> (f32, f32) {
        self.commands();
        self.wait = self.wait.saturating_sub(1);
        let (mut l, mut r) = (0.0, 0.0);
        if let Some(p) = &mut self.psg {
            self.psg_frac += self.psg_step;
            let n = self.psg_frac as u32;
            self.psg_frac -= n as f64;
            for _ in 0..n {
                p.clock();
                let (a, b) = p.output();
                l += a;
                r += b;
            }
            if n > 0 {
                l /= n as f32;
                r /= n as f32;
            }
        }
        let mut out = [l, r];
        for (x, dc) in out.iter_mut().zip(self.dc.iter_mut()) {
            let y = *x - dc.0 + 0.996 * dc.1;
            *dc = (*x, y);
            *x = y;
        }
        (out[0], out[1])
    }
}

pub fn open(path: &Path) -> Result<OpenedCustom, String> {
    let f = load(path)?;
    let tags = gd3(&f);
    let total = u32_at(&f, 0x18) as u64;
    let looped = u32_at(&f, 0x20) as u64;
    // play the loop once more, then fade out over it
    let (fade_at, end) = if looped > 0 { (total + looped, total + looped + FADE_MS * RATE as u64 / 1000) } else { (total, total) };
    let dec = VgmDecoder { path: path.to_path_buf(), player: None, start: None, pos: 0, fade_at, end };
    Ok(OpenedCustom { dec: Box::new(dec), rate: RATE, frames: Some(end), tags })
}

struct VgmDecoder {
    path: PathBuf,
    player: Option<Player>,
    start: Option<Player>,
    pos: u64,
    fade_at: u64,
    end: u64,
}

impl VgmDecoder {
    fn player(&mut self) -> Option<&mut Player> {
        if self.player.is_none() {
            match load(&self.path) {
                Ok(f) => {
                    let p = Player::new(std::sync::Arc::new(f));
                    self.start = Some(p.clone());
                    self.player = Some(p);
                }
                Err(e) => {
                    crate::log(&e);
                    self.end = 0;
                    return None;
                }
            }
        }
        self.player.as_mut()
    }
}

impl FormatDecoder for VgmDecoder {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        if self.pos >= self.end {
            return None;
        }
        let n = 2048.min(self.end - self.pos);
        let (pos, fade_at, end) = (self.pos, self.fade_at, self.end);
        let p = self.player()?;
        let mut out = Vec::with_capacity(n as usize * 2);
        for k in 0..n {
            let (l, r) = p.sample();
            let at = pos + k;
            let g = if at < fade_at { 1.0 } else { (end - at) as f32 / (end - fade_at).max(1) as f32 };
            out.push(l * g);
            out.push(r * g);
        }
        self.pos += n;
        Some(out)
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let target = (ms * RATE as u64 / 1000).min(self.end);
        if self.player().is_none() {
            return Err(format!("{}: can't start", self.path.display()));
        }
        if target < self.pos {
            self.player = self.start.clone();
            self.pos = 0;
        }
        let p = self.player.as_mut().unwrap();
        while self.pos < target {
            p.sample();
            self.pos += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hand-built VGM: the PSG plays 440 Hz on channel 0 for one second, with a GD3 title.
    fn vgm() -> Vec<u8> {
        let mut f = vec![0u8; 0x40];
        f[..4].copy_from_slice(b"Vgm ");
        f[8..12].copy_from_slice(&0x150u32.to_le_bytes());
        f[0x0C..0x10].copy_from_slice(&3_579_545u32.to_le_bytes());
        f[0x18..0x1C].copy_from_slice(&44_100u32.to_le_bytes());
        f[0x34..0x38].copy_from_slice(&0x0Cu32.to_le_bytes());
        // period = 3579545 / (32 * 440) = 254 (0x0FE)
        f.extend_from_slice(&[0x50, 0x8E, 0x50, 0x0F, 0x50, 0x90, 0x61, 0x44, 0xAC, 0x66]);
        let gd3_at = f.len();
        f[0x14..0x18].copy_from_slice(&((gd3_at - 0x14) as u32).to_le_bytes());
        let mut body: Vec<u8> = Vec::new();
        for s in ["Beep", "", "Tests", "", "", "", "Someone", "", "1990/01/01", "", ""] {
            body.extend(s.encode_utf16().chain([0]).flat_map(|w| w.to_le_bytes()));
        }
        f.extend_from_slice(b"Gd3 ");
        f.extend_from_slice(&0x100u32.to_le_bytes());
        f.extend_from_slice(&(body.len() as u32).to_le_bytes());
        f.extend_from_slice(&body);
        f
    }

    #[test]
    fn psg_plays_440_hz_and_tags_read() {
        let f = vgm();
        let t = gd3(&f);
        assert_eq!((t.title.as_str(), t.album.as_str(), t.artist.as_str(), t.year), ("Beep", "Tests", "Someone", 1990));
        let mut p = Player::new(std::sync::Arc::new(f));
        let out: Vec<f32> = (0..RATE).map(|_| p.sample().0).collect();
        let crossings = out[4410..].windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
        assert!((760..=830).contains(&crossings), "{crossings}");
        assert!(out.iter().fold(0f32, |m, x| m.max(x.abs())) > 0.1);
    }

    #[test]
    fn a_cut_off_file_with_its_loop_point_gone_ends() {
        // the loop point lies past the cut, so every read there is "end of data": it must end, not spin
        let mut f = vgm()[..0x46].to_vec();
        f[0x1C..0x20].copy_from_slice(&0x1000u32.to_le_bytes());
        let mut p = Player::new(std::sync::Arc::new(f));
        for _ in 0..10 {
            p.sample();
        }
        assert!(p.ended);
    }

    #[test]
    fn a_loop_with_no_wait_in_it_ends() {
        // one sample, then a loop over a single chip write
        let mut f = vec![0u8; 0x40];
        f[0x0C..0x10].copy_from_slice(&3_579_545u32.to_le_bytes());
        f[0x34..0x38].copy_from_slice(&0x0Cu32.to_le_bytes());
        f.extend_from_slice(&[0x70, 0x50, 0x8E, 0x66]);
        f[0x1C..0x20].copy_from_slice(&(0x41u32 - 0x1C).to_le_bytes());
        let mut p = Player::new(std::sync::Arc::new(f));
        for _ in 0..10 {
            p.sample();
        }
        assert!(p.ended);
    }

    #[test]
    fn vgz_inflates() {
        let raw = vgm();
        let mut gz = vec![0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 0xFF];
        gz.extend(miniz_oxide::deflate::compress_to_vec(&raw, 6));
        gz.extend_from_slice(&[0; 8]);
        assert_eq!(gunzip(&gz).unwrap(), raw);
    }
}
