use std::sync::{Arc, Mutex};

use eframe::egui;
use eframe::glow::{self, HasContext};

use crate::model::{ColorMode, DecodedArtwork};

#[derive(Clone)]
pub struct BackdropUniforms {
    pub time: f32,
    pub resolution: [f32; 2],
    /// Normalized crosshair center in [0..1] (origin top-left) for soft radial glow.
    pub focus_uv: [f32; 2],
    pub focus_strength: f32,
    pub mood_rgb: [f32; 3],
    pub color_mode: ColorMode,
    pub blur_amount: f32,
    pub border_glow: f32,
    pub bass: f32,
    pub beat: f32,
    pub show_border: bool,
    pub lyrics_mode: bool,
    pub global_alpha: f32,
}

pub struct BackdropGl {
    program: glow::Program,
    vao: glow::VertexArray,
    tex_blur: glow::Texture,
    tex_sharp: glow::Texture,
    uploaded_url: String,
    has_texture: bool,
}

const VERT_SRC: &str = r#"#version 300 es
precision highp float;
const vec2 POS[3] = vec2[3](
    vec2(-1.0, -1.0),
    vec2( 3.0, -1.0),
    vec2(-1.0,  3.0)
);
out vec2 v_uv;
void main() {
    vec2 p = POS[gl_VertexID];
    v_uv = p * 0.5 + 0.5;
    v_uv.y = 1.0 - v_uv.y;
    gl_Position = vec4(p, 0.0, 1.0);
}
"#;

const FRAG_SRC: &str = r#"#version 300 es
precision highp float;

in vec2 v_uv;
out vec4 out_color;

uniform sampler2D u_tex_blur;
uniform sampler2D u_tex_sharp;
uniform float u_has_tex;
uniform float u_time;
uniform vec2 u_res;
uniform vec2 u_focus_uv;
uniform float u_focus_strength;
uniform vec3 u_mood;
uniform int u_mode; // 0=AlbumTint, 1=RawCover, 2=Crimson, 3=Monochrome, 4=HomeWallpaper
uniform float u_blur;
uniform float u_border_glow;
uniform float u_bass;
uniform float u_beat;
uniform float u_lyrics_mode;
uniform float u_global_alpha;

