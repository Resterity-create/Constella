use std::ffi::c_void;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use eframe::glow::{self, HasContext};
use khronos_egl as egl;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_layer, delegate_output, delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_output, wl_surface},
    Connection, Proxy, QueueHandle,
};
use wayland_sys::egl::{wayland_egl_handle, wl_egl_window};

use crate::app::ConstellaApp;
use crate::niri::NiriWatcher;
use crate::shader::BackdropGl;

struct LayerState {
    registry_state: RegistryState,
    output_state: OutputState,
    width: u32,
    height: u32,
    configured: bool,
    resized: bool,
    exit: bool,
}

impl CompositorHandler for LayerState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for LayerState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for LayerState {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let new_w = if configure.new_size.0 > 0 {
            configure.new_size.0
        } else {
            self.width
        };
        let new_h = if configure.new_size.1 > 0 {
            configure.new_size.1
        } else {
            self.height
        };
        if new_w != self.width || new_h != self.height {
            self.width = new_w;
            self.height = new_h;
            self.resized = true;
        }
        self.configured = true;
    }
}

impl ProvidesRegistryState for LayerState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

delegate_compositor!(LayerState);
delegate_output!(LayerState);
delegate_layer!(LayerState);
delegate_registry!(LayerState);

struct EglCtx {
    inst: egl::DynamicInstance<egl::EGL1_4>,
    display: egl::Display,
    surface: egl::Surface,
    context: egl::Context,
    wl_egl: *mut wl_egl_window,
}

impl EglCtx {
    fn new(conn: &Connection, wl_surface: &wl_surface::WlSurface, w: u32, h: u32) -> Self {
        let lib = unsafe {
            libloading::Library::new("libEGL.so.1")
                .or_else(|_| libloading::Library::new("libEGL.so"))
                .expect("failed to load libEGL.so.1")
        };
        let inst = unsafe { egl::DynamicInstance::<egl::EGL1_4>::load_required_from(lib) }
            .expect("failed to load EGL symbols");

        let wl_display_ptr = conn.backend().display_ptr() as egl::NativeDisplayType;
        let display = unsafe { inst.get_display(wl_display_ptr) }.expect("eglGetDisplay failed");
        inst.initialize(display).expect("eglInitialize failed");
        inst.bind_api(egl::OPENGL_API).expect("eglBindAPI failed");

        let attribs = [
            egl::SURFACE_TYPE,
            egl::WINDOW_BIT,
            egl::RENDERABLE_TYPE,
            egl::OPENGL_BIT,
            egl::RED_SIZE,
            8,
            egl::GREEN_SIZE,
            8,
            egl::BLUE_SIZE,
            8,
            egl::ALPHA_SIZE,
            8,
            egl::NONE,
        ];
        let config = inst
            .choose_first_config(display, &attribs)
            .expect("choose_first_config failed")
            .expect("no suitable RGBA8 EGL config");

        let ctx_attribs = [
            egl::CONTEXT_CLIENT_VERSION,
            3,
            egl::NONE,
        ];
        let context = inst
            .create_context(display, config, None, &ctx_attribs)
            .or_else(|_| inst.create_context(display, config, None, &[egl::NONE]))
            .expect("eglCreateContext failed");

        let wl_surf_ptr = wl_surface.id().as_ptr() as *mut wayland_sys::client::wl_proxy;
        let wl_egl = unsafe { (wayland_egl_handle().wl_egl_window_create)(wl_surf_ptr, w as i32, h as i32) };
        assert!(!wl_egl.is_null(), "wl_egl_window_create returned null");

        let surface = unsafe { inst.create_window_surface(display, config, wl_egl as egl::NativeWindowType, None) }
            .expect("eglCreateWindowSurface failed");

        inst.make_current(display, Some(surface), Some(surface), Some(context))
            .expect("eglMakeCurrent failed");
        let _ = inst.swap_interval(display, 1);

        Self {
            inst,
            display,
            surface,
            context,
            wl_egl,
        }
    }

    fn resize(&self, w: u32, h: u32) {
        unsafe {
            (wayland_egl_handle().wl_egl_window_resize)(self.wl_egl, w as i32, h as i32, 0, 0);
        }
    }

    fn swap(&self) {
        let _ = self.inst.swap_buffers(self.display, self.surface);
    }

    fn proc_addr(&self, name: &str) -> *const c_void {
        self.inst
            .get_proc_address(name)
            .map(|p| p as *const c_void)
            .unwrap_or(std::ptr::null())
    }
}

impl Drop for EglCtx {
    fn drop(&mut self) {
        let _ = self.inst.make_current(self.display, None, None, None);
        let _ = self.inst.destroy_surface(self.display, self.surface);
        let _ = self.inst.destroy_context(self.display, self.context);
        let _ = self.inst.terminate(self.display);
        unsafe {
            (wayland_egl_handle().wl_egl_window_destroy)(self.wl_egl);
        }
    }
}

