//! Full-screen music visualizer (#146): GLSL presets drawn through egui's glow paint callback, with a Milkdrop-style
//! feedback buffer (last frame zoomed, rotated and faded under the new one) for trails and motion blur.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use eframe::egui_glow::{self, ShaderVersion};
use eframe::glow::{self, HasContext as _};
use egui::{Color32, Rect, Ui};

/// Each preset is GLSL defining `DECAY` (feedback kept per frame, 0 = none), `warp(p)` (where the last frame is read
/// from, in centred coordinates) and `scene(p)` (the new picture). Inputs are in `HEADER`.
pub const PRESETS: &[(&str, &str)] = &[
    (
        "Ribbons",
        // PSP-style sine waves, one per band, trailing outward
        "#define DECAY 0.92
        vec2 warp(vec2 p) { return rot(p * 0.975, 0.004 + treb * 0.012); }
        vec3 scene(vec2 p) {
            vec3 c = vec3(0.0);
            for (int i = 0; i < 5; i++) {
                float fi = float(i);
                float amp = 0.12 + band(fi / 4.0) * 0.55;
                float y = sin(p.x * (1.4 + fi * 0.6) + time * (0.9 + fi * 0.35)) * amp + (fi - 2.0) * 0.09;
                c += mix(hue(fi * 0.17 + time * 0.04), tint, 0.3) * 0.004 / max(abs(p.y - y), 0.005);
            }
            return c;
        }",
    ),
    (
        "Keys",
        // after PSP PMDVIS's keyboard + piano roll: keys light by band, the feedback scrolls them up as a roll.
        // Nothing scrolls up out of the keyboard: it reads the texture's top edge, where the roll has long faded to black.
        "#define DECAY 0.97
        vec2 warp(vec2 p) { vec2 q = p - vec2(0.0, 0.02); return q.y < -0.7 ? vec2(p.x, 2.0) : q; }
        vec3 scene(vec2 p) {
            float n = (p.x / (res.x / res.y) * 0.5 + 0.5) * 21.0; // 3 octaves of white keys
            float k = floor(n), x = fract(n), w = mod(k, 7.0);
            float lvl = band((k + 0.5) / 21.0);
            vec3 col = mix(hue(k / 21.0 * 0.8 + 0.55), tint, 0.3);
            float gap = smoothstep(0.0, 0.07, x) * smoothstep(1.0, 0.93, x);
            float top = 0.0; // a key plays when its band is near the loudest one, not just loud (that lit them all)
            for (int i = 0; i < 12; i++) top = max(top, bands[i]);
            float on = smoothstep(top * 0.8, top * 0.97, lvl) * step(0.05, top);
            if (p.y < -0.7) {
                bool black = p.y > -0.84 && ((x > 0.68 && w != 2.0 && w != 6.0) || (x < 0.32 && w != 0.0 && w != 3.0));
                return black ? vec3(0.04) : mix(vec3(0.8), col, on) * gap;
            }
            return col * on * step(p.y, -0.66) * gap;
        }",
    ),
    (
        "Halo",
        // the 12 bands as a mirrored ring, swirled by the feedback
        "#define DECAY 0.95
        vec2 warp(vec2 p) { return rot(p, 0.015 + mid * 0.02) * (0.985 - bass * 0.02); }
        vec3 scene(vec2 p) {
            float r = length(p);
            float x = abs(atan(p.y, p.x)) / 3.14159;
            float l = 0.005 / max(abs(r - 0.32 - band(x) * 0.45), 0.002) + 0.002 / max(abs(r - 0.3), 0.002);
            return mix(tint, hue(x * 0.6 + time * 0.05), 0.5) * l;
        }",
    ),
    (
        "Tunnel",
        "#define DECAY 0.0
        vec2 warp(vec2 p) { return p; }
        vec3 scene(vec2 p) {
            float r = length(p);
            float u = atan(p.y, p.x) / 6.28318 * 12.0;
            float z = 0.4 / max(r, 0.02) + drive;
            float grid = max(smoothstep(0.92, 1.0, abs(sin(u * 3.14159))), smoothstep(0.88, 1.0, abs(sin(z * 3.14159))));
            vec3 c = hue(z * 0.04 + time * 0.02) * grid * (0.35 + band(fract(u / 12.0 + 0.5)) * 1.6);
            return c * smoothstep(0.0, 0.6, r);
        }",
    ),
    (
        "Plasma",
        // the PSP's soft colour wash
        "#define DECAY 0.0
        vec2 warp(vec2 p) { return p; }
        vec3 scene(vec2 p) {
            float t = time * 0.5;
            float v = sin(p.x * 3.0 + t) + sin(p.y * 2.7 - t * 1.3) + sin((p.x + p.y) * 2.0 + t * 0.7)
                + sin(length(p * (2.0 + bass * 3.0)) - drive * 2.0);
            return mix(hue(v * 0.15 + t * 0.1), tint, 0.25) * (0.3 + mid * 0.8);
        }",
    ),
    (
        "Starfield",
        "#define DECAY 0.65
        vec2 warp(vec2 p) { return p * 0.985; }
        vec3 scene(vec2 p) {
            vec3 c = vec3(0.0);
            for (int i = 0; i < 4; i++) {
                float d = fract(float(i) * 0.25 + drive * 0.12);
                vec2 q = p * mix(18.0, 0.8, d) + float(i) * 7.31;
                vec2 f = fract(q) - 0.5;
                float h = fract(sin(dot(floor(q), vec2(127.1, 311.7))) * 43758.5453);
                vec2 o2 = vec2(h, fract(h * 7.13)) - 0.5;
                float s = smoothstep(0.07 * d + 0.01, 0.0, length(f - o2 * 0.6)) * step(0.55, h);
                c += mix(vec3(1.0), tint, h) * s * d * smoothstep(1.0, 0.85, d) * (0.7 + treb);
            }
            return c;
        }",
    ),
    (
        "Kaleidoscope",
        "#define DECAY 0.85
        vec2 warp(vec2 p) { return rot(p, -0.01) * 1.01; }
        vec3 scene(vec2 p) {
            float r = length(p);
            float a = mod(atan(p.y, p.x), 1.0472);
            a = abs(a - 0.5236);
            vec2 q = rot(vec2(cos(a), sin(a)) * r, drive * 0.2);
            float d = abs(sin(q.x * 8.0 + drive) * cos(q.y * 8.0 - drive * 0.7));
            return hue(r * 0.5 - drive * 0.05) * smoothstep(0.12 + mid * 0.2, 0.0, d) * (0.3 + band(fract(r * 0.8)));
        }",
    ),
];

