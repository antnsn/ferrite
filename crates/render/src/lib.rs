//! GPU renderer for [`ferrite_ui::scene::Scene`]: instanced SDF rectangles
//! plus glyph-atlas text, on wgpu (Direct3D 12, Metal or Vulkan).
//!
//! The native shell of each platform owns the window; it hands us the raw
//! window handle and calls [`Canvas::render`] whenever the view is dirty.
//! Nothing is drawn while the window is idle.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;

use ferrite_ui::scene::{Align, Caret, Edited, Font, Quad, Rect, Rgba, Scene, Text};
use glyphon::{
    Attrs, Buffer, Cache, Color, Family, FontSystem, Metrics, Resolution,
    Shaping, SwashCache, TextArea, TextAtlas, TextBounds, TextRenderer, Viewport, Weight, Wrap,
};
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};

const SHADER: &str = r#"
struct Inst {
    @location(0) rect: vec4<f32>,
    @location(1) color: vec4<f32>,
    @location(2) border_color: vec4<f32>,
    // corner radius, border width, target width, target height
    @location(3) params: vec4<f32>,
};

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) local: vec2<f32>,
    // Not `half`: that is a type name in the Metal Shading Language.
    @location(1) half_size: vec2<f32>,
    @location(2) color: vec4<f32>,
    @location(3) border_color: vec4<f32>,
    @location(4) rb: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32, i: Inst) -> VOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0),
    );
    let c = corners[vi];
    // Grow the quad by a pixel so the anti-aliased edge is not cut off.
    let grow = (c * 2.0 - 1.0) * 1.0;
    let p = i.rect.xy + c * i.rect.zw + grow;
    var out: VOut;
    out.pos = vec4<f32>(p.x / i.params.z * 2.0 - 1.0, 1.0 - p.y / i.params.w * 2.0, 0.0, 1.0);
    out.local = (c - 0.5) * i.rect.zw + grow;
    out.half_size = i.rect.zw * 0.5;
    out.color = i.color;
    out.border_color = i.border_color;
    out.rb = i.params.xy;
    return out;
}

@fragment
fn fs(in: VOut) -> @location(0) vec4<f32> {
    let r = min(in.rb.x, min(in.half_size.x, in.half_size.y));
    let q = abs(in.local) - in.half_size + vec2<f32>(r);
    let d = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
    let coverage = 1.0 - smoothstep(-0.5, 0.5, d);
    var col = in.color;
    if (in.rb.y > 0.0) {
        col = mix(col, in.border_color, smoothstep(-0.5, 0.5, d + in.rb.y));
    }
    // Colors arrive premultiplied.
    return col * coverage;
}
"#;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Instance {
    rect: [f32; 4],
    color: [f32; 4],
    border_color: [f32; 4],
    params: [f32; 4],
}

/// sRGB bytes to premultiplied floats. The target is deliberately *not* an
/// sRGB texture: blending then happens in gamma space, exactly like CSS and
/// native toolkits, so translucent overlays look the way they were designed.
fn premultiplied(c: Rgba) -> [f32; 4] {
    let a = c.3 as f32 / 255.0;
    [c.0 as f32 / 255.0 * a, c.1 as f32 / 255.0 * a, c.2 as f32 / 255.0 * a, a]
}

enum Target {
    Window { surface: wgpu::Surface<'static>, config: wgpu::SurfaceConfiguration },
    Offscreen { texture: wgpu::Texture },
}

struct CachedText {
    buffer: Buffer,
    /// Shaped width in physical pixels.
    width: f32,
    last_used: u64,
}

pub struct Canvas {
    device: wgpu::Device,
    queue: wgpu::Queue,
    target: Target,
    width: u32,
    height: u32,

    pipeline: wgpu::RenderPipeline,
    instances: wgpu::Buffer,
    instance_capacity: usize,
    scratch: Vec<Instance>,

    fonts: FontSystem,
    /// The weight `Font::Semibold` is drawn in.
    semibold: Weight,
    swash: SwashCache,
    atlas: TextAtlas,
    viewport: Viewport,
    text: TextRenderer,
    /// Text of the scene's overlay layer, drawn above the overlay's quads.
    overlay_text: TextRenderer,
    /// Shaped lines, keyed by everything that affects shaping, so steady
    /// frames do no text layout at all.
    shaped: HashMap<u64, CachedText>,
    frame: u64,

