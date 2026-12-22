//! Tracker modules (MOD, XM, S3M, IT) played with xmrsplayer (pure Rust).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use xmrsplayer::prelude::*;
use xmrs::prelude::Module;

use crate::codecs::{FormatDecoder, OpenedCustom};
use crate::decode::Tags;

const RATE: u32 = 48_000;
pub const EXTENSIONS: [&str; 4] = ["mod", "xm", "s3m", "it"];

fn load(path: &Path) -> Result<Module, String> {
    // camcorders name their videos .mod too: gigabytes, where modules are a few megabytes at most
    if std::fs::metadata(path).is_ok_and(|m| m.len() > 64 << 20) {
        return Err(format!("{}: too big for a tracker module", path.display()));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Module::load(&bytes).map_err(|e| format!("{}: not a tracker module ({e:?})", path.display()))
}

/// The player borrows its module for as long as it plays.
/// shortcut: each module that has been played stays in memory (once per file) until the app closes;
/// a self-owning player if someone plays thousands of different modules in one session
static PLAYED: Mutex<Option<HashMap<PathBuf, &'static Module>>> = Mutex::new(None);

pub fn open(path: &Path) -> Result<OpenedCustom, String> {
    let module = load(path)?;
    let secs = XmrsPlayer::new(&module, RATE, 0).duration_seconds();
    let end = (secs * RATE as f64) as u64 + RATE as u64 / 2;
    let tags = Tags { title: module.name.trim().to_string(), ..Tags::default() };
    let dec = TrackerDecoder { path: path.to_path_buf(), player: None, end, pos: 0 };
    Ok(OpenedCustom { dec: Box::new(dec), rate: RATE, frames: Some(end), tags })
}

struct TrackerDecoder {
    path: PathBuf,
    /// Started on the first block, so scanning the library doesn't keep modules.
    player: Option<XmrsPlayer<'static>>,
    end: u64,
    pos: u64,
}

impl TrackerDecoder {
    fn player(&mut self) -> Option<&mut XmrsPlayer<'static>> {
        if self.player.is_none() {
            let mut played = PLAYED.lock().unwrap();
            let map = played.get_or_insert_with(HashMap::new);
            let module: &'static Module = match map.get(&self.path) {
                Some(m) => m,
                None => {
                    let m = Box::leak(Box::new(load(&self.path).inspect_err(|e| crate::log(e)).ok()?));
                    map.insert(self.path.clone(), m);
                    m
                }
            };
            let mut p = XmrsPlayer::new(module, RATE, 0);
            p.set_max_loop_count(1); // play once, don't loop forever
            self.player = Some(p);
        }
        self.player.as_mut()
    }
}

impl FormatDecoder for TrackerDecoder {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        if self.pos >= self.end {
            return None;
        }
        let n = (self.end - self.pos).min(2048);
        let p = self.player()?;
        let mut out = Vec::with_capacity(n as usize * 2);
        for _ in 0..n {
            let Some((l, r)) = p.sample(true) else { break };
            out.extend([l as f32 / 32_768.0, r as f32 / 32_768.0]);
        }
        if out.is_empty() {
            self.pos = self.end;
            return None;
        }
        self.pos += out.len() as u64 / 2;
        Some(out)
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let p = self.player().ok_or("can't play this module")?;
        p.seek_seconds(ms as f64 / 1000.0);
        let at = (p.position_seconds() * RATE as f64) as u64;
        self.pos = at.min(self.end);
        Ok(())
    }
}