const HEADER: &str = "
#ifdef GL_ES
precision highp float;
#endif
in vec2 v;
out vec4 o;
uniform vec2 res;
uniform float time, drive, bass, mid, treb;
uniform float bands[12];
uniform vec3 tint;
uniform sampler2D prev;
float band(float x) { float f = clamp(x, 0.0, 1.0) * 11.0; int i = int(f); return mix(bands[i], bands[min(i + 1, 11)], fract(f)); }
vec2 rot(vec2 p, float a) { float c = cos(a), s = sin(a); return vec2(c * p.x - s * p.y, s * p.x + c * p.y); }
vec3 hue(float h) { return 0.5 + 0.5 * cos(6.28318 * (h + vec3(0.0, 0.33, 0.67))); }
";

const MAIN: &str = "
void main() {
    vec2 asp = vec2(res.x / res.y, 1.0);
    vec2 p = (v - 0.5) * 2.0 * asp;
    vec3 fb = vec3(0.0);
    // the small subtraction lets 8-bit trails reach black instead of rounding back up forever
    if (DECAY > 0.0) fb = max(texture(prev, warp(p) / asp * 0.5 + 0.5).rgb * DECAY - 1.5 / 255.0, 0.0);
    // max, not +: a steady picture added to its own trails would build to 1 / (1 - DECAY) times its brightness
    o = vec4(max(fb, scene(p)), 1.0);
}";