    /// What the last frame found out about the text being edited.
    edited: Option<Edited>,
    /// How far the text being edited is scrolled to the left, in physical
    /// pixels, and which field that is about.
    edit_scroll: f32,
    edit_field: u64,
}

#[cfg(target_os = "windows")]
const UI_FAMILY: &str = "Segoe UI";
#[cfg(target_os = "macos")]
const UI_FAMILY: &str = "Helvetica Neue";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const UI_FAMILY: &str = "Cantarell";

/// The icons the UI draws, the same on every platform: a subset of Fluent
/// System Icons at the code points `ferrite_ui` uses. `fonts/subset.py`
/// builds it.
const ICON_FONT: &[u8] = include_bytes!("../fonts/ferrite-icons.ttf");
const ICON_FAMILY: &str = "Ferrite Icons";

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl Canvas {
    /// Render into a native window.
    ///
    /// # Safety
    /// The window (and display) behind the handles must outlive the canvas.
    pub unsafe fn for_window(
        window: RawWindowHandle,
        display: RawDisplayHandle,
        width: u32,
        height: u32,
    ) -> Result<Canvas, String> {
        let mut last_error = String::from("no graphics backend available");
        for backends in backend_preference() {
            let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor { backends, ..Default::default() });
            let surface = unsafe {
                instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle: display,
                    raw_window_handle: window,
                })
            };
            let surface = match surface {
                Ok(s) => s,
                Err(e) => {
                    last_error = err(e);
                    continue;
                }
            };
            let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                // An integrated GPU is plenty and keeps laptops cool.
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            }));
            let adapter = match adapter {
                Ok(a) => a,
                Err(e) => {
                    last_error = err(e);
                    continue;
                }
            };
            let (device, queue) = match pollster::block_on(adapter.request_device(&device_descriptor(&adapter))) {
                Ok(dq) => dq,
                Err(e) => {
                    last_error = err(e);
                    continue;
                }
            };

            let caps = surface.get_capabilities(&adapter);
            let Some(format) =
                caps.formats.iter().copied().find(|f| !f.is_srgb()).or(caps.formats.first().copied())
            else {
                continue;
            };
            let Some(mut config) = surface.get_default_config(&adapter, width.max(1), height.max(1)) else {
                continue;
            };
            config.format = format;
            config.present_mode = wgpu::PresentMode::AutoVsync;
            surface.configure(&device, &config);
            let (width, height) = (config.width, config.height);
            return Ok(Self::build(device, queue, Target::Window { surface, config }, format, width, height));
        }
        Err(last_error)
    }

    /// Render into a texture; used for snapshots and tests.
    pub fn offscreen(width: u32, height: u32) -> Result<Canvas, String> {
        let mut last_error = String::from("no graphics backend available");
        for backends in backend_preference() {
            let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor { backends, ..Default::default() });
            let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                ..Default::default()
            }));
            let adapter = match adapter {
                Ok(a) => a,
                Err(e) => {
                    last_error = err(e);
                    continue;
                }
            };
            let Ok((device, queue)) = pollster::block_on(adapter.request_device(&device_descriptor(&adapter))) else {
                continue;
            };
            let format = wgpu::TextureFormat::Rgba8Unorm;
            let texture = Self::offscreen_texture(&device, format, width, height);
            return Ok(Self::build(device, queue, Target::Offscreen { texture }, format, width, height));
        }
        Err(last_error)
    }

    fn offscreen_texture(device: &wgpu::Device, format: wgpu::TextureFormat, width: u32, height: u32) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("ferrite offscreen"),
            size: wgpu::Extent3d { width: width.max(1), height: height.max(1), depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    }

    fn build(
        device: wgpu::Device,
        queue: wgpu::Queue,
        target: Target,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) -> Canvas {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("ferrite quads"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let attributes = wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4];
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("ferrite quads"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: size_of::<Instance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &attributes,
                }],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });
        let instance_capacity = 1024;
        let instances = Self::instance_buffer(&device, instance_capacity);

        let mut fonts = FontSystem::new();
        fonts.db_mut().load_font_data(ICON_FONT.to_vec());
        let semibold = semibold_weight(&fonts);
        let cache = Cache::new(&device);
        let viewport = Viewport::new(&device, &cache);
        let mut atlas = TextAtlas::with_color_mode(&device, &queue, &cache, format, glyphon::ColorMode::Web);
        let text = TextRenderer::new(&mut atlas, &device, wgpu::MultisampleState::default(), None);
        let overlay_text = TextRenderer::new(&mut atlas, &device, wgpu::MultisampleState::default(), None);

        Canvas {
            device,
            queue,
            target,
            width,
            height,
            pipeline,
            instances,
            instance_capacity,
            scratch: Vec::new(),
            fonts,
            semibold,
            swash: SwashCache::new(),
            atlas,
            viewport,
            text,
            overlay_text,
            shaped: HashMap::new(),
            frame: 0,
            edited: None,
            edit_scroll: 0.0,
            edit_field: 0,
        }
    }

    fn instance_buffer(device: &wgpu::Device, capacity: usize) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ferrite quad instances"),
            size: (capacity * size_of::<Instance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// New size in physical pixels.
    pub fn resize(&mut self, width: u32, height: u32) {
        let (width, height) = (width.max(1), height.max(1));
        if (width, height) == (self.width, self.height) {
            return;
        }
        self.width = width;
        self.height = height;
        match &mut self.target {
            Target::Window { surface, config } => {
                config.width = width;
                config.height = height;
                surface.configure(&self.device, config);
            }
            Target::Offscreen { texture } => {
                *texture = Self::offscreen_texture(&self.device, texture.format(), width, height);
            }
        }
    }

    fn text_key(t: &Text, scale: f32) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        t.text.hash(&mut h);
        t.font.hash(&mut h);
        // Alignment is applied at draw time, so it is not part of the key.
        ((t.size * scale * 64.0) as u32).hash(&mut h);
        ((t.rect.w * scale) as u32).hash(&mut h);
        // A text being edited is shaped whole, not cut to its width.
        t.caret.is_some().hash(&mut h);
        h.finish()
    }

    /// What the last [`Canvas::render`] found out about the text being
    /// edited, if the scene had one: hand it to `View::edited`.
    pub fn edited(&self) -> Option<Edited> {
        self.edited
    }

    /// Place a text being edited: scroll it so the caret is in view, add
    /// the selection and the caret to `quads`, and find the character under
    /// the pointer if the view asked. Returns the left edge to draw the
    /// text at, in physical pixels.
    fn place_edit(&mut self, t: &Text, caret: &Caret, key: u64, scale: f32, quads: &mut Vec<Quad>) -> f32 {
        let CachedText { buffer, width, .. } = &self.shaped[&key];
        let width = *width;
        // (byte offset, x, width) of each glyph, left to right.
        let glyphs: Vec<(usize, f32, f32)> =
            buffer.layout_runs().next().map(|run| run.glyphs.iter().map(|g| (g.start, g.x, g.w)).collect()).unwrap_or_default();
        let line_height = buffer.metrics().line_height;
        let x_of = |at: usize| glyphs.iter().find(|g| g.0 >= at).map_or(width, |g| g.1);

        // Room for the caret itself after the last character.
        let pad = (2.0 * scale).ceil();
        let room = (t.rect.w * scale - pad).max(0.0);
        let field = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (t.rect.x.to_bits(), t.rect.y.to_bits(), t.rect.w.to_bits()).hash(&mut h);
            h.finish()
        };
        if field != self.edit_field {
            (self.edit_field, self.edit_scroll) = (field, 0.0);
        }
        let caret_x = x_of(caret.at);
        let (offset, scroll) = if width <= room {
            let free = room - width;
            let offset = match t.align {
                Align::Left => 0.0,
                Align::Center => free / 2.0,
                Align::Right => free,
            };
            (offset, 0.0)
        } else {
            // Scroll no further than it takes to bring the caret in.
            let mut scroll = self.edit_scroll.clamp(0.0, width - room);
            if caret_x - scroll > room {
                scroll = caret_x - room;
            } else if caret_x < scroll {
                scroll = caret_x;
            }
            (0.0, scroll)
        };
        self.edit_scroll = scroll;
        let left = (t.rect.x * scale + offset - scroll).round();
        let top = (t.rect.y * scale + (t.rect.h * scale - line_height) / 2.0).round();

        let clip = t.clip.map_or(t.rect, |c| c.intersect(&t.rect));
        let span = |from: f32, to: f32| Rect::new((left + from) / scale, top / scale, (to - from) / scale, line_height / scale).intersect(&clip);
        let plain = |rect: Rect, color: Rgba, radius: f32| Quad { rect, color, radius, border: 0.0, border_color: Rgba::TRANSPARENT };
        if caret.at != caret.anchor {
            let selected = span(x_of(caret.at.min(caret.anchor)), x_of(caret.at.max(caret.anchor)));
            if selected.w > 0.0 && selected.h > 0.0 {
                quads.push(plain(selected, caret.selection, 2.0));
            }
        }
        let bar = span(caret_x, caret_x + (1.5 * scale).round().max(1.0));
        if bar.w > 0.0 && bar.h > 0.0 {
            quads.push(plain(bar, caret.color, 0.0));
        }

        let at = |x: f32| {
            let x = x * scale - left;
            glyphs.iter().find(|g| x < g.1 + g.2 / 2.0).map_or(t.text.len(), |g| g.0)
        };
        self.edited = Some(Edited {
            caret: Rect::new((left + caret_x) / scale, top / scale, 1.5, line_height / scale),
            hit: caret.point.map(at),
            anchor_hit: caret.anchor_point.map(at),
        });
        left
    }

    /// Shape one line with the given metrics; returns the buffer and its width.
    fn shape_line(fonts: &mut FontSystem, text: &str, attrs: &Attrs, metrics: Metrics) -> (Buffer, f32) {
        let mut buffer = Buffer::new_empty(metrics);
        buffer.set_wrap(fonts, Wrap::None);
        buffer.set_size(fonts, None, None);
        buffer.set_text(fonts, text, attrs, Shaping::Advanced);
        buffer.shape_until_scroll(fonts, false);
        let width = buffer.layout_runs().map(|run| run.line_w).fold(0.0, f32::max);
        (buffer, width)
    }

    fn shape(&mut self, t: &Text, scale: f32) -> u64 {
        let key = Self::text_key(t, scale);
        let frame = self.frame;
        if let Some(c) = self.shaped.get_mut(&key) {
            c.last_used = frame;
            return key;
        }
        let size = t.size * scale;
        let icon = t.font == Font::Icon;
        // Icon glyphs fill their em box; text wants some leading.
        let metrics = Metrics::new(size, if icon { size } else { (size * 1.3).round() });
        let attrs = match t.font {
            Font::Regular => Attrs::new().family(Family::Name(UI_FAMILY)),
            Font::Semibold => Attrs::new().family(Family::Name(UI_FAMILY)).weight(self.semibold),
            Font::Icon => Attrs::new().family(Family::Name(ICON_FAMILY)),
        };
        let max = t.rect.w * scale;
        let (mut buffer, mut width) = Self::shape_line(&mut self.fonts, &t.text, &attrs, metrics);
        if width > max && !icon && t.caret.is_none() {
            // Too long: binary-search the longest prefix that fits with an ellipsis.
            let ends: Vec<usize> = t.text.char_indices().map(|(i, _)| i).collect();
            let (mut lo, mut hi) = (0, ends.len());
            let mut best = Self::shape_line(&mut self.fonts, "…", &attrs, metrics);
            while lo < hi {
                let mid = (lo + hi).div_ceil(2);
                let candidate = format!("{}…", t.text[..ends[mid]].trim_end());
                let shaped = Self::shape_line(&mut self.fonts, &candidate, &attrs, metrics);
                if shaped.1 <= max {
                    best = shaped;
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            (buffer, width) = best;
        }
        self.shaped.insert(key, CachedText { buffer, width, last_used: frame });
        key
    }

    /// Draw `scene`. `scale` converts its logical pixels to physical ones.
    pub fn render(&mut self, scene: &Scene, scale: f32) {
        self.frame += 1;
        let (w, h) = (self.width as f32, self.height as f32);

        // Quads: the base layer, then the overlay's, in one buffer.
        let no_quads = Vec::new();
        let no_texts = Vec::new();
        let (over_quads, over_texts) = scene.overlay.as_ref().map_or((&no_quads, &no_texts), |o| (&o.quads, &o.texts));
        // Text is shaped first: a text being edited adds quads of its own,
        // the selection and the caret, to the layer it is in.
        let keys: Vec<u64> = scene.texts.iter().map(|t| self.shape(t, scale)).collect();
        let over_keys: Vec<u64> = over_texts.iter().map(|t| self.shape(t, scale)).collect();
        self.edited = None;
        let (mut base_edit, mut over_edit) = (Vec::new(), Vec::new());
        // (key, left edge) of the texts being edited, which are scrolled.
        let mut placed: Vec<(u64, f32)> = Vec::new();
        for (texts, keys, quads) in [(&scene.texts, &keys, &mut base_edit), (over_texts, &over_keys, &mut over_edit)] {
            for (t, key) in texts.iter().zip(keys) {
                if let Some(caret) = &t.caret {
                    placed.push((*key, self.place_edit(t, caret, *key, scale, quads)));
                }
            }
        }
        if placed.is_empty() {
            self.edit_field = 0;
        }

        let base_quads = (scene.quads.len() + base_edit.len()) as u32;
        self.scratch.clear();
        for q in scene.quads.iter().chain(&base_edit).chain(over_quads).chain(&over_edit) {
            let rect = snap(&q.rect, scale);
            self.scratch.push(Instance {
                rect,
                color: premultiplied(q.color),
                border_color: premultiplied(q.border_color),
                params: [(q.radius * scale).min(rect[2] / 2.0).min(rect[3] / 2.0), q.border * scale, w, h],
            });
        }
        if self.scratch.len() > self.instance_capacity {
            self.instance_capacity = self.scratch.len().next_power_of_two();
            self.instances = Self::instance_buffer(&self.device, self.instance_capacity);
        }
        self.queue.write_buffer(&self.instances, 0, bytemuck::cast_slice(&self.scratch));

        // Hand every line to the atlas renderer.
        self.viewport.update(&self.queue, Resolution { width: self.width, height: self.height });
        let shaped = &self.shaped;
        let area = |(t, key): (&Text, &u64)| {
            let CachedText { buffer, width, .. } = &shaped[key];
            let free = (t.rect.w * scale - width).max(0.0);
            let offset = match t.align {
                Align::Left => 0.0,
                Align::Center => free / 2.0,
                Align::Right => free,
            };
            let line_height = buffer.metrics().line_height;
            let clip = t.clip.map_or(t.rect, |c| c.intersect(&t.rect));
            let left = match t.caret {
                Some(_) => placed.iter().find(|(k, _)| k == key).map_or(t.rect.x * scale, |(_, left)| *left),
                None => (t.rect.x * scale + offset).round(),
            };
            TextArea {
                buffer,
                left,
                top: (t.rect.y * scale + (t.rect.h * scale - line_height) / 2.0).round(),
                scale: 1.0,
                bounds: bounds(&clip, scale),
                default_color: Color::rgba(t.color.0, t.color.1, t.color.2, t.color.3),
                custom_glyphs: &[],
            }
        };
        let prepared = self.text.prepare(
            &self.device,
            &self.queue,
            &mut self.fonts,
            &mut self.atlas,
            &self.viewport,
            scene.texts.iter().zip(&keys).map(area),
            &mut self.swash,
        );
        let over_prepared = self.overlay_text.prepare(
            &self.device,
            &self.queue,
            &mut self.fonts,
            &mut self.atlas,
            &self.viewport,
            over_texts.iter().zip(&over_keys).map(area),
            &mut self.swash,
        );

        // Acquire the frame.
        let mut frame = None;
        let view = match &self.target {
            Target::Offscreen { texture } => texture.create_view(&Default::default()),
            Target::Window { surface, config } => {
                let mut acquired = None;
                for _ in 0..2 {
                    match surface.get_current_texture() {
                        Ok(f) => {
                            acquired = Some(f);
                            break;
                        }
                        Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
                            surface.configure(&self.device, config);
                        }
                        // Timed out or out of memory: skip this frame.
                        Err(_) => return,
                    }
                }
                let Some(f) = acquired else { return };
                let view = f.texture.create_view(&Default::default());
                frame = Some(f);
                view
            }
        };

        let bg = premultiplied(scene.background);
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("ferrite frame"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: bg[0] as f64,
                            g: bg[1] as f64,
                            b: bg[2] as f64,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            let total = self.scratch.len() as u32;
            if base_quads > 0 {
                pass.set_pipeline(&self.pipeline);
                pass.set_vertex_buffer(0, self.instances.slice(..));
                pass.draw(0..6, 0..base_quads);
            }
            if prepared.is_ok() {
                let _ = self.text.render(&self.atlas, &self.viewport, &mut pass);
            }
            // The overlay goes on top of everything in the base layer, text included.
            if total > base_quads {
                pass.set_pipeline(&self.pipeline);
                pass.set_vertex_buffer(0, self.instances.slice(..));
                pass.draw(0..6, base_quads..total);
            }
            if over_prepared.is_ok() && !over_texts.is_empty() {
                let _ = self.overlay_text.render(&self.atlas, &self.viewport, &mut pass);
            }
        }
        self.queue.submit(Some(encoder.finish()));
        if let Some(frame) = frame {
            frame.present();
        }

        self.atlas.trim();
        if self.shaped.len() > 2048 {
            let cutoff = self.frame.saturating_sub(120);
            self.shaped.retain(|_, c| c.last_used >= cutoff);
        }
    }

    /// Render `scene` and save it as a PNG. Offscreen canvases only.
    pub fn snapshot(&mut self, scene: &Scene, scale: f32, path: &Path) -> Result<(), String> {
        self.render(scene, scale);
        let Target::Offscreen { texture } = &self.target else {
            return Err("snapshots need an offscreen canvas".into());
        };
        let (w, h) = (self.width, self.height);
        let stride = (w * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (stride * h) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride), rows_per_image: Some(h) },
            },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        self.queue.submit(Some(encoder.finish()));
        buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        self.device.poll(wgpu::PollType::Wait).map_err(err)?;

        let data = buffer.slice(..).get_mapped_range();
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for row in data.chunks(stride as usize) {
            pixels.extend_from_slice(&row[..(w * 4) as usize]);
        }
        let file = std::fs::File::create(path).map_err(err)?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header().map_err(err)?.write_image_data(&pixels).map_err(err)
    }
}

