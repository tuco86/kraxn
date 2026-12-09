//! The GPU side: one custom primitive per terminal surface.
//!
//! A terminal is not a pile of text widgets. Eighty columns of forty rows is
//! 3200 cells, every one of which may have its own colours, and all of them
//! may change in one frame. So the widget submits a single
//! [`iced_wgpu::primitive::Primitive`] and this module turns a frame
//! description into instanced draws: backgrounds, images, highlights, glyphs
//! from a shared atlas, then decorations, the cursor and the progress bar, in
//! that order. Images are textures of their own, drawn by the glyph pipeline
//! as colour glyphs, so they sit under the highlights and the text.
//!
//! The work that must not happen per frame is shaping. A row is shaped once
//! per distinct content (see [`crate::cache`]), its GPU instances are built
//! once per shaped row and palette, and a frame that changed one row uploads
//! only from that row onwards. A frame that changed only the cursor or the
//! selection touches neither: those live in their own small buffers.
//!
//! One [`TerminalPipeline`] is shared by every surface -- iced keys pipeline
//! storage by primitive type -- so the glyph atlas and both caches are shared
//! too, and the per-surface buffers hang off it under the surface's id until
//! its widget state is dropped.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use bytemuck::{Pod, Zeroable};
use iced::{Font, Rectangle};
use iced_graphics::Viewport;
use iced_graphics::text::{cosmic_text, font_system, to_attributes};
use iced_wgpu::primitive::{Pipeline, Primitive};
use kraxn::ImageHash;

use crate::cache::{InstanceKey, Lru, RowKey, Shelf, char_columns};
use crate::geometry::CellMetrics;
use crate::render::{CellSpan, CellStyle, Color, ImagePixels, Palette, StyleFlags, Underline};

/// Rows kept shaped. A deep scrollback scrolled quickly is the worst case;
/// beyond this the oldest go and are reshaped if they come back.
const SHAPE_CACHE_ROWS: usize = 4096;
/// Built instance rows kept. Smaller than the shape cache: instances are
/// invalidated by a palette or atlas change, shaping is not.
const INSTANCE_CACHE_ROWS: usize = 2048;
/// The glyph atlas is a fixed square. Full means rebuild, never grow.
const ATLAS_SIZE: u32 = 2048;
/// Image textures kept across frames, shared by every surface. Beyond this
/// the least recently drawn go and are uploaded again if they come back.
const MAX_IMAGE_TEXTURES: usize = 64;
/// The progress bar's height, in logical pixels.
const PROGRESS_HEIGHT: f32 = 2.0;

const KIND_SOLID: u32 = 0;
const KIND_CURLY: u32 = 1;
const KIND_DOTTED: u32 = 2;
const KIND_DASHED: u32 = 3;

const FLAG_COLOR_GLYPH: u32 = 1;

/// A block cursor is drawn over the glyph rather than swapping its colours,
/// so it has to let the glyph through.
const CURSOR_ALPHA: f32 = 0.65;

// -------------------------------------------------------------- surface ----

static NEXT_SURFACE: AtomicU64 = AtomicU64::new(1);
/// Surfaces whose widget state was dropped: their GPU state goes at the end
/// of the next frame.
static RETIRED: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// The id the GPU state of one widget instance is kept under.
#[derive(Debug)]
pub(crate) struct Surface(u64);

impl Surface {
    pub fn new() -> Surface {
        Surface(NEXT_SURFACE.fetch_add(1, Ordering::Relaxed))
    }

    pub fn id(&self) -> u64 {
        self.0
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        RETIRED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(self.0);
    }
}

// ---------------------------------------------------------------- frame ----

/// Everything the GPU needs about one frame of one terminal.
///
/// Built by the widget from the terminal's lines, because a primitive
/// outlives the borrow. Copying the visible text is the only per-frame
/// allocation the renderer makes; shaping and instance building are both
/// behind content-addressed caches.
#[derive(Debug)]
pub(crate) struct Frame {
    pub cols: u16,
    pub rows: u16,
    pub metrics: CellMetrics,
    pub font: Font,
    pub font_size: f32,
    pub palette: Palette,
    pub palette_generation: u64,
    pub lines: Vec<FrameRow>,
    /// The images over the shown lines.
    pub images: Vec<FrameImage>,
    /// Runs of cells to tint, under the glyphs: the selection, quick
    /// select's matches.
    pub highlights: Vec<Highlight>,
    pub cursor: Option<CursorSpec>,
    pub progress: Option<ProgressBar>,
}

#[derive(Debug)]
pub(crate) struct FrameRow {
    pub key: RowKey,
    pub spans: Vec<CellSpan>,
}

/// Part of an image over adjacent cells of one row.
#[derive(Debug)]
pub(crate) struct FrameImage {
    pub row: u16,
    pub start_col: u16,
    pub cell_count: u16,
    /// The part of the image the cells show, in image pixels: left, top,
    /// right, bottom.
    pub source: [f32; 4],
    pub image: ImageHash,
    pub pixels: Arc<ImagePixels>,
}

/// A run of cells on one row to tint.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Highlight {
    pub row: u16,
    pub from: u16,
    pub to: u16,
    pub color: iced::Color,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CursorShape {
    Block,
    Underline,
    Bar,
    Hollow,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CursorSpec {
    pub col: u16,
    pub row: u16,
    pub shape: CursorShape,
    /// A focused pane draws a solid cursor, an unfocused one an outline.
    pub focused: bool,
}

/// A bar along the top edge over `part` of the width.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProgressBar {
    pub part: f32,
    pub color: [u8; 3],
    pub alpha: f32,
}