float sd_round_box(vec2 p, vec2 b, float r) {
    vec2 q = abs(p) - b + vec2(r);
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

vec2 cover_uv(vec2 uv, float zoom, vec2 drift) {
    float aspect = u_res.x / max(u_res.y, 1.0);
    vec2 c = (uv - 0.5) / zoom + drift;
    if (aspect > 1.0) {
        c.y /= aspect;
    } else {
        c.x *= aspect;
    }
    return clamp(c + 0.5, 0.0, 1.0);
}

float hash21(vec2 p) {
    p = fract(p * vec2(123.34, 456.21));
    p += dot(p, p + 45.32);
    return fract(p.x * p.y);
}

void main() {
    float ga = clamp(u_global_alpha, 0.0, 1.0);
    vec2 px = v_uv * u_res;
    vec2 half_res = u_res * 0.5;
    float inset = 2.0;
    float radius = min(26.0, min(u_res.x, u_res.y) * 0.032);
    float sd = sd_round_box(px - half_res, half_res - vec2(inset), radius);
    float dist_edge = abs(sd);
    float pulse = 0.88 + u_bass * 0.16 + u_beat * 0.18;
    float stage_dim = mix(0.62, 1.0, u_lyrics_mode);
    float border_alpha = 0.0;
    if (u_border_glow > 0.01) {
        float core = 1.0 - smoothstep(0.42, 1.45, dist_edge);
        float glow_tight = exp(-dist_edge * 0.28) * 0.44;
        float glow_wide = exp(-dist_edge * 0.056) * 0.20;
        border_alpha = clamp((core * 0.94 + glow_tight + glow_wide) * u_border_glow * pulse * stage_dim, 0.0, 1.0);
    }

    // Mode 4: Transparent over the live home-screen wallpaper (silky readability veil + moonlight halo + etched border).
    if (u_mode == 4) {
        vec2 pc = (v_uv - 0.5) * vec2(u_res.x / max(u_res.y, 1.0), 1.0);
        float center_mask = exp(-dot(pc * vec2(0.85, 1.35), pc * vec2(0.85, 1.35)) * 1.1);
        float veil = (0.10 + 0.30 * clamp(u_blur, 0.0, 1.0)) * (0.62 + 0.58 * center_mask) * mix(0.75, 1.0, u_lyrics_mode);
        float edge_dim = smoothstep(0.46, 1.24, length(pc)) * 0.20;
        float dither = (hash21(gl_FragCoord.xy + fract(u_time) * 97.0) - 0.5) * 0.008;
        float base_a = clamp(veil + edge_dim + dither, 0.0, 0.64);
        vec3 base_rgb = vec3(0.012, 0.014, 0.024);

        // Two-tier moonlight glow tracking the active word's crosshair reticle.
        float halo = 0.0;
        if (u_focus_strength > 0.001) {
            vec2 fp = (v_uv - u_focus_uv) * vec2(u_res.x / max(u_res.y, 1.0), 1.0);
            float fd2 = dot(fp, fp);
            float h_core = exp(-fd2 * 30.0) * 0.115;
            float h_wash = exp(-fd2 * 7.5) * 0.045;
            halo = (h_core + h_wash) * u_focus_strength * (0.85 + u_bass * 0.28);
        }

        // Composite diffused white border & halo over dark dimming veil (premultiplied RGBA).
        float white_a = clamp(border_alpha + halo * (1.0 - border_alpha), 0.0, 1.0);
        float out_a = clamp(white_a + base_a * (1.0 - white_a), 0.0, 1.0) * ga;
        vec3 out_premul = (vec3(0.985, 0.99, 1.0) * white_a + base_rgb * base_a * (1.0 - white_a)) * ga;
        out_color = vec4(clamp(out_premul, 0.0, 1.0), clamp(out_a, 0.0, 1.0));
        return;
    }

    float zoom = 1.08 + u_bass * 0.045 + 0.025 * sin(u_time * 0.22);
    vec2 drift = vec2(sin(u_time * 0.14) * 0.022, cos(u_time * 0.11) * 0.018);
    vec2 uv_art = cover_uv(v_uv, zoom, drift);

    // Base mood color field (matching the luscious crimson/obsidian wash in the video).
    vec2 p_centered = (v_uv - 0.5) * vec2(u_res.x / max(u_res.y, 1.0), 1.0);
    float d_glow1 = length(v_uv - vec2(0.62 + 0.08 * sin(u_time * 0.19), 0.42 + 0.06 * cos(u_time * 0.16)));
    float d_glow2 = length(v_uv - vec2(0.28 + 0.06 * cos(u_time * 0.15), 0.78));
    float field = clamp(1.0 - d_glow1 * 1.15, 0.0, 1.0);
    float field2 = clamp(1.0 - d_glow2 * 1.25, 0.0, 1.0);

    vec3 col;
    if (u_has_tex > 0.5) {
        vec3 blurred = texture(u_tex_blur, uv_art).rgb;
        vec3 sharp = texture(u_tex_sharp, uv_art).rgb;
        vec3 art = mix(sharp, blurred, clamp(u_blur, 0.0, 1.0));

        float lum = dot(art, vec3(0.2126, 0.7152, 0.0722));
        if (u_mode == 0) {
            // Album Tint: rich saturated mood wash blended smoothly with blurred cover photo.
            vec3 wash = mix(u_mood * 0.12, u_mood * 1.38, smoothstep(0.05, 0.92, field * 0.78 + lum * 0.48));
            float photo_mix = mix(0.26, 0.50, u_lyrics_mode);
            col = mix(wash, art * (0.48 + u_mood * 0.95), photo_mix);
            col += u_mood * (field2 * 0.24 + u_beat * 0.10);
        } else if (u_mode == 1) {
            // Raw Cover: crisp moody album photo behind lyrics.
            col = art * mix(0.56, 0.68, u_lyrics_mode);
            col = mix(col, col * vec3(1.05, 0.98, 1.0), 0.2);
        } else if (u_mode == 2) {
            // Crimson: always iconic deep red Careless Whisper look from the clip.
            vec3 red_dark = vec3(0.09, 0.008, 0.014);
            vec3 red_mid  = vec3(0.58, 0.018, 0.030);
            vec3 red_hi   = vec3(0.88, 0.09, 0.10);
            vec3 graded = mix(red_dark, red_mid, smoothstep(0.04, 0.58, lum));
            graded = mix(graded, red_hi, smoothstep(0.55, 0.98, lum));
            col = mix(graded, mix(red_dark, red_mid, field * 0.85 + field2 * 0.35), 0.36);
        } else {
            // Monochrome: sleek obsidian-silver matching user's theme.
            float m = smoothstep(0.04, 0.96, lum);
            vec3 base_m = vec3(m * 0.62 + field * 0.09);
            col = base_m * vec3(0.96, 0.98, 1.02) + vec3(0.02, 0.02, 0.028);
        }
    } else {
        vec3 base = (u_mode == 3) ? vec3(0.14, 0.14, 0.16) : u_mood;
        col = base * (0.14 + field * 0.92 + field2 * 0.32 + u_beat * 0.08);
    }

    // Soft moody vignette framing the edges like a darkroom display.
    float vig = 1.0 - smoothstep(0.45, 1.28, length(p_centered * vec2(0.85, 1.05)));
    col *= mix(0.48, 1.0, vig);

    // Subtle dark scrim on left side during lyrics for crisp contrast.
    col *= 1.0 - 0.16 * smoothstep(0.6, 0.0, v_uv.x) * u_lyrics_mode;

    // Gentle luminous bloom right behind the active word's crosshair reticle.
    if (u_focus_strength > 0.001) {
        vec2 fp = (v_uv - u_focus_uv) * vec2(u_res.x / max(u_res.y, 1.0), 1.0);
        float fd = length(fp);
        float halo = exp(-fd * fd * 28.0) * 0.22 * u_focus_strength;
        col += vec3(1.0) * halo * (0.85 + u_bass * 0.35);
    }

    // Subtle audio-reactive ambient breath.
    col *= 1.0 + u_bass * 0.08 + u_beat * 0.06;

    // Tiny film grain to eliminate 8-bit gradient banding.
    float grain = (hash21(gl_FragCoord.xy + fract(u_time) * 100.0) - 0.5) * 0.018;
    col += grain;

    // Signature crisp glowing white rounded screen-edge border (matches reference video!).
    if (u_border_glow > 0.01) {
        float outside = smoothstep(0.0, 2.5, sd);
        col = mix(col, vec3(0.0), outside * 0.88);
        col = mix(col, vec3(1.0), border_alpha);
    }

    out_color = vec4(clamp(col, 0.0, 1.0) * ga, ga);
}
"#;

impl BackdropGl {
    pub fn new(gl: &glow::Context) -> Self {
        unsafe {
            let program = compile_program(gl, VERT_SRC, FRAG_SRC);
            let vao = gl.create_vertex_array().expect("create_vertex_array");
            let tex_blur = create_rgba_tex(gl);
            let tex_sharp = create_rgba_tex(gl);
            Self {
                program,
                vao,
                tex_blur,
                tex_sharp,
                uploaded_url: String::new(),
                has_texture: false,
            }
        }
    }

    pub fn sync_artwork(&mut self, gl: &glow::Context, art: Option<&DecodedArtwork>) {
        let Some(art) = art else {
            self.has_texture = false;
            self.uploaded_url.clear();
            return;
        };
        if self.uploaded_url == art.art_url && self.has_texture {
            return;
        }
        unsafe {
            upload_rgba(gl, self.tex_blur, art.blur_w, art.blur_h, &art.blur_rgba);
            upload_rgba(gl, self.tex_sharp, art.crisp_w, art.crisp_h, &art.crisp_rgba);
        }
        self.uploaded_url = art.art_url.clone();
        self.has_texture = true;
    }

    pub fn paint(&self, gl: &glow::Context, u: &BackdropUniforms) {
        unsafe {
            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::CULL_FACE);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));

            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.tex_blur));
            uniform_i32(gl, self.program, "u_tex_blur", 0);

            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.tex_sharp));
            uniform_i32(gl, self.program, "u_tex_sharp", 1);

            uniform_f32(gl, self.program, "u_has_tex", if self.has_texture { 1.0 } else { 0.0 });
            uniform_f32(gl, self.program, "u_time", u.time);
            uniform_vec2(gl, self.program, "u_res", u.resolution);
            uniform_vec2(gl, self.program, "u_focus_uv", u.focus_uv);
            uniform_f32(gl, self.program, "u_focus_strength", u.focus_strength);
            uniform_vec3(gl, self.program, "u_mood", u.mood_rgb);
            uniform_i32(
                gl,
                self.program,
                "u_mode",
                match u.color_mode {
                    ColorMode::AlbumTint => 0,
                    ColorMode::RawCover => 1,
                    ColorMode::Crimson => 2,
                    ColorMode::Monochrome => 3,
                    ColorMode::HomeWallpaper => 4,
                },
            );
            uniform_f32(gl, self.program, "u_blur", u.blur_amount);
            uniform_f32(
                gl,
                self.program,
                "u_border_glow",
                if u.show_border { u.border_glow } else { 0.0 },
            );
            uniform_f32(gl, self.program, "u_bass", u.bass);
            uniform_f32(gl, self.program, "u_beat", u.beat);
            uniform_f32(gl, self.program, "u_lyrics_mode", if u.lyrics_mode { 1.0 } else { 0.0 });
            uniform_f32(gl, self.program, "u_global_alpha", u.global_alpha);

            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.bind_vertex_array(None);
            gl.use_program(None);
        }
    }
}

