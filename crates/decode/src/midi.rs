//! MIDI files played through a SoundFont with rustysynth (pure Rust). The SoundFont is the user's own choice
//! (Settings → Sound); it's loaded on first use because SoundFonts are often 100 MB or more.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rustysynth::{MidiFile, MidiFileSequencer, SoundFont, Synthesizer, SynthesizerSettings};

use crate::codecs::{FormatDecoder, OpenedCustom};
use crate::decode::Tags;

const RATE: u32 = 44_100;

static CHOSEN: Mutex<Option<PathBuf>> = Mutex::new(None);
static LOADED: Mutex<Option<(PathBuf, Arc<SoundFont>)>> = Mutex::new(None);

/// The SoundFont file MIDI plays through (None: MIDI songs can't play).
pub fn set_soundfont(path: Option<PathBuf>) {
    *CHOSEN.lock().unwrap() = path;
    *LOADED.lock().unwrap() = None; // a new pick may reuse the old file name (Android keeps one copy)
}

/// The chosen SoundFont, loaded once and shared.
pub fn soundfont() -> Result<Arc<SoundFont>, String> {
    let path = CHOSEN.lock().unwrap().clone().ok_or("MIDI needs a SoundFont: choose one in Settings → Sound")?;
    let mut loaded = LOADED.lock().unwrap();
    if let Some((p, sf)) = loaded.as_ref()
        && *p == path
    {
        return Ok(Arc::clone(sf));
    }
    let f = File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let sf = Arc::new(SoundFont::new(&mut BufReader::new(f)).map_err(|e| format!("{}: not a SoundFont ({e:?})", path.display()))?);
    *loaded = Some((path, Arc::clone(&sf)));
    Ok(sf)
}

/// Whether every chunk's length fits in the file: rustysynth sets aside what a damaged one claims, up to 2 GB.
fn chunks_fit(b: &[u8]) -> bool {
    let mut at = 0;
    while let Some(head) = b.get(at..at + 8) {
        at += 8 + u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
        if at > b.len() {
            return false;
        }
    }
    true
}

/// A MIDI file: read now (for its length); the synthesizer starts on the first block, so scanning the library
/// doesn't load the SoundFont.
pub fn open(path: &Path) -> Result<OpenedCustom, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !chunks_fit(&bytes) {
        return Err(format!("{}: a damaged MIDI file", path.display()));
    }
    let file = Arc::new(MidiFile::new(&mut &bytes[..]).map_err(|e| format!("{}: {e:?}", path.display()))?);
    // plus a second for the last notes to ring out
    let end = (file.get_length() * RATE as f64) as u64 + RATE as u64;
    let dec = MidiDecoder { file, seq: None, end, pos: 0, left: vec![0.0; 2048], right: vec![0.0; 2048] };
    Ok(OpenedCustom { dec: Box::new(dec), rate: RATE, frames: Some(end), tags: Tags::default() })
}

struct MidiDecoder {
    file: Arc<MidiFile>,
    seq: Option<MidiFileSequencer>,
    end: u64,
    pos: u64,
    left: Vec<f32>,
    right: Vec<f32>,
}

impl MidiDecoder {
    /// A fresh sequencer at the start; None (logged) when there's no usable SoundFont, which ends the song.
    fn start(&self) -> Option<MidiFileSequencer> {
        let synth = soundfont().and_then(|sf| Synthesizer::new(&sf, &SynthesizerSettings::new(RATE as i32)).map_err(|e| format!("{e:?}")));
        match synth {
            Ok(s) => {
                let mut seq = MidiFileSequencer::new(s);
                seq.play(&self.file, false);
                Some(seq)
            }
            Err(e) => {
                crate::log(&e);
                None
            }
        }
    }
}

impl FormatDecoder for MidiDecoder {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        if self.pos >= self.end {
            return None;
        }
        if self.seq.is_none() {
            self.seq = Some(self.start()?);
        }
        let n = (self.end - self.pos).min(self.left.len() as u64) as usize;
        self.seq.as_mut()?.render(&mut self.left[..n], &mut self.right[..n]);
        self.pos += n as u64;
        Some(self.left[..n].iter().zip(&self.right[..n]).flat_map(|(&l, &r)| [l, r]).collect())
    }

    /// MIDI can't jump: it plays again from the start, quickly and silently, up to `ms`.
    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let target = (ms * RATE as u64 / 1000).min(self.end);
        let mut seq = self.start().ok_or("no SoundFont")?;
        let mut done = 0;
        while done < target {
            let n = (target - done).min(self.left.len() as u64) as usize;
            seq.render(&mut self.left[..n], &mut self.right[..n]);
            done += n as u64;
        }
        (self.seq, self.pos) = (Some(seq), target);
        Ok(())
    }
}