/// One terminal surface, drawn from `frame`, with GPU state kept under `id`.
#[derive(Debug, Clone)]
pub(crate) struct TerminalPrimitive {
    pub id: u64,
    pub frame: Arc<Frame>,
}

impl Primitive for TerminalPrimitive {
    type Pipeline = TerminalPipeline;

    fn prepare(
        &self,
        pipeline: &mut Self::Pipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        pipeline.prepare(self.id, &self.frame, device, queue, bounds, viewport);
    }

    fn draw(&self, pipeline: &Self::Pipeline, render_pass: &mut wgpu::RenderPass<'_>) -> bool {
        let Some(view) = pipeline.views.get(&self.id) else {
            return true;
        };

        render_pass.set_pipeline(&pipeline.quad);
        render_pass.set_bind_group(0, &view.bind_group, &[]);
        view.base.draw(render_pass);
        view.backgrounds.draw(render_pass);

        if !view.image_draws.is_empty() {
            render_pass.set_pipeline(&pipeline.glyph);
            render_pass.set_bind_group(0, &view.bind_group, &[]);
            for (key, range) in &view.image_draws {
                if let Some(texture) = pipeline.textures.get(key) {
                    render_pass.set_bind_group(1, &texture.bind_group, &[]);
                    view.images.draw_range(render_pass, range.clone());
                }
            }
            render_pass.set_pipeline(&pipeline.quad);
            render_pass.set_bind_group(0, &view.bind_group, &[]);
        }
        view.highlights.draw(render_pass);

        render_pass.set_pipeline(&pipeline.glyph);
        render_pass.set_bind_group(0, &view.bind_group, &[]);
        render_pass.set_bind_group(1, &pipeline.atlas.bind_group, &[]);
        view.glyphs.draw(render_pass);

        render_pass.set_pipeline(&pipeline.quad);
        render_pass.set_bind_group(0, &view.bind_group, &[]);
        view.decorations.draw(render_pass);
        view.overlay.draw(render_pass);

        true
    }
}

// ------------------------------------------------------------ instances ----

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct QuadInstance {
    rect: [f32; 4],
    color: [f32; 4],
    kind: u32,
    padding: [u32; 3],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct GlyphInstance {
    rect: [f32; 4],
    uv: [f32; 4],
    color: [f32; 4],
    flags: u32,
    padding: [u32; 3],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    size: [f32; 2],
    padding: [f32; 2],
}

/// A row's instances, positioned with the row's top edge at y = 0.
#[derive(Debug, Default)]
struct RowInstances {
    backgrounds: Vec<QuadInstance>,
    glyphs: Vec<GlyphInstance>,
    decorations: Vec<QuadInstance>,
}

#[derive(Debug, Clone, Copy)]
struct ShapedGlyph {
    /// Index into the row's spans: where the colour comes from.
    span: u32,
    col: u16,
    key: cosmic_text::CacheKey,
    x: i32,
    y: i32,
}

#[derive(Debug, Default)]
struct ShapedRow {
    glyphs: Vec<ShapedGlyph>,
}

// --------------------------------------------------------------- atlas -----

#[derive(Debug, Clone, Copy)]
struct AtlasGlyph {
    uv: [f32; 4],
    size: [f32; 2],
    left: f32,
    top: f32,
    color: bool,
}

struct Atlas {
    texture: wgpu::Texture,
    sampler: wgpu::Sampler,
    layout: wgpu::BindGroupLayout,
    bind_group: wgpu::BindGroup,
    shelf: Shelf,
    glyphs: HashMap<cosmic_text::CacheKey, Option<AtlasGlyph>>,
    generation: u64,
    staging: Vec<u8>,
}

/// sRGB to linear, once, for colour glyph and image pixels -- only when iced
/// renders gamma-corrected. Mask coverage is not a colour and is uploaded
/// untouched.
static SRGB_TO_LINEAR: LazyLock<[u8; 256]> = LazyLock::new(|| {
    let mut table = [0u8; 256];
    for (value, slot) in table.iter_mut().enumerate() {
        if !iced_graphics::color::GAMMA_CORRECTION {
            *slot = value as u8;
            continue;
        }
        let srgb = value as f32 / 255.0;
        let linear = if srgb <= 0.04045 {
            srgb / 12.92
        } else {
            ((srgb + 0.055) / 1.055).powf(2.4)
        };
        *slot = (linear * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    table
});

impl Atlas {
    fn new(device: &wgpu::Device) -> Self {
        let texture = Self::texture(device);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("iced_kraxn glyph sampler"),
            // Glyphs are rasterized at exactly the size they are drawn, so
            // any filtering would only blur them.
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..wgpu::SamplerDescriptor::default()
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("iced_kraxn atlas layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::NonFiltering),
                    count: None,
                },
            ],
        });
        let bind_group = Self::bind_group(device, &layout, &texture, &sampler);

        Atlas {
            texture,
            sampler,
            layout,
            bind_group,
            shelf: Shelf::new(ATLAS_SIZE),
            glyphs: HashMap::new(),
            generation: 1,
            staging: Vec::new(),
        }
    }

    fn texture(device: &wgpu::Device) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("iced_kraxn glyph atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    }

    fn bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        texture: &wgpu::Texture,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("iced_kraxn atlas"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        })
    }

    /// Throws the atlas away. Every texture coordinate handed out before is
    /// now wrong, which is why the instance cache is keyed by `generation`.
    fn reset(&mut self, device: &wgpu::Device) {
        log::debug!("iced_kraxn: glyph atlas full, rebuilding");
        self.texture = Self::texture(device);
        self.bind_group = Self::bind_group(device, &self.layout, &self.texture, &self.sampler);
        self.shelf.clear();
        self.glyphs.clear();
        self.generation += 1;
    }

    /// Rasterizes and uploads one glyph. `None` means the glyph draws
    /// nothing (a space) or could not be rendered; either way it is
    /// remembered so it is not attempted again.
    fn insert(
        &mut self,
        queue: &wgpu::Queue,
        image: &cosmic_text::SwashImage,
    ) -> Result<Option<AtlasGlyph>, Full> {
        let width = image.placement.width;
        let height = image.placement.height;
        if width == 0 || height == 0 {
            return Ok(None);
        }
        let color = match image.content {
            cosmic_text::SwashContent::Mask => false,
            cosmic_text::SwashContent::Color => true,
            cosmic_text::SwashContent::SubpixelMask => return Ok(None),
        };

        // One pixel of slack so neighbouring glyphs cannot bleed into each
        // other when the sampler lands exactly on an edge.
        let (x, y) = self.shelf.allocate(width + 1, height + 1).ok_or(Full)?;

        let pixels = (width as usize) * (height as usize) * 4;
        self.staging.clear();
        self.staging.reserve(pixels);
        if color {
            let table = &*SRGB_TO_LINEAR;
            for chunk in image.data.as_chunks::<4>().0 {
                self.staging.push(table[chunk[0] as usize]);
                self.staging.push(table[chunk[1] as usize]);
                self.staging.push(table[chunk[2] as usize]);
                self.staging.push(chunk[3]);
            }
        } else {
            for coverage in &image.data {
                self.staging
                    .extend_from_slice(&[0xff, 0xff, 0xff, *coverage]);
            }
        }
        if self.staging.len() < pixels {
            // A truncated image is a malformed font, not a reason to panic.
            self.staging.resize(pixels, 0);
        }

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            &self.staging[..pixels],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );

        let size = self.shelf.size() as f32;
        Ok(Some(AtlasGlyph {
            uv: [
                x as f32 / size,
                y as f32 / size,
                width as f32 / size,
                height as f32 / size,
            ],
            size: [width as f32, height as f32],
            left: image.placement.left as f32,
            top: image.placement.top as f32,
            color,
        }))
    }
}