pub fn make_paint_callback(
    rect: egui::Rect,
    gl_state: Arc<Mutex<BackdropGl>>,
    pending_art: Option<Arc<DecodedArtwork>>,
    uniforms: BackdropUniforms,
) -> egui::PaintCallback {
    egui::PaintCallback {
        rect,
        callback: Arc::new(eframe::egui_glow::CallbackFn::new(move |_info, painter| {
            let gl = painter.gl();
            if let Ok(mut state) = gl_state.lock() {
                if let Some(ref art) = pending_art {
                    state.sync_artwork(gl, Some(art));
                }
                state.paint(gl, &uniforms);
            }
        })),
    }
}

unsafe fn create_rgba_tex(gl: &glow::Context) -> glow::Texture {
    let tex = gl.create_texture().expect("create_texture");
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
    tex
}

unsafe fn upload_rgba(gl: &glow::Context, tex: glow::Texture, w: u32, h: u32, data: &[u8]) {
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        glow::RGBA8 as i32,
        w as i32,
        h as i32,
        0,
        glow::RGBA,
        glow::UNSIGNED_BYTE,
        glow::PixelUnpackData::Slice(Some(data)),
    );
}

unsafe fn compile_program(gl: &glow::Context, vert: &str, frag: &str) -> glow::Program {
    let program = gl.create_program().expect("create_program");
    let vs = compile_shader(gl, glow::VERTEX_SHADER, vert);
    let fs = compile_shader(gl, glow::FRAGMENT_SHADER, frag);
    gl.attach_shader(program, vs);
    gl.attach_shader(program, fs);
    gl.link_program(program);
    if !gl.get_program_link_status(program) {
        eprintln!("constella shader link error: {}", gl.get_program_info_log(program));
    }
    gl.delete_shader(vs);
    gl.delete_shader(fs);
    program
}