const BLIT: &str = "void main() { o = vec4(texture(prev, v).rgb, 1.0); }";

const VERT: &str = "
out vec2 v;
void main() {
    v = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    gl_Position = vec4(v * 2.0 - 1.0, 0.0, 1.0);
}";

#[derive(Clone, Copy)]
struct Frame {
    time: f32,
    drive: f32,
    bands: [f32; 12],
    tint: [f32; 3],
}

struct Gpu {
    version: &'static str,
    progs: Vec<Option<glow::Program>>,
    blit: glow::Program,
    vao: glow::VertexArray,
    fbo: [glow::Framebuffer; 2],
    tex: [glow::Texture; 2],
    size: (i32, i32),
    cur: usize,
    /// A preset the driver would not compile.
    err: Option<String>,
}

pub struct Viz {
    pub preset: usize,
    gpu: Arc<Mutex<Option<Result<Gpu, String>>>>,
    t0: Instant,
    last: Instant,
    drive: f32,
}

impl Viz {
    pub fn new(preset: usize) -> Self {
        Self { preset, gpu: Arc::default(), t0: Instant::now(), last: Instant::now(), drive: 0.0 }
    }
}

impl Viz {
    pub fn name(&self) -> &'static str {
        PRESETS[self.preset % PRESETS.len()].0
    }

    pub fn next(&mut self) {
        self.preset = (self.preset + 1) % PRESETS.len();
    }

    /// The GL error, if the shaders could not be built (old GL, or a driver that rejects them).
    pub fn error(&self) -> Option<String> {
        match &*self.gpu.lock().unwrap() {
            Some(Err(e)) => Some(e.clone()),
            Some(Ok(g)) => g.err.clone(),
            None => None,
        }
    }

    pub fn paint(&mut self, ui: &mut Ui, rect: Rect, bands: &[f32; 12], tint: Color32) {
        let dt = self.last.elapsed().as_secs_f32().min(0.1);
        self.last = Instant::now();
        let bass = (bands[0] + bands[1] + bands[2]) / 3.0;
        // integrated here so a bass hit speeds things up without the jump `time * bass` would make
        self.drive += dt * (0.4 + bass * 2.2);
        let f = Frame {
            time: self.t0.elapsed().as_secs_f32() % 3600.0,
            drive: self.drive % 3600.0,
            bands: *bands,
            tint: [tint.r(), tint.g(), tint.b()].map(|c| c as f32 / 255.0),
        };
        let preset = self.preset % PRESETS.len();
        let gpu = self.gpu.clone();
        let cb = egui_glow::CallbackFn::new(move |info, painter| {
            let gl = painter.gl();
            let mut g = gpu.lock().unwrap();
            let g = g.get_or_insert_with(|| unsafe { Gpu::new(gl) });
            if let Ok(g) = g {
                let vp = info.viewport_in_pixels();
                unsafe { g.draw(gl, painter.intermediate_fbo(), (vp.left_px, vp.from_bottom_px, vp.width_px, vp.height_px), preset, &f) };
            }
        });
        ui.painter().add(egui::PaintCallback { rect, callback: Arc::new(cb) });
        // 30 a second, not the screen's 120: the shaders are the most power the app can use
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
    }
}

unsafe fn compile(gl: &glow::Context, version: &str, frag: &str) -> Result<glow::Program, String> {
    unsafe {
        let prog = gl.create_program()?;
        for (kind, src) in [(glow::VERTEX_SHADER, format!("{version}{VERT}")), (glow::FRAGMENT_SHADER, format!("{version}{HEADER}{frag}"))] {
            let s = gl.create_shader(kind)?;
            gl.shader_source(s, &src);
            gl.compile_shader(s);
            if !gl.get_shader_compile_status(s) {
                return Err(gl.get_shader_info_log(s));
            }
            gl.attach_shader(prog, s);
            gl.delete_shader(s);
        }
        gl.link_program(prog);
        if !gl.get_program_link_status(prog) {
            return Err(gl.get_program_info_log(prog));
        }
        Ok(prog)
    }
}

