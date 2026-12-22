//! Subtle Antigravity-style ambient snowfall.
//!
//! No stick-figure line snowflakes or bright colored blobs: every particle is a soft, optically feathered
//! white / pale-ice-blue speck rendered with concentric Gaussian-like falloff rings across three parallax
//! depth planes, drifting quietly behind/across the dark glass UI without competing with typography.

use std::f32::consts::TAU;

use egui::{Color32, Context, Id, LayerId, Order, Painter, Pos2, Rect, Vec2};
use player_core::library::{is_holiday_window, now_unix};

/// Seconds without a touch before animations wind down, to keep the phone cool.
pub const IDLE_SECS: f32 = 15.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SnowMode {
    #[default]
    AlwaysOn,
    Seasonal,
    Off,
}

impl SnowMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AlwaysOn => "on",
            Self::Seasonal => "season",
            Self::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "season" => Self::Seasonal,
            "off" => Self::Off,
            _ => Self::AlwaysOn,
        }
    }

    pub fn is_active(self) -> bool {
        match self {
            Self::AlwaysOn => true,
            Self::Seasonal => is_holiday_window(now_unix()),
            Self::Off => false,
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            Self::AlwaysOn => Self::Seasonal,
            Self::Seasonal => Self::Off,
            Self::Off => Self::AlwaysOn,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::AlwaysOn => "On",
            Self::Seasonal => "Seasonal",
            Self::Off => "Off",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SnowDensity {
    Subtle,
    #[default]
    Classic,
    Blizzard,
}

impl SnowDensity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Subtle => "subtle",
            Self::Classic => "classic",
            Self::Blizzard => "blizzard",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "subtle" => Self::Subtle,
            "blizzard" => Self::Blizzard,
            _ => Self::Classic,
        }
    }

    pub fn target_count(self) -> usize {
        match self {
            Self::Subtle => 48,
            Self::Classic => 92,
            Self::Blizzard => 155,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Subtle => "Light",
            Self::Classic => "Normal",
            Self::Blizzard => "Dense",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SnowSpeed {
    Calm,
    #[default]
    Normal,
    Brisk,
}

impl SnowSpeed {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Calm => "calm",
            Self::Normal => "normal",
            Self::Brisk => "brisk",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "calm" => Self::Calm,
            "brisk" => Self::Brisk,
            _ => Self::Normal,
        }
    }

    pub fn factor(self) -> f32 {
        match self {
            Self::Calm => 0.58,
            Self::Normal => 1.0,
            Self::Brisk => 1.55,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Calm => "Calm",
            Self::Normal => "Normal",
            Self::Brisk => "Brisk",
        }
    }
}

#[derive(Clone, Copy)]
struct Flake {
    nx: f32,
    ny: f32,
    /// 0.0 (distant micro-dust) ..= 1.0 (near soft bokeh).
    depth: f32,
    radius: f32,
    speed: f32,
    sway_amp: f32,
    sway_freq: f32,
    phase: f32,
    twinkle_freq: f32,
    vx_impulse: f32,
}

pub struct SnowField {
    flakes: Vec<Flake>,
    rng: u64,
    last_time: Option<f64>,
    last_pointer: Option<Pos2>,
}

impl Default for SnowField {
    fn default() -> Self {
        Self::new()
    }
}

impl SnowField {
    pub fn new() -> Self {
        let seed = (now_unix() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        Self {
            flakes: Vec::with_capacity(160),
            rng: seed,
            last_time: None,
            last_pointer: None,
        }
    }

    fn rand_f32(&mut self) -> f32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        ((self.rng >> 40) as u32) as f32 / ((1u32 << 24) as f32)
    }

    fn spawn_flake(&mut self, random_y: bool) -> Flake {
        // Cubic distribution: mostly delicate fine powder (0.7..1.6 px), a few soft out-of-focus foreground motes (2.0..3.1 px).
        let u = self.rand_f32();
        let depth = u * u * (0.65 + 0.35 * u);
        let radius = 0.65 + depth * 2.35;
        let speed = 14.0 + depth * 36.0 + self.rand_f32() * 7.0;
        let sway_amp = 7.0 + depth * 18.0;
        let sway_freq = 0.35 + self.rand_f32() * 0.65;
        let phase = self.rand_f32() * TAU;
        let twinkle_freq = 0.8 + self.rand_f32() * 1.4;
        Flake {
            nx: self.rand_f32(),
            ny: if random_y { self.rand_f32() } else { -0.02 - self.rand_f32() * 0.05 },
            depth,
            radius,
            speed,
            sway_amp,
            sway_freq,
            phase,
            twinkle_freq,
            vx_impulse: 0.0,
        }
    }