/// A rectangle in physical pixels, with its edges on pixel boundaries.
///
/// At a scale such as 1.25 most logical coordinates land between pixels.
/// Left alone, one edge of a shape comes out soft and the other crisp, and
/// something centred in it, like the knob of a switch, looks off by a
/// pixel. Rounding each edge keeps neighbours touching and insets equal.
/// Hairlines keep their thickness instead: rounding both edges of a line
/// 1.25 pixels thick would make it one pixel in some places and two in others.
fn snap(r: &Rect, scale: f32) -> [f32; 4] {
    let span = |from: f32, len: f32| {
        let (a, size) = (from * scale, len * scale);
        if size <= 0.0 {
            (a, 0.0)
        } else if size < 2.0 {
            (a.round(), size.round().max(1.0))
        } else {
            (a.round(), ((a + size).round() - a.round()).max(1.0))
        }
    };
    let ((x, w), (y, h)) = (span(r.x, r.w), span(r.y, r.h));
    [x, y, w, h]
}

fn bounds(r: &Rect, scale: f32) -> TextBounds {
    TextBounds {
        left: (r.x * scale).floor() as i32,
        top: (r.y * scale).floor() as i32,
        right: (r.right() * scale).ceil() as i32,
        bottom: (r.bottom() * scale).ceil() as i32,
    }
}