/// The atlas ran out of room.
struct Full;

/// One image's pixels on the GPU, bound the way the atlas is.
struct ImageTexture {
    /// Kept alive for the bind group's view of it.
    _texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    /// The pipeline's frame clock when it was last drawn.
    used: u64,
}

impl ImageTexture {
    /// Uploads `pixels` with their colour converted the way colour glyphs
    /// are, so an image and an emoji next to it match.
    fn upload(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        atlas: &Atlas,
        pixels: &ImagePixels,
        used: u64,
    ) -> Self {
        let size = wgpu::Extent3d {
            width: pixels.width,
            height: pixels.height,
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("iced_kraxn image"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let table = &*SRGB_TO_LINEAR;
        let linear: Vec<u8> = pixels
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| {
                [
                    table[p[0] as usize],
                    table[p[1] as usize],
                    table[p[2] as usize],
                    p[3],
                ]
            })
            .collect();
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &linear,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pixels.width * 4),
                rows_per_image: Some(pixels.height),
            },
            size,
        );
        let bind_group = Atlas::bind_group(device, &atlas.layout, &texture, &atlas.sampler);
        ImageTexture {
            _texture: texture,
            bind_group,
            used,
        }
    }
}

// ------------------------------------------------------- instance buffer ---

/// A GPU buffer that grows to fit and is written from the first changed
/// instance onwards.
struct InstanceBuffer {
    buffer: Option<wgpu::Buffer>,
    capacity: usize,
    len: u32,
    stride: u64,
    label: &'static str,
}

impl InstanceBuffer {
    fn new(stride: usize, label: &'static str) -> Self {
        InstanceBuffer {
            buffer: None,
            capacity: 0,
            len: 0,
            stride: stride as u64,
            label,
        }
    }

    /// Uploads `data`, writing only from index `from`. Reallocating discards
    /// that optimisation and writes everything, which is correct either way.
    fn write<T: Pod>(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        data: &[T],
        from: usize,
    ) {
        self.len = data.len() as u32;
        if data.is_empty() {
            return;
        }

        let mut from = from.min(data.len());
        if data.len() > self.capacity {
            let capacity = data.len().next_power_of_two().max(64);
            self.buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(self.label),
                size: capacity as u64 * self.stride,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.capacity = capacity;
            from = 0;
        }

        let Some(buffer) = &self.buffer else {
            return;
        };
        if from < data.len() {
            queue.write_buffer(
                buffer,
                from as u64 * self.stride,
                bytemuck::cast_slice(&data[from..]),
            );
        }
    }

    fn draw(&self, render_pass: &mut wgpu::RenderPass<'_>) {
        let Some(buffer) = &self.buffer else {
            return;
        };
        if self.len == 0 {
            return;
        }
        render_pass.set_vertex_buffer(0, buffer.slice(..));
        render_pass.draw(0..6, 0..self.len);
    }

    /// Draws the instances of `range` that were written.
    fn draw_range(&self, render_pass: &mut wgpu::RenderPass<'_>, range: Range<u32>) {
        let Some(buffer) = &self.buffer else {
            return;
        };
        let end = range.end.min(self.len);
        if range.start >= end {
            return;
        }
        render_pass.set_vertex_buffer(0, buffer.slice(..));
        render_pass.draw(0..6, range.start..end);
    }
}

// ----------------------------------------------------------- view state ----

