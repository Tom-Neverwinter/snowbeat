//! Theme system for Snowbeat: defaults to a clean, understated Crystalline White & Ice-Blue palette
//! modeled after BlackPlayer EX / Poweramp dark glass, alongside the hardware phosphor & oxide palettes
//! from `dsd-rst` (`Rust`, `VFD`, `VFD Blue`, `Amber`, `Green`, `Classic`, `OLED Black`).

use egui::{Color32, Context, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Visuals};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppTheme {
    #[default]
    Crystal,
    Oled,
    VfdBlue,
    Vfd,
    Rust,
    Amber,
    Green,
    Classic,
    /// The one light theme, for daylight and sun on the screen.
    Daylight,
}

pub const ALL_THEMES: [AppTheme; 9] = [
    AppTheme::Crystal,
    AppTheme::Oled,
    AppTheme::VfdBlue,
    AppTheme::Vfd,
    AppTheme::Rust,
    AppTheme::Amber,
    AppTheme::Green,
    AppTheme::Classic,
    AppTheme::Daylight,
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiStyle {
    #[default]
    Modern,
    Deck,
}

impl UiStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Modern => "modern",
            Self::Deck => "deck",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "deck" | "terminal" => Self::Deck,
            _ => Self::Modern,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Modern => "Proportional",
            Self::Deck => "Monospace",
        }
    }

    pub fn corner(self, modern_px: f32) -> f32 {
        match self {
            Self::Modern => modern_px,
            Self::Deck => 2.0,
        }
    }
}

/// A skin pack: a text file of `key = #RRGGBB` lines (`#` starts a comment, `name = …` names it) over the
/// palette's colours. Keys it leaves out keep the theme's colour.
pub fn parse_skin(text: &str) -> (String, Vec<(String, Color32)>) {
    let mut name = String::new();
    let mut colours = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        let Some((k, v)) = line.split_once(['=', ':']) else { continue };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().trim_matches(['"', '\'', ',', ';']).trim());
        if k == "name" {
            name = v.to_string();
        } else if SKIN_KEYS.contains(&k.as_str())
            && let Some(c) = hex_colour(v)
        {
            colours.push((k, c));
        }
    }
    (name, colours)
}

pub const SKIN_KEYS: [&str; 10] =
    ["bg_base", "bg_panel", "bg_card", "bg_elevated", "hairline", "text_primary", "text_secondary", "text_muted", "primary", "ice"];