/// The weight to draw `Font::Semibold` in. The text engine only takes a face
/// of exactly the weight asked for; anything else is drawn in whatever other
/// family has one. Not every UI font comes in semibold (Helvetica Neue goes
/// from medium to bold), so settle for the nearest weight the family has.
fn semibold_weight(fonts: &FontSystem) -> Weight {
    let has = |weight: Weight| {
        fonts.db().faces().any(|f| {
            f.weight == weight
                && f.style == glyphon::Style::Normal
                && f.stretch == glyphon::Stretch::Normal
                && f.families.iter().any(|(name, _)| name == UI_FAMILY)
        })
    };
    [Weight::SEMIBOLD, Weight::MEDIUM, Weight::BOLD].into_iter().find(|w| has(*w)).unwrap_or(Weight::NORMAL)
}

/// Backends to try, best first. One at a time: probing every backend up
/// front costs startup time and memory for drivers we would never pick.
/// On Windows, Vulkan drivers initialise faster and commit far less memory
/// than Direct3D 12 (measured: ~75 MB vs ~155 MB), so D3D12 is the fallback.
/// `WGPU_BACKEND` overrides the choice.
fn backend_preference() -> Vec<wgpu::Backends> {
    if let Some(forced) = wgpu::Backends::from_env() {
        return vec![forced];
    }
    if cfg!(target_os = "windows") {
        vec![wgpu::Backends::VULKAN, wgpu::Backends::DX12]
    } else if cfg!(target_os = "macos") {
        vec![wgpu::Backends::METAL]
    } else {
        vec![wgpu::Backends::VULKAN, wgpu::Backends::GL]
    }
}

/// A 2D UI needs a few megabytes of GPU memory; ask the allocator to stay small.
fn device_descriptor(adapter: &wgpu::Adapter) -> wgpu::DeviceDescriptor<'static> {
    wgpu::DeviceDescriptor {
        label: Some("ferrite"),
        // The downlevel limits cap textures, and with them the window, at
        // 2048 pixels: less than a default window on a high-DPI display.
        required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    }
}