/// What decides whether every row has to be rebuilt: the grid, the cell size
/// in device pixels, and where the baseline sits in a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct LayoutKey {
    cols: u16,
    rows: u16,
    cell_width: u32,
    cell_height: u32,
    baseline: u32,
}

struct CachedRow {
    key: InstanceKey,
    instances: Arc<RowInstances>,
    backgrounds: usize,
    glyphs: usize,
    decorations: usize,
}

struct ViewState {
    uniform: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    uniform_size: [f32; 2],
    base: InstanceBuffer,
    backgrounds: InstanceBuffer,
    glyphs: InstanceBuffer,
    decorations: InstanceBuffer,
    highlights: InstanceBuffer,
    /// The cursor and the progress bar.
    overlay: InstanceBuffer,
    /// Rewritten whole every frame: a screen shows a handful of images.
    images: InstanceBuffer,
    /// Runs of `images` that share one texture, in drawing order.
    image_draws: Vec<(ImageHash, Range<u32>)>,
    rows: Vec<CachedRow>,
    cpu_backgrounds: Vec<QuadInstance>,
    cpu_glyphs: Vec<GlyphInstance>,
    cpu_decorations: Vec<QuadInstance>,
    layout: LayoutKey,
}

impl ViewState {
    fn new(device: &wgpu::Device, layout: &wgpu::BindGroupLayout) -> Self {
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("iced_kraxn uniforms"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("iced_kraxn uniforms"),
            layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            }],
        });
        let quads = |label| InstanceBuffer::new(std::mem::size_of::<QuadInstance>(), label);
        let glyphs = |label| InstanceBuffer::new(std::mem::size_of::<GlyphInstance>(), label);

        ViewState {
            uniform,
            bind_group,
            // No real size, so the first frame always writes the uniform.
            uniform_size: [-1.0, -1.0],
            base: quads("iced_kraxn base"),
            backgrounds: quads("iced_kraxn backgrounds"),
            glyphs: glyphs("iced_kraxn glyphs"),
            decorations: quads("iced_kraxn decorations"),
            highlights: quads("iced_kraxn highlights"),
            overlay: quads("iced_kraxn overlay"),
            images: glyphs("iced_kraxn images"),
            image_draws: Vec::new(),
            rows: Vec::new(),
            cpu_backgrounds: Vec::new(),
            cpu_glyphs: Vec::new(),
            cpu_decorations: Vec::new(),
            layout: LayoutKey::default(),
        }
    }
}

// -------------------------------------------------------------- pipeline ---

/// The wgpu state every terminal surface shares.
pub(crate) struct TerminalPipeline {
    quad: wgpu::RenderPipeline,
    glyph: wgpu::RenderPipeline,
    uniform_layout: wgpu::BindGroupLayout,
    atlas: Atlas,
    shapes: Lru<RowKey, Arc<ShapedRow>>,
    instances: Lru<InstanceKey, Arc<RowInstances>>,
    views: HashMap<u64, ViewState>,
    swash: Mutex<cosmic_text::SwashCache>,
    textures: HashMap<ImageHash, ImageTexture>,
    /// Bumped by every prepare: what `ImageTexture::used` counts in.
    texture_clock: u64,
}

impl Pipeline for TerminalPipeline {
    fn new(device: &wgpu::Device, _queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("iced_kraxn shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });

        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("iced_kraxn uniform layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let atlas = Atlas::new(device);

        let quad_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("iced_kraxn quad layout"),
            bind_group_layouts: &[&uniform_layout],
            push_constant_ranges: &[],
        });
        let glyph_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("iced_kraxn glyph layout"),
            bind_group_layouts: &[&uniform_layout, &atlas.layout],
            push_constant_ranges: &[],
        });

        let targets = [Some(wgpu::ColorTargetState {
            format,
            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
            write_mask: wgpu::ColorWrites::ALL,
        })];

        let quad_attributes = wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Uint32];
        let quad_buffers = [wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<QuadInstance>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &quad_attributes,
        }];

        let glyph_attributes = wgpu::vertex_attr_array![
            0 => Float32x4,
            1 => Float32x4,
            2 => Float32x4,
            3 => Uint32
        ];
        let glyph_buffers = [wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<GlyphInstance>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &glyph_attributes,
        }];

        let quad = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("iced_kraxn quads"),
            layout: Some(&quad_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("quad_vertex"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &quad_buffers,
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("quad_fragment"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &targets,
            }),
            multiview: None,
            cache: None,
        });

        let glyph = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("iced_kraxn glyphs"),
            layout: Some(&glyph_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("glyph_vertex"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &glyph_buffers,
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("glyph_fragment"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &targets,
            }),
            multiview: None,
            cache: None,
        });

        TerminalPipeline {
            quad,
            glyph,
            uniform_layout,
            atlas,
            shapes: Lru::new(SHAPE_CACHE_ROWS),
            instances: Lru::new(INSTANCE_CACHE_ROWS),
            views: HashMap::new(),
            swash: Mutex::new(cosmic_text::SwashCache::new()),
            textures: HashMap::new(),
            texture_clock: 0,
        }
    }

    fn trim(&mut self) {
        let retired = std::mem::take(&mut *RETIRED.lock().unwrap_or_else(PoisonError::into_inner));
        for id in retired {
            self.views.remove(&id);
        }
    }
}