unsafe fn compile_shader(gl: &glow::Context, kind: u32, src: &str) -> glow::Shader {
    let shader = gl.create_shader(kind).expect("create_shader");
    gl.shader_source(shader, src);
    gl.compile_shader(shader);
    if !gl.get_shader_compile_status(shader) {
        eprintln!("constella shader compile error: {}", gl.get_shader_info_log(shader));
    }
    shader
}

unsafe fn uniform_f32(gl: &glow::Context, prog: glow::Program, name: &str, v: f32) {
    if let Some(loc) = gl.get_uniform_location(prog, name) {
        gl.uniform_1_f32(Some(&loc), v);
    }
}

unsafe fn uniform_i32(gl: &glow::Context, prog: glow::Program, name: &str, v: i32) {
    if let Some(loc) = gl.get_uniform_location(prog, name) {
        gl.uniform_1_i32(Some(&loc), v);
    }
}

unsafe fn uniform_vec2(gl: &glow::Context, prog: glow::Program, name: &str, v: [f32; 2]) {
    if let Some(loc) = gl.get_uniform_location(prog, name) {
        gl.uniform_2_f32(Some(&loc), v[0], v[1]);
    }
}

unsafe fn uniform_vec3(gl: &glow::Context, prog: glow::Program, name: &str, v: [f32; 3]) {
    if let Some(loc) = gl.get_uniform_location(prog, name) {
        gl.uniform_3_f32(Some(&loc), v[0], v[1], v[2]);
    }
}