impl Gpu {
    unsafe fn new(gl: &glow::Context) -> Result<Self, String> {
        let sv = ShaderVersion::get(gl);
        // shortcut: needs GLSL 1.40 / ES 3.00 (gl_VertexID, texture()); every phone since ~2014 has it, older GL shows a note
        if !sv.is_new_shader_interface() {
            return Err(format!("OpenGL too old for the visualizer ({sv:?})"));
        }
        unsafe {
            let version = sv.version_declaration();
            let mk = || -> Result<(glow::Framebuffer, glow::Texture), String> { Ok((gl.create_framebuffer()?, gl.create_texture()?)) };
            let (a, b) = (mk()?, mk()?);
            Ok(Self {
                version,
                progs: vec![None; PRESETS.len()],
                blit: compile(gl, version, BLIT)?,
                vao: gl.create_vertex_array()?,
                fbo: [a.0, b.0],
                tex: [a.1, b.1],
                size: (0, 0),
                cur: 0,
                err: None,
            })
        }
    }

    unsafe fn draw(&mut self, gl: &glow::Context, screen: Option<glow::Framebuffer>, (x, y, w, h): (i32, i32, i32, i32), preset: usize, f: &Frame) {
        unsafe {
            if self.size != (w, h) {
                self.size = (w, h);
                for i in 0..2 {
                    gl.bind_texture(glow::TEXTURE_2D, Some(self.tex[i]));
                    let black = vec![0u8; (w * h * 4) as usize];
                    gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8 as i32, w, h, 0, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(Some(&black)));
                    for (k, v) in [(glow::TEXTURE_MIN_FILTER, glow::LINEAR), (glow::TEXTURE_MAG_FILTER, glow::LINEAR), (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE), (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE)] {
                        gl.tex_parameter_i32(glow::TEXTURE_2D, k, v as i32);
                    }
                    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbo[i]));
                    gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(self.tex[i]), 0);
                }
            }
            if self.progs[preset].is_none() {
                match compile(gl, self.version, &format!("{}{MAIN}", PRESETS[preset].1)) {
                    Ok(p) => self.progs[preset] = Some(p),
                    Err(e) => {
                        self.err = Some(format!("{}: {e}", PRESETS[preset].0));
                        gl.bind_framebuffer(glow::FRAMEBUFFER, screen);
                        return;
                    }
                }
            }
            let prog = self.progs[preset].unwrap();
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.bind_vertex_array(Some(self.vao));
            gl.active_texture(glow::TEXTURE0);

            // new frame into the other buffer, reading the last one
            let next = 1 - self.cur;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbo[next]));
            gl.viewport(0, 0, w, h);
            gl.use_program(Some(prog));
            let u = |n: &str| gl.get_uniform_location(prog, n);
            let b = &f.bands;
            gl.uniform_2_f32(u("res").as_ref(), w as f32, h as f32);
            gl.uniform_1_f32(u("time").as_ref(), f.time);
            gl.uniform_1_f32(u("drive").as_ref(), f.drive);
            gl.uniform_1_f32(u("bass").as_ref(), (b[0] + b[1] + b[2]) / 3.0);
            gl.uniform_1_f32(u("mid").as_ref(), b[4..8].iter().sum::<f32>() / 4.0);
            gl.uniform_1_f32(u("treb").as_ref(), b[8..].iter().sum::<f32>() / 4.0);
            gl.uniform_1_f32_slice(u("bands").as_ref(), b);
            gl.uniform_3_f32(u("tint").as_ref(), f.tint[0], f.tint[1], f.tint[2]);
            gl.uniform_1_i32(u("prev").as_ref(), 0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.tex[self.cur]));
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            self.cur = next;

            // then onto the screen
            gl.bind_framebuffer(glow::FRAMEBUFFER, screen);
            gl.viewport(x, y, w, h);
            gl.use_program(Some(self.blit));
            gl.uniform_1_i32(gl.get_uniform_location(self.blit, "prev").as_ref(), 0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.tex[self.cur]));
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
    }
}