impl TerminalPipeline {
    fn prepare(
        &mut self,
        id: u64,
        frame: &Frame,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        let scale = viewport.scale_factor().max(0.01);
        let cell_width = (frame.metrics.width * scale).round().max(1.0);
        let cell_height = (frame.metrics.height * scale).round().max(1.0);
        let baseline = (frame.metrics.ascent * scale).round();

        let layout = LayoutKey {
            cols: frame.cols,
            rows: frame.rows,
            cell_width: cell_width as u32,
            cell_height: cell_height as u32,
            baseline: baseline as u32,
        };

        let shaped = self.shape(frame, scale);
        let atlas_before = self.atlas.generation;
        self.stage_glyphs(&shaped, device, queue);
        if self.atlas.generation != atlas_before {
            // Every cached texture coordinate belongs to the old atlas.
            self.instances.clear();
        }

        if !self.views.contains_key(&id) {
            let state = ViewState::new(device, &self.uniform_layout);
            let _ = self.views.insert(id, state);
        }
        self.stage_images(frame, device, queue);

        let mut built: Vec<(InstanceKey, Arc<RowInstances>)> = Vec::with_capacity(shaped.len());
        for (index, row) in frame.lines.iter().enumerate() {
            let key = InstanceKey {
                row: row.key.with_scale(scale),
                palette: frame.palette_generation,
                atlas: self.atlas.generation,
            };
            let instances = match self.instances.get(&key).cloned() {
                Some(hit) => hit,
                None => {
                    let empty = ShapedRow::default();
                    let shaped_row = shaped.get(index).map_or(&empty, |row| row.as_ref());
                    let built = Arc::new(self.build_row(frame, row, shaped_row, &layout, scale));
                    self.instances.insert(key, Arc::clone(&built));
                    built
                }
            };
            built.push((key, instances));
        }

        let Some(view) = self.views.get_mut(&id) else {
            return;
        };

        let relayout = view.layout != layout;
        view.layout = layout;

        let first_dirty = if relayout {
            0
        } else {
            let mut dirty = built.len().min(view.rows.len());
            for (index, (key, _)) in built.iter().enumerate() {
                if view.rows.get(index).is_none_or(|row| row.key != *key) {
                    dirty = index;
                    break;
                }
            }
            if view.rows.len() != built.len() {
                dirty = dirty.min(built.len());
            }
            dirty
        };

        if first_dirty < built.len() || view.rows.len() != built.len() {
            let (mut bg, mut gl, mut de) = match view.rows.get(first_dirty) {
                Some(row) => (row.backgrounds, row.glyphs, row.decorations),
                None => view
                    .rows
                    .last()
                    .map(|row| {
                        (
                            row.backgrounds + row.instances.backgrounds.len(),
                            row.glyphs + row.instances.glyphs.len(),
                            row.decorations + row.instances.decorations.len(),
                        )
                    })
                    .unwrap_or((0, 0, 0)),
            };

            view.rows.truncate(first_dirty);
            view.cpu_backgrounds.truncate(bg);
            view.cpu_glyphs.truncate(gl);
            view.cpu_decorations.truncate(de);

            for (index, (key, instances)) in built.iter().enumerate().skip(first_dirty) {
                let top = index as f32 * cell_height;
                view.cpu_backgrounds
                    .extend(instances.backgrounds.iter().map(|quad| quad.offset_y(top)));
                view.cpu_glyphs
                    .extend(instances.glyphs.iter().map(|glyph| glyph.offset_y(top)));
                view.cpu_decorations
                    .extend(instances.decorations.iter().map(|quad| quad.offset_y(top)));
                view.rows.push(CachedRow {
                    key: *key,
                    instances: Arc::clone(instances),
                    backgrounds: bg,
                    glyphs: gl,
                    decorations: de,
                });
                bg += instances.backgrounds.len();
                gl += instances.glyphs.len();
                de += instances.decorations.len();
            }

            let (from_bg, from_gl, from_de) = view.rows.get(first_dirty).map_or((0, 0, 0), |row| {
                (row.backgrounds, row.glyphs, row.decorations)
            });
            let backgrounds = std::mem::take(&mut view.cpu_backgrounds);
            view.backgrounds.write(device, queue, &backgrounds, from_bg);
            view.cpu_backgrounds = backgrounds;
            let glyphs = std::mem::take(&mut view.cpu_glyphs);
            view.glyphs.write(device, queue, &glyphs, from_gl);
            view.cpu_glyphs = glyphs;
            let decorations = std::mem::take(&mut view.cpu_decorations);
            view.decorations.write(device, queue, &decorations, from_de);
            view.cpu_decorations = decorations;
        }

        // Base, highlights and the overlay never reshape a row: they are their
        // own small buffers so a blink or a drag uploads a handful of quads.
        let size = [bounds.width * scale, bounds.height * scale];
        let base = [QuadInstance {
            rect: [0.0, 0.0, size[0].max(1.0), size[1].max(1.0)],
            color: shader_color(frame.palette.background, 1.0),
            kind: KIND_SOLID,
            padding: [0; 3],
        }];
        view.base.write(device, queue, &base, 0);

        let highlights: Vec<QuadInstance> = frame
            .highlights
            .iter()
            .filter(|highlight| highlight.to > highlight.from)
            .map(|highlight| QuadInstance {
                rect: [
                    f32::from(highlight.from) * cell_width,
                    f32::from(highlight.row) * cell_height,
                    f32::from(highlight.to - highlight.from) * cell_width,
                    cell_height,
                ],
                color: iced_graphics::color::pack(highlight.color).components(),
                kind: KIND_SOLID,
                padding: [0; 3],
            })
            .collect();
        view.highlights.write(device, queue, &highlights, 0);

        let mut overlay = cursor_quads(frame, cell_width, cell_height);
        if let Some(bar) = frame.progress {
            overlay.push(QuadInstance {
                rect: [
                    0.0,
                    0.0,
                    size[0] * bar.part.clamp(0.0, 1.0),
                    (PROGRESS_HEIGHT * scale).round().max(1.0),
                ],
                color: shader_color(bar.color, bar.alpha),
                kind: KIND_SOLID,
                padding: [0; 3],
            });
        }
        view.overlay.write(device, queue, &overlay, 0);

        let (images, draws) = image_instances(frame, &self.textures, cell_width, cell_height);
        view.images.write(device, queue, &images, 0);
        view.image_draws = draws;

        if view.uniform_size != size {
            view.uniform_size = size;
            queue.write_buffer(
                &view.uniform,
                0,
                bytemuck::bytes_of(&Uniforms {
                    size,
                    padding: [0.0; 2],
                }),
            );
        }
    }