/// `#RGB`, `#RRGGBB` or `#RRGGBBAA`.
fn hex_colour(v: &str) -> Option<Color32> {
    let h = v.strip_prefix('#').filter(|h| h.is_ascii())?; // the slicing below is by byte
    let n = |s: &str| u8::from_str_radix(s, 16).ok();
    match h.len() {
        3 => Some(Color32::from_rgb(n(&h[0..1])? * 17, n(&h[1..2])? * 17, n(&h[2..3])? * 17)),
        6 => Some(Color32::from_rgb(n(&h[0..2])?, n(&h[2..4])?, n(&h[4..6])?)),
        8 => Some(Color32::from_rgba_unmultiplied(n(&h[0..2])?, n(&h[2..4])?, n(&h[4..6])?, n(&h[6..8])?)),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub bg_base: Color32,
    pub bg_panel: Color32,
    pub bg_card: Color32,
    pub bg_elevated: Color32,
    pub hairline: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,
    /// Crisp primary control highlight (pure white in Crystal).
    pub primary: Color32,
    /// Subtle crystalline secondary tint (pale glacier blue in Crystal).
    pub ice: Color32,
}

impl Palette {
    /// This palette with a skin's colours over it.
    pub fn with_skin(mut self, skin: &[(String, Color32)]) -> Palette {
        for (k, c) in skin {
            let slot = match k.as_str() {
                "bg_base" => &mut self.bg_base,
                "bg_panel" => &mut self.bg_panel,
                "bg_card" => &mut self.bg_card,
                "bg_elevated" => &mut self.bg_elevated,
                "hairline" => &mut self.hairline,
                "text_primary" => &mut self.text_primary,
                "text_secondary" => &mut self.text_secondary,
                "text_muted" => &mut self.text_muted,
                "primary" => &mut self.primary,
                "ice" => &mut self.ice,
                _ => continue,
            };
            *slot = *c;
        }
        self
    }
}

#[cfg(test)]
mod skin_tests {
    use super::*;

    #[test]
    fn skin_files_override_only_what_they_name() {
        let (name, skin) = parse_skin("# Aurora skin\nname = Aurora\nbg_base = #102030\nPrimary: \"#fff\"\nice = #00ff0080\nbogus = #123456\ntext_muted = red\n");
        assert_eq!(name, "Aurora");
        assert_eq!(skin.len(), 3);
        let base = AppTheme::default().palette();
        let p = base.with_skin(&skin);
        assert_eq!(p.bg_base, Color32::from_rgb(0x10, 0x20, 0x30));
        assert_eq!(p.primary, Color32::WHITE);
        assert_eq!(p.ice, Color32::from_rgba_unmultiplied(0, 255, 0, 0x80));
        assert_eq!(p.text_muted, base.text_muted, "a colour it can't read keeps the theme's");
    }
}

const fn hex(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

impl AppTheme {
    pub fn id(self) -> &'static str {
        match self {
            Self::Crystal => "crystal",
            Self::Oled => "oled",
            Self::VfdBlue => "vfd-blue",
            Self::Vfd => "vfd",
            Self::Rust => "rust",
            Self::Amber => "amber",
            Self::Green => "green",
            Self::Classic => "classic",
            Self::Daylight => "daylight",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Crystal => "Crystal Ice",
            Self::Oled => "Pure Black",
            Self::VfdBlue => "VFD Blue",
            Self::Vfd => "VFD Teal",
            Self::Rust => "Rust Oxide",
            Self::Amber => "Amber P3",
            Self::Green => "Phosphor P1",
            Self::Classic => "Classic",
            Self::Daylight => "Daylight",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "oled" | "mono" | "black" => Self::Oled,
            "vfd-blue" | "blue" => Self::VfdBlue,
            "vfd" | "vfd-green" => Self::Vfd,
            "rust" => Self::Rust,
            "amber" => Self::Amber,
            "green" | "phosphor" => Self::Green,
            "classic" | "cref" => Self::Classic,
            "daylight" | "light" => Self::Daylight,
            _ => Self::Crystal,
        }
    }

    pub fn next(self) -> Self {
        let idx = ALL_THEMES.iter().position(|&t| t == self).unwrap_or(0);
        ALL_THEMES[(idx + 1) % ALL_THEMES.len()]
    }

    pub fn is_light(self) -> bool {
        self == Self::Daylight
    }

    /// The theme's colors with the user's accent (setting `accent`) in place of its own.
    pub fn palette(self) -> Palette {
        let mut p = self.base_palette().with_skin(&SKIN.read().unwrap().1);
        let a = ACCENT.load(std::sync::atomic::Ordering::Relaxed);
        if a != 0 {
            let [r, g, b, _] = a.to_be_bytes();
            // on the light theme a darker shade keeps text in the accent readable
            let k = if self.is_light() { 0.62 } else { 1.0 };
            let c = Color32::from_rgb((r as f32 * k) as u8, (g as f32 * k) as u8, (b as f32 * k) as u8);
            (p.ice, p.primary) = (c, c);
        }
        p
    }

    fn base_palette(self) -> Palette {
        match self {
            // Ink on paper-white with a deeper ice blue that reads in sunlight
            Self::Daylight => Palette {
                bg_base: hex(0xF3F5F9),
                bg_panel: hex(0xECF0F5),
                bg_card: hex(0xFFFFFF),
                bg_elevated: hex(0xE2E8F0),
                hairline: hex(0xD0D8E4),
                text_primary: hex(0x0F172A),
                text_secondary: hex(0x3F4C61),
                text_muted: hex(0x6B7A90),
                primary: hex(0x0F172A),
                ice: hex(0x1F5FC4),
            },
            // Clean white & subtle crystalline glacier blue on deep midnight glass
            Self::Crystal => Palette {
                bg_base: hex(0x080B10),
                bg_panel: hex(0x0B0F17),
                bg_card: hex(0x111722),
                bg_elevated: hex(0x182130),
                hairline: hex(0x1C2636),
                text_primary: hex(0xF5F8FF),
                text_secondary: hex(0xA6B6CC),
                text_muted: hex(0x64748B),
                primary: hex(0xFFFFFF),
                ice: hex(0x9BC4F8),
            },
            // True #000000 OLED black with crisp white & faint ice silver
            Self::Oled => Palette {
                bg_base: hex(0x000000),
                bg_panel: hex(0x050608),
                bg_card: hex(0x0C0E12),
                bg_elevated: hex(0x151820),
                hairline: hex(0x1B1F28),
                text_primary: hex(0xF8FAFC),
                text_secondary: hex(0xA8B2C0),
                text_muted: hex(0x5E6775),
                primary: hex(0xFFFFFF),
                ice: hex(0xB8D4F4),
            },
            // dsd-rst VfdBlue: cool ice-blue vacuum fluorescent stereo
            Self::VfdBlue => Palette {
                bg_base: hex(0x04080F),
                bg_panel: hex(0x060C16),
                bg_card: hex(0x0B1524),
                bg_elevated: hex(0x112036),
                hairline: hex(0x172D4A),
                text_primary: hex(0xE8F4FF),
                text_secondary: hex(0x8CC6F2),
                text_muted: hex(0x4B78A0),
                primary: hex(0xCBE8FF),
                ice: hex(0x66BEFF),
            },
            // dsd-rst Vfd: blue-green vacuum fluorescent display
            Self::Vfd => Palette {
                bg_base: hex(0x040908),
                bg_panel: hex(0x060E0C),
                bg_card: hex(0x0A1714),
                bg_elevated: hex(0x10241F),
                hairline: hex(0x16362E),
                text_primary: hex(0xE0FFF6),
                text_secondary: hex(0x76D8BD),
                text_muted: hex(0x3D8572),
                primary: hex(0xB8FFEA),
                ice: hex(0x3CE0B5),
            },
            // dsd-rst Rust: oxidised iron, warm sand & copper
            Self::Rust => Palette {
                bg_base: hex(0x0B0806),
                bg_panel: hex(0x110C09),
                bg_card: hex(0x19120E),
                bg_elevated: hex(0x241913),
                hairline: hex(0x33231A),
                text_primary: hex(0xF0E2D2),
                text_secondary: hex(0xC2A68C),
                text_muted: hex(0x7D624E),
                primary: hex(0xF5DEC4),
                ice: hex(0xD87A3C),
            },
            // dsd-rst Amber: P3 night-driving amber
            Self::Amber => Palette {
                bg_base: hex(0x070500),
                bg_panel: hex(0x0C0801),
                bg_card: hex(0x140E03),
                bg_elevated: hex(0x1F1605),
                hairline: hex(0x302208),
                text_primary: hex(0xFFE6B3),
                text_secondary: hex(0xD8A24A),
                text_muted: hex(0x825E1E),
                primary: hex(0xFFD478),
                ice: hex(0xF0A824),
            },
            // dsd-rst Green: P1 phosphor
            Self::Green => Palette {
                bg_base: hex(0x030704),
                bg_panel: hex(0x050C06),
                bg_card: hex(0x09140B),
                bg_elevated: hex(0x0F2112),
                hairline: hex(0x18331C),
                text_primary: hex(0xDCFFE0),
                text_secondary: hex(0x78C882),
                text_muted: hex(0x417A48),
                primary: hex(0xB8FFC0),
                ice: hex(0x4CD95E),
            },
            // dsd-rst Classic
            Self::Classic => Palette {
                bg_base: hex(0x06070A),
                bg_panel: hex(0x0A0C10),
                bg_card: hex(0x11141B),
                bg_elevated: hex(0x191E28),
                hairline: hex(0x242B38),
                text_primary: hex(0xF0F2F5),
                text_secondary: hex(0xA4ACB8),
                text_muted: hex(0x646C7A),
                primary: hex(0xFFFFFF),
                ice: hex(0x6CCCE0),
            },
        }
    }
}

/// The loaded skin pack (name, colours) over every theme; the accent still wins. Changes bump [`SKIN_REV`].
pub static SKIN: std::sync::RwLock<(String, Vec<(String, Color32)>)> = std::sync::RwLock::new((String::new(), Vec::new()));
pub static SKIN_REV: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Loads a skin file's text ("" for none); the number of colours it set.
pub fn set_skin(text: &str) -> usize {
    let s = parse_skin(text);
    let n = s.1.len();
    *SKIN.write().unwrap() = s;
    SKIN_REV.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    n
}

/// The user's accent as 0xRRGGBBFF, or 0 for the theme's own.
pub static ACCENT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Accent choices: name and color.
pub const ACCENTS: [(&str, Color32); 6] = [
    ("Teal", Color32::from_rgb(64, 214, 190)),
    ("Amber", Color32::from_rgb(255, 184, 64)),
    ("Rose", Color32::from_rgb(255, 110, 150)),
    ("Violet", Color32::from_rgb(170, 140, 255)),
    ("Lime", Color32::from_rgb(160, 230, 90)),
    ("Coral", Color32::from_rgb(255, 128, 96)),
];

pub fn apply_theme(ctx: &Context, theme: AppTheme, ui_style: UiStyle, ui_scale: f32) {
    ctx.set_zoom_factor(ui_scale.clamp(0.80, 1.75));
    let p = theme.palette();
    let cr = CornerRadius::same(ui_style.corner(7.0) as u8);

    let mut v = if theme.is_light() { Visuals::light() } else { Visuals::dark() };
    v.override_text_color = None;
    v.panel_fill = p.bg_base;
    v.window_fill = p.bg_panel;
    v.extreme_bg_color = p.bg_base;
    v.faint_bg_color = p.bg_card;
    v.hyperlink_color = p.ice;
    v.warn_fg_color = p.ice;
    v.error_fg_color = Color32::from_rgb(235, 105, 115);

    v.widgets.noninteractive.bg_fill = p.bg_card;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text_primary);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.hairline);
    v.widgets.noninteractive.corner_radius = cr;

    v.widgets.inactive.bg_fill = p.bg_elevated; // slider rails and checkbox boxes; bg_card made them invisible on cards
    v.slider_trailing_fill = true;
    v.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text_secondary);
    v.widgets.inactive.bg_stroke = Stroke::NONE;
    v.widgets.inactive.corner_radius = cr;

    v.widgets.hovered.bg_fill = p.bg_elevated;
    v.widgets.hovered.weak_bg_fill = p.bg_elevated;
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, p.primary);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.hairline);
    v.widgets.hovered.corner_radius = cr;

    v.widgets.active.bg_fill = p.bg_elevated;
    v.widgets.active.weak_bg_fill = p.bg_elevated;
    v.widgets.active.fg_stroke = Stroke::new(1.2, p.primary);
    v.widgets.active.bg_stroke = Stroke::new(1.0, p.ice);
    v.widgets.active.corner_radius = cr;

    v.selection.bg_fill = Color32::from_rgba_unmultiplied(p.ice.r(), p.ice.g(), p.ice.b(), 44);
    v.selection.stroke = Stroke::new(1.0, p.ice);

    ctx.set_theme(egui::Theme::Dark);
    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.visuals = v;
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(12.0, 7.5);
    style.spacing.interact_size = egui::vec2(44.0, 32.0);
    style.spacing.slider_width = 160.0;

    let fam = match ui_style {
        UiStyle::Modern => FontFamily::Proportional,
        UiStyle::Deck => FontFamily::Monospace,
    };
    let scale = if ui_style == UiStyle::Deck { 0.95 } else { 1.0 };
    style.text_styles.insert(TextStyle::Heading, FontId::new(21.0 * scale, fam.clone()));
    style.text_styles.insert(TextStyle::Body, FontId::new(15.5 * scale, fam.clone()));
    style.text_styles.insert(TextStyle::Button, FontId::new(14.5 * scale, fam.clone()));
    style.text_styles.insert(TextStyle::Small, FontId::new(12.5 * scale, fam));
    style.text_styles.insert(TextStyle::Monospace, FontId::new(14.0, FontFamily::Monospace));
    ctx.set_style_of(egui::Theme::Dark, style);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skin_colours_parse_and_odd_ones_are_refused() {
        assert_eq!(hex_colour("#fff"), Some(Color32::WHITE));
        assert_eq!(hex_colour("#ff000080"), Some(Color32::from_rgba_unmultiplied(255, 0, 0, 128)));
        // 3 bytes, but "é" is two of them: refused, not a panic slicing inside it
        assert_eq!(hex_colour("#é0"), None);
    }

    #[test]
    fn accent_replaces_ice_and_darkens_on_light() {
        use std::sync::atomic::Ordering::Relaxed;
        let (_, teal) = ACCENTS[0];
        ACCENT.store(u32::from_be_bytes([teal.r(), teal.g(), teal.b(), 0xff]), Relaxed);
        let dark = AppTheme::default().palette();
        let light = AppTheme::Daylight.palette();
        ACCENT.store(0, Relaxed);
        assert_eq!(dark.ice, teal);
        assert!(light.ice.g() < teal.g());
        assert_ne!(AppTheme::default().palette().ice, teal, "back to the theme's own");
    }

    #[test]
    fn all_themes_round_trip_and_keep_roles_distinct() {
        for t in ALL_THEMES {
            assert_eq!(AppTheme::parse(t.id()), t);
            let p = t.palette();
            assert_ne!(p.text_primary, p.bg_base, "{}", t.id());
            assert_ne!(p.primary, p.bg_base, "{}", t.id());
            assert_ne!(p.ice, p.bg_base, "{}", t.id());
            // readable text: at least 4.5:1 contrast (WCAG AA) against the background
            let lum = |c: Color32| {
                let f = |v: u8| {
                    let v = v as f32 / 255.0;
                    if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
                };
                0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
            };
            let (a, b) = (lum(p.text_primary), lum(p.bg_base));
            let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
            assert!(ratio >= 4.5, "{}: text contrast {ratio:.1}", t.id());
        }
        assert_eq!(AppTheme::parse("mono"), AppTheme::Oled);
        assert_eq!(AppTheme::parse("vfd-green"), AppTheme::Vfd);
        assert_eq!(AppTheme::parse("phosphor"), AppTheme::Green);
    }
}