    pub fn draw(&mut self, ctx: &Context, rect: Rect, mode: SnowMode, density: SnowDensity, speed: SnowSpeed, idle: f32) {
        // each frame costs power: with nobody touching the screen the snow fades out and stops asking for frames
        let fade = (IDLE_SECS + 1.0 - idle).clamp(0.0, 1.0);
        if fade == 0.0 || !mode.is_active() || rect.width() < 20.0 || rect.height() < 20.0 {
            self.last_time = None;
            return;
        }
        let focused = ctx.input(|i| i.focused);
        let spd = speed.factor();

        let target = density.target_count();
        while self.flakes.len() < target {
            let f = self.spawn_flake(true);
            self.flakes.push(f);
        }
        if self.flakes.len() > target {
            self.flakes.truncate(target);
        }

        let now = ctx.input(|i| i.time);
        let dt = self.last_time.map_or(0.016, |t| (now - t).clamp(0.001, 0.1) as f32);
        self.last_time = Some(now);

        let pointer = ctx.input(|i| i.pointer.latest_pos());
        let pointer_vel = match (pointer, self.last_pointer) {
            (Some(cur), Some(prev)) => ((cur - prev) / dt.max(0.008)).clamp(Vec2::splat(-450.0), Vec2::splat(450.0)),
            _ => Vec2::ZERO,
        };
        self.last_pointer = pointer;

        let t = now as f32;
        let global_wind = 8.5 * (t * 0.14).sin() + 4.0 * (t * 0.05).cos();
        let w = rect.width();
        let h = rect.height();

        let painter = ctx.layer_painter(LayerId::new(Order::Foreground, Id::NULL.with("antigravity_snow")));

        for i in 0..self.flakes.len() {
            let mut f = self.flakes[i];
            let wind = global_wind * (0.30 + f.depth * 0.75);
            let flutter = (t * f.sway_freq + f.phase).cos() * f.sway_amp * 0.38;

            let px = rect.left() + f.nx * w;
            let py = rect.top() + f.ny * h;
            if let Some(p) = pointer {
                let d = Pos2::new(px, py) - p;
                let dist_sq = d.length_sq();
                let reach = 72.0;
                if dist_sq < reach * reach && dist_sq > 1.0 {
                    let falloff = 1.0 - (dist_sq.sqrt() / reach);
                    let push = (d.x / dist_sq.sqrt()) * 36.0 + pointer_vel.x * 0.10;
                    f.vx_impulse = (f.vx_impulse + push * falloff * dt * 4.5).clamp(-95.0, 95.0);
                }
            }
            f.vx_impulse *= (1.0 - dt * 2.6).max(0.0);

            f.nx += ((wind * spd + flutter + f.vx_impulse) * dt) / w;
            f.ny += (f.speed * spd * dt) / h;

            if f.nx > 1.04 {
                f.nx -= 1.08;
            } else if f.nx < -0.04 {
                f.nx += 1.08;
            }
            if f.ny > 1.02 {
                f = self.spawn_flake(false);
            }
            self.flakes[i] = f;

            let pos = Pos2::new(rect.left() + f.nx * w, rect.top() + f.ny * h);
            if !rect.expand(8.0).contains(pos) {
                continue;
            }

            let edge_fade = ((f.ny * 10.0).clamp(0.0, 1.0)) * (((1.01 - f.ny) * 7.5).clamp(0.0, 1.0));
            let shimmer = 0.88 + 0.12 * (t * f.twinkle_freq + f.phase).sin();
            // Subtle, airy opacity: 0.10 for distant powder up to ~0.46 for near motes.
            let alpha = (0.10 + f.depth * 0.36) * edge_fade * shimmer * fade;
            if alpha <= 0.015 {
                continue;
            }

            draw_feathered_mote(&painter, pos, f.radius, alpha);
        }

        if focused {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }
}

/// Multi-stop soft radial falloff in pure white + whisper of crystalline ice-blue (`#DCEEFF`).
fn draw_feathered_mote(painter: &Painter, pos: Pos2, r: f32, alpha: f32) {
    if r >= 1.5 {
        let outer_a = (alpha * 26.0).round() as u8;
        let mid_a = (alpha * 68.0).round() as u8;
        if outer_a > 0 {
            painter.circle_filled(pos, r * 2.35, Color32::from_rgba_unmultiplied(195, 226, 255, outer_a));
        }
        if mid_a > 0 {
            painter.circle_filled(pos, r * 1.45, Color32::from_rgba_unmultiplied(222, 240, 255, mid_a));
        }
    }
    let core_a = (alpha * 205.0).round() as u8;
    painter.circle_filled(pos, r * 0.85, Color32::from_rgba_unmultiplied(250, 253, 255, core_a));
}