    /// Shapes every shown row that is not already shaped.
    fn shape(&mut self, frame: &Frame, scale: f32) -> Vec<Arc<ShapedRow>> {
        let mut out: Vec<Option<Arc<ShapedRow>>> = Vec::with_capacity(frame.lines.len());
        let mut missing = false;
        for row in &frame.lines {
            let hit = self.shapes.get(&row.key.with_scale(scale)).cloned();
            missing |= hit.is_none();
            out.push(hit);
        }

        if missing && let Ok(mut fonts) = font_system().write() {
            let fonts = fonts.raw();
            let mut buffer = cosmic_text::Buffer::new(
                fonts,
                cosmic_text::Metrics::new(frame.font_size, frame.metrics.height.max(1.0)),
            );
            buffer.set_wrap(fonts, cosmic_text::Wrap::None);
            buffer.set_size(fonts, None, None);

            for (slot, row) in out.iter_mut().zip(&frame.lines) {
                if slot.is_some() {
                    continue;
                }
                let shaped = Arc::new(shape_row(&mut buffer, fonts, frame.font, &row.spans, scale));
                self.shapes
                    .insert(row.key.with_scale(scale), Arc::clone(&shaped));
                *slot = Some(shaped);
            }
        }

        out.into_iter()
            .map(|shaped| shaped.unwrap_or_else(|| Arc::new(ShapedRow::default())))
            .collect()
    }

    /// Makes sure every glyph of the frame has an atlas entry, rebuilding the
    /// atlas at most once if it filled up.
    fn stage_glyphs(
        &mut self,
        shaped: &[Arc<ShapedRow>],
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) {
        let mut wanted: HashSet<cosmic_text::CacheKey> = HashSet::new();
        for row in shaped {
            for glyph in &row.glyphs {
                if !self.atlas.glyphs.contains_key(&glyph.key) {
                    let _ = wanted.insert(glyph.key);
                }
            }
        }
        if wanted.is_empty() {
            return;
        }

        let Ok(mut fonts) = font_system().write() else {
            return;
        };
        let Ok(mut swash) = self.swash.lock() else {
            return;
        };
        let fonts = fonts.raw();

        let mut retried = false;
        let mut pending: Vec<cosmic_text::CacheKey> = wanted.into_iter().collect();
        while let Some(key) = pending.pop() {
            let image = swash.get_image_uncached(fonts, key);
            let entry = match image {
                Some(image) => match self.atlas.insert(queue, &image) {
                    Ok(entry) => entry,
                    Err(Full) if !retried => {
                        retried = true;
                        self.atlas.reset(device);
                        // Everything placed so far belonged to the old atlas.
                        pending.clear();
                        for row in shaped {
                            for glyph in &row.glyphs {
                                pending.push(glyph.key);
                            }
                        }
                        continue;
                    }
                    Err(Full) => {
                        log::warn!("iced_kraxn: glyph atlas cannot hold one screen of text");
                        None
                    }
                },
                None => None,
            };
            let _ = self.atlas.glyphs.insert(key, entry);
        }
    }

    /// Uploads the frame's images that have no texture yet, then drops the
    /// least recently drawn textures beyond [`MAX_IMAGE_TEXTURES`]. An image
    /// larger than the device's textures is not drawn.
    fn stage_images(&mut self, frame: &Frame, device: &wgpu::Device, queue: &wgpu::Queue) {
        self.texture_clock += 1;
        let clock = self.texture_clock;
        let max_side = device.limits().max_texture_dimension_2d;
        for image in &frame.images {
            if let Some(texture) = self.textures.get_mut(&image.image) {
                texture.used = clock;
                continue;
            }
            let pixels = &image.pixels;
            if pixels.width == 0
                || pixels.height == 0
                || pixels.width > max_side
                || pixels.height > max_side
            {
                continue;
            }
            let texture = ImageTexture::upload(device, queue, &self.atlas, pixels, clock);
            let _ = self.textures.insert(image.image, texture);
        }
        while self.textures.len() > MAX_IMAGE_TEXTURES {
            let oldest = self
                .textures
                .iter()
                .filter(|(_, texture)| texture.used != clock)
                .min_by_key(|(_, texture)| texture.used)
                .map(|(key, _)| *key);
            let Some(oldest) = oldest else {
                break;
            };
            let _ = self.textures.remove(&oldest);
        }
    }