pub fn run_wallpaper(demo_mode: bool) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("Wayland connect failed: {e}"))?;
    let (globals, mut event_queue) =
        registry_queue_init(&conn).map_err(|e| format!("Wayland registry init failed: {e}"))?;
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh)
        .map_err(|e| format!("wl_compositor unavailable: {e}"))?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .map_err(|e| format!("zwlr_layer_shell_v1 unavailable: {e}"))?;
    let output_state = OutputState::new(&globals, &qh);
    let registry_state = RegistryState::new(&globals);

    let wl_surface = compositor.create_surface(&qh);
    // Make entire wallpaper surface click-through so desktop/DMS never gets blocked.
    if let Ok(empty_region) = Region::new(&compositor) {
        wl_surface.set_input_region(Some(empty_region.wl_region()));
    }
    wl_surface.set_opaque_region(None);

    let layer = layer_shell.create_layer_surface(
        &qh,
        wl_surface.clone(),
        Layer::Bottom,
        Some("constella:wallpaper"),
        None,
    );
    // Anchor to all 4 edges so it covers the entire home screen above the wallpaper and below all windows.
    layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.set_size(0, 0);
    wl_surface.commit();

    let mut state = LayerState {
        registry_state,
        output_state,
        width: 1920,
        height: 1080,
        configured: false,
        resized: false,
        exit: false,
    };

    for _ in 0..8 {
        event_queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland roundtrip failed: {e}"))?;
        if state.configured {
            break;
        }
    }

    let egl = EglCtx::new(&conn, layer.wl_surface(), state.width, state.height);
    let gl = Arc::new(unsafe { glow::Context::from_loader_function(|s| egl.proc_addr(s)) });
    let mut backdrop_gl = BackdropGl::new(&gl);
    let mut egui_painter = eframe::egui_glow::Painter::new(Arc::clone(&gl), "", None, false)
        .map_err(|e| format!("egui_glow init failed: {e}"))?;

    let egui_ctx = egui::Context::default();
    let mut app = ConstellaApp::new_headless(&egui_ctx, true);
    if demo_mode {
        app.enable_demo();
    }
    let niri = NiriWatcher::start();

    let mut global_alpha = 0.0f32;
    let mut cleared_while_hidden = false;
    let mut last_tick = Instant::now();
    let target_frame = Duration::from_millis(14); // paced by swap_interval(1) to locked 60 Hz with zero judder
    let idle_sleep = Duration::from_millis(90); // ~11 Hz poll, ~0% CPU while hidden

    while !state.exit {
        let _ = event_queue.dispatch_pending(&mut state);
        let _ = conn.flush();
        if state.resized {
            state.resized = false;
            egl.resize(state.width, state.height);
        }

        let now_inst = Instant::now();
        let dt = now_inst.duration_since(last_tick).as_secs_f32().clamp(0.001, 0.1);
        last_tick = now_inst;

        app.poll_background(&egui_ctx);
        let spotify_playing = app.is_active_for_wallpaper();
        let home_empty = niri.is_home_empty();
        let want_visible = spotify_playing && home_empty;

        // Instant-feel fade: hides fast (~70 ms) when opening any app, blooms smoothly (~150 ms) on home screen.
        let speed = if want_visible { 6.5 } else { 14.0 };
        let target_a = if want_visible { 1.0 } else { 0.0 };
        global_alpha += (target_a - global_alpha) * (dt * speed).min(1.0);
        if (target_a - global_alpha).abs() < 0.005 {
            global_alpha = target_a;
        }

        if global_alpha <= 0.004 {
            // Draw transparent buffer exactly once, then sleep cheaply while staying warm in RAM/GPU.
            if !cleared_while_hidden {
                unsafe {
                    gl.viewport(0, 0, state.width as i32, state.height as i32);
                    gl.clear_color(0.0, 0.0, 0.0, 0.0);
                    gl.clear(glow::COLOR_BUFFER_BIT);
                }
                egl.swap();
                cleared_while_hidden = true;
            }
            thread::sleep(idle_sleep);
            continue;
        }

        cleared_while_hidden = false;

        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(state.width as f32, state.height as f32),
            )),
            time: Some(app.elapsed_sec()),
            ..Default::default()
        };

        let mut uniforms_opt = None;
        let mut pending_art = None;
        let full_output = egui_ctx.run(raw_input, |ctx| {
            let (u, art) = app.render_wallpaper_overlay(ctx, global_alpha);
            uniforms_opt = Some(u);
            pending_art = art;
        });

        unsafe {
            gl.viewport(0, 0, state.width as i32, state.height as i32);
            gl.clear_color(0.0, 0.0, 0.0, 0.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.disable(glow::BLEND);
        }

        if let Some(ref art) = pending_art {
            backdrop_gl.sync_artwork(&gl, Some(art));
        }
        if let Some(ref u) = uniforms_opt {
            backdrop_gl.paint(&gl, u);
        }

        let ppp = egui_ctx.pixels_per_point();
        let primitives = egui_ctx.tessellate(full_output.shapes, ppp);
        egui_painter.paint_and_update_textures(
            [state.width, state.height],
            ppp,
            &primitives,
            &full_output.textures_delta,
        );

        egl.swap();

        let spent = now_inst.elapsed();
        if spent < target_frame {
            thread::sleep(target_frame - spent);
        }
    }

    egui_painter.destroy();
    Ok(())
}
