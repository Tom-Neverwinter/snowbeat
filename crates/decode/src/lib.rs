//! Snowbeat's audio file decoders, loudness meter and output DSP, as a crate of their own.
//!
//! Cross-use: dsd-rst (the owner's DSD-FME Rust port) reads audio files through this crate too (its `media`
//! feature, with `default-features = false`), so a fix here reaches both. Keep it free of player state and
//! of C code (dsd-rst builds pure Rust only).

#[cfg(feature = "ac3")]
pub mod ac3;
pub mod adts;
pub mod apewv;
pub mod codecs;
pub mod cue;
pub mod decode;
pub mod dsp;
mod joined;
pub mod loudness;
pub mod plugin;
#[cfg(feature = "midi")]
pub mod midi;
#[cfg(feature = "net")]
pub mod net;
#[cfg(feature = "psf")]
pub mod psf;
#[cfg(feature = "spc")]
pub mod spc;
#[cfg(feature = "nsf")]
pub mod nsf;
#[cfg(feature = "gbs")]
pub mod gbs;
#[cfg(feature = "vgm")]
pub mod vgm;
#[cfg(feature = "tracker")]
pub mod tracker;
pub mod wma;
mod wma_tables;

static LOG: std::sync::OnceLock<fn(&str)> = std::sync::OnceLock::new();

/// Where the decoders (and the player engine) report what they do (logcat on Android); nothing is logged until set.
pub fn set_log(f: fn(&str)) {
    let _ = LOG.set(f);
}

pub fn log(m: &str) {
    if let Some(f) = LOG.get() {
        f(m);
    }
}