    fn build_row(
        &self,
        frame: &Frame,
        row: &FrameRow,
        shaped: &ShapedRow,
        layout: &LayoutKey,
        scale: f32,
    ) -> RowInstances {
        let cell_width = layout.cell_width as f32;
        let cell_height = layout.cell_height as f32;
        let baseline = layout.baseline as f32;
        let palette = &frame.palette;
        let mut instances = RowInstances::default();

        for span in &row.spans {
            let (fg, bg) = span_colors(&span.style, palette);
            let x = f32::from(span.start_col) * cell_width;
            let width = f32::from(span.cell_count) * cell_width;

            if bg != palette.background {
                instances.backgrounds.push(QuadInstance {
                    rect: [x, 0.0, width, cell_height],
                    color: shader_color(bg, 1.0),
                    kind: KIND_SOLID,
                    padding: [0; 3],
                });
            }

            if span.style.flags.has(StyleFlags::INVISIBLE) {
                continue;
            }

            let line_color = span
                .style
                .underline_color
                .map_or(fg, |color| resolve(color, palette));
            let thickness = (frame.metrics.underline_thickness * scale).round().max(1.0);
            let underline_top = (frame.metrics.underline_offset * scale).round();
            let line = |rect: [f32; 4], kind: u32| QuadInstance {
                rect,
                color: shader_color(line_color, 1.0),
                kind,
                padding: [0; 3],
            };
            match span.style.underline {
                Underline::None => {}
                Underline::Single => instances
                    .decorations
                    .push(line([x, underline_top, width, thickness], KIND_SOLID)),
                Underline::Double => {
                    for offset in [0.0, thickness * 2.0] {
                        let top = (underline_top + offset).min(cell_height - thickness);
                        instances
                            .decorations
                            .push(line([x, top, width, thickness], KIND_SOLID));
                    }
                }
                Underline::Curly => instances.decorations.push(line(
                    [
                        x,
                        (underline_top - thickness).max(0.0),
                        width,
                        (thickness * 3.0).min(cell_height),
                    ],
                    KIND_CURLY,
                )),
                Underline::Dotted => instances
                    .decorations
                    .push(line([x, underline_top, width, thickness], KIND_DOTTED)),
                Underline::Dashed => instances
                    .decorations
                    .push(line([x, underline_top, width, thickness], KIND_DASHED)),
            }

            if span.style.flags.has(StyleFlags::STRIKETHROUGH) {
                instances.decorations.push(QuadInstance {
                    rect: [
                        x,
                        (frame.metrics.strikethrough_offset * scale).round(),
                        width,
                        thickness,
                    ],
                    color: shader_color(fg, 1.0),
                    kind: KIND_SOLID,
                    padding: [0; 3],
                });
            }
        }

        for glyph in &shaped.glyphs {
            let Some(span) = row.spans.get(glyph.span as usize) else {
                continue;
            };
            if span.style.flags.has(StyleFlags::INVISIBLE) {
                continue;
            }
            let Some(Some(entry)) = self.atlas.glyphs.get(&glyph.key) else {
                continue;
            };
            let (fg, _) = span_colors(&span.style, palette);

            let left = f32::from(glyph.col) * cell_width + glyph.x as f32 + entry.left;
            let top = baseline + glyph.y as f32 - entry.top;
            instances.glyphs.push(GlyphInstance {
                rect: [left, top, entry.size[0], entry.size[1]],
                uv: entry.uv,
                color: shader_color(fg, 1.0),
                flags: if entry.color { FLAG_COLOR_GLYPH } else { 0 },
                padding: [0; 3],
            });
        }

        instances
    }
}

impl QuadInstance {
    fn offset_y(&self, top: f32) -> QuadInstance {
        QuadInstance {
            rect: [self.rect[0], self.rect[1] + top, self.rect[2], self.rect[3]],
            ..*self
        }
    }
}

impl GlyphInstance {
    fn offset_y(&self, top: f32) -> GlyphInstance {
        GlyphInstance {
            rect: [self.rect[0], self.rect[1] + top, self.rect[2], self.rect[3]],
            ..*self
        }
    }
}

/// One colour-glyph instance per frame image that has a texture, grouped by
/// image, and the runs of instances per texture.
fn image_instances(
    frame: &Frame,
    textures: &HashMap<ImageHash, ImageTexture>,
    cell_width: f32,
    cell_height: f32,
) -> (Vec<GlyphInstance>, Vec<(ImageHash, Range<u32>)>) {
    let mut placed: Vec<(ImageHash, GlyphInstance)> = frame
        .images
        .iter()
        .filter(|image| textures.contains_key(&image.image))
        .map(|image| {
            let rect = [
                f32::from(image.start_col) * cell_width,
                f32::from(image.row) * cell_height,
                f32::from(image.cell_count) * cell_width,
                cell_height,
            ];
            let width = image.pixels.width as f32;
            let height = image.pixels.height as f32;
            let [x0, y0, x1, y1] = image.source;
            let instance = GlyphInstance {
                rect,
                uv: [
                    x0 / width,
                    y0 / height,
                    (x1 - x0) / width,
                    (y1 - y0) / height,
                ],
                color: [1.0; 4],
                flags: FLAG_COLOR_GLYPH,
                padding: [0; 3],
            };
            (image.image, instance)
        })
        .collect();
    placed.sort_by_key(|(key, _)| *key);

    let mut draws: Vec<(ImageHash, Range<u32>)> = Vec::new();
    for (index, (key, _)) in placed.iter().enumerate() {
        let index = index as u32;
        match draws.last_mut() {
            Some((last, range)) if last == key => range.end = index + 1,
            _ => draws.push((*key, index..index + 1)),
        }
    }
    let instances = placed.into_iter().map(|(_, instance)| instance).collect();
    (instances, draws)
}

// --------------------------------------------------------------- shaping ---

fn shape_row(
    buffer: &mut cosmic_text::Buffer,
    fonts: &mut cosmic_text::FontSystem,
    font: Font,
    spans: &[CellSpan],
    scale: f32,
) -> ShapedRow {
    if spans.is_empty() {
        return ShapedRow::default();
    }

    // Byte offset in the concatenated line -> grid column, so a glyph lands
    // in the cell the terminal counted for it rather than wherever the
    // shaper's advances happened to put it.
    let mut columns: Vec<u16> = Vec::new();
    let mut pieces: Vec<(&str, cosmic_text::Attrs<'_>)> = Vec::with_capacity(spans.len());
    for (index, span) in spans.iter().enumerate() {
        let base = columns.len();
        columns.resize(base + span.text.len(), 0);
        for (offset, ch, col) in char_columns(span) {
            for slot in columns
                .iter_mut()
                .skip(base + offset)
                .take(ch.len_utf8().max(1))
            {
                *slot = col;
            }
        }
        pieces.push((span.text.as_str(), attrs(font, &span.style).metadata(index)));
    }

    buffer.set_rich_text(
        fonts,
        pieces,
        &attrs(font, &CellStyle::default()),
        cosmic_text::Shaping::Advanced,
        None,
    );

    let mut shaped = ShapedRow::default();
    for run in buffer.layout_runs() {
        for glyph in run.glyphs {
            let Some(col) = columns.get(glyph.start).copied() else {
                continue;
            };
            // Placement is ours: only the glyph's own offsets within its
            // cluster survive, never the shaper's running advance.
            let physical = glyph.physical((-glyph.x * scale, 0.0), scale);
            shaped.glyphs.push(ShapedGlyph {
                span: glyph.metadata as u32,
                col,
                key: physical.cache_key,
                x: physical.x,
                y: physical.y,
            });
        }
    }
    shaped
}

fn attrs(font: Font, style: &CellStyle) -> cosmic_text::Attrs<'static> {
    let mut attrs = to_attributes(font);
    if style.flags.has(StyleFlags::BOLD) {
        attrs = attrs.weight(cosmic_text::Weight::BOLD);
    }
    if style.flags.has(StyleFlags::ITALIC) {
        attrs = attrs.style(cosmic_text::Style::Italic);
    }
    attrs
}

// ---------------------------------------------------------------- colour ---

fn span_colors(style: &CellStyle, palette: &Palette) -> ([u8; 3], [u8; 3]) {
    // Bold in one of the eight base colours is drawn in the bright variant,
    // as xterm and WezTerm (`bold_brightens_ansi_colors`) do by default: a
    // shell prompt is bold and coloured, and without this it reads a shade
    // darker than in every other terminal.
    let fg = match style.fg {
        Color::Indexed(index @ 0..=7) if style.flags.has(StyleFlags::BOLD) => {
            Color::Indexed(index + 8)
        }
        other => other,
    };
    let mut fg = resolve(fg, palette);
    let mut bg = resolve(style.bg, palette);
    if style.flags.has(StyleFlags::REVERSE) {
        std::mem::swap(&mut fg, &mut bg);
    }
    if style.flags.has(StyleFlags::DIM) {
        fg = fg.map(|c| (u16::from(c) * 2 / 3) as u8);
    }
    (fg, bg)
}

/// Indexed colours below 16 come from the palette; the cube and the greys
/// are fixed by convention.
fn resolve(color: Color, palette: &Palette) -> [u8; 3] {
    match color {
        Color::Foreground => palette.foreground,
        Color::Background => palette.background,
        Color::Rgb(rgb) => rgb,
        Color::Indexed(index @ 0..=15) => palette.ansi[usize::from(index)],
        Color::Indexed(index @ 16..=231) => {
            let index = index - 16;
            [
                cube_level(index / 36),
                cube_level((index % 36) / 6),
                cube_level(index % 6),
            ]
        }
        Color::Indexed(index) => {
            let level = 8 + (index - 232) * 10;
            [level, level, level]
        }
    }
}

fn cube_level(step: u8) -> u8 {
    if step == 0 { 0 } else { 55 + step * 40 }
}

/// A colour as iced hands its own to a shader. iced renders gamma-corrected
/// (linear values on an sRGB surface) only without its `web-colors` feature,
/// which is on by default: then the surface is not sRGB and colours travel
/// as they are. Converting on our own account would be right on the one
/// surface and half as bright on the other, so the decision is iced's.
fn shader_color(rgb: [u8; 3], alpha: f32) -> [f32; 4] {
    iced_graphics::color::pack(iced::Color::from_rgba8(rgb[0], rgb[1], rgb[2], alpha)).components()
}

fn cursor_quads(frame: &Frame, cell_width: f32, cell_height: f32) -> Vec<QuadInstance> {
    let Some(cursor) = frame.cursor else {
        return Vec::new();
    };
    let solid_cursor = cursor.focused && cursor.shape != CursorShape::Hollow;
    let color = shader_color(
        frame.palette.cursor,
        if solid_cursor { CURSOR_ALPHA } else { 1.0 },
    );
    let x = f32::from(cursor.col) * cell_width;
    let y = f32::from(cursor.row) * cell_height;
    let thickness = (cell_height / 10.0).round().max(1.0);

    let solid = |rect: [f32; 4]| QuadInstance {
        rect,
        color,
        kind: KIND_SOLID,
        padding: [0; 3],
    };

    if !solid_cursor {
        // An unfocused pane shows where the cursor is without claiming it.
        return vec![
            solid([x, y, cell_width, thickness]),
            solid([x, y + cell_height - thickness, cell_width, thickness]),
            solid([x, y, thickness, cell_height]),
            solid([x + cell_width - thickness, y, thickness, cell_height]),
        ];
    }

    match cursor.shape {
        CursorShape::Block | CursorShape::Hollow => vec![solid([x, y, cell_width, cell_height])],
        CursorShape::Underline => vec![solid([
            x,
            y + cell_height - thickness,
            cell_width,
            thickness,
        ])],
        CursorShape::Bar => vec![solid([x, y, thickness, cell_height])],
    }
}
