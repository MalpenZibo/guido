//! Glyph coverage as a texture: the shape a frosted text cuts out of its
//! background.
//!
//! A container's backdrop blur is masked by a rounded rectangle, which the
//! composite shader can evaluate from four radii. Glyphs have no such formula —
//! the only thing that knows their shape is the rasterizer. So a text that asks
//! for a backdrop blur is shaped once into a texture, in white on nothing, and
//! the composite reads its alpha where it would otherwise evaluate an SDF.
//!
//! The mask is rasterized in the text's **own space** — the one the layout box
//! is written in, before any transform — and the composite carries each
//! fragment back into that space to find its texel, so the coverage is turned
//! and stretched with the letters rather than laid over them square. What the
//! transform decides is only where the mask is read, never how it is made, so
//! one rasterization serves a whole animation.
//!
//! Shaping mirrors whatever will draw the glyphs over the frost exactly — same
//! metrics, same width, same offset — because two shapings that disagree break
//! their lines in different places, and the frost then lands beside a letter
//! that wrapped elsewhere. Every path shapes in the width the text was laid out
//! in, in the same height — [`text::buffer_height`](super::text::buffer_height),
//! whether [`text`](super::text) draws it upright or
//! [`text_quad`](super::text_quad) draws it transformed — and places it with
//! the same offset.
//!
//! Colour is deliberately absent from the cache key: the frost of a white label
//! and a red one is the same hole.

use std::cell::Cell;
use std::rc::Rc;

use glyphon::{
    Cache, Color as GlyphonColor, ColorMode, FontSystem, Resolution, SwashCache, TextArea,
    TextAtlas, TextBounds, TextRenderer, Viewport,
};
use rustc_hash::FxHashMap;
use wgpu::{Device, MultisampleState, Queue, TextureFormat};

use crate::render_stats::{self, Pipeline};
use crate::widgets::font::{FontFeatures, FontStyle, FontWeight};
use crate::widgets::{FontFamily, LineHeight, TextAlign};

/// Masks kept before the unused ones are dropped.
///
/// A surface frosting more than a handful of texts at once is not the case this
/// is for — each one costs a pass break — so the ceiling is low and the sweep
/// keeps whatever the current frame touched.
const MAX_CACHED: usize = 32;

/// Refuse a mask larger than this per side, in texels. The logical text that
/// allows is this over the density, so a HiDPI screen halves it and a transform
/// halves it again. A frost is an effect on a label, and an accidental one over
/// a full-screen text would allocate a second framebuffer with no warning.
const MAX_SIDE: u32 = 2048;

/// What a mask has to be rasterized from.
pub struct MaskSpec<'a> {
    pub text: &'a str,
    pub font_size: f32,
    pub font_family: FontFamily,
    pub font_weight: FontWeight,
    pub font_style: FontStyle,
    pub font_features: FontFeatures,
    pub line_height: LineHeight,
    /// Extra advance after every glyph, in logical pixels.
    pub letter_spacing: f32,
    /// The lines the text is cut to, when it is cut.
    pub fit: Option<super::text_measurer::LineFit>,
    /// Where each line sits across the buffer, as the letters over the frost
    /// have it.
    pub align: TextAlign,
    /// The height to shape an uncut text in, in the same texels as everything
    /// else here: [`text::buffer_height`](super::text::buffer_height) at the
    /// mask's density.
    pub buffer_height: f32,
    /// The width of the text's box, in texels: what the glyphs are placed
    /// across, by [`paint_offset`](super::text::paint_offset), as the letters
    /// over the frost are.
    pub box_width: f32,
    /// Mask size in texels: the frame the composite reads it over.
    pub size: (u32, u32),
    /// Where the glyph origin sits inside that frame, in texels — the slack the
    /// frame carries on every side so a descender or a contour has somewhere to
    /// reach.
    pub offset: (f32, f32),
    /// Texels per logical pixel: the surface scale, and
    /// [`TEXT_SUPERSAMPLE`](super::constants::TEXT_SUPERSAMPLE) times it when
    /// the transform stretches the mask over more pixels than it has texels.
    ///
    /// Whether it stretches, never by how much — so the mask a scale animation
    /// reads is rasterized twice over its length rather than once a frame.
    pub density: f32,
}

#[derive(PartialEq, Eq, Hash)]
struct MaskKey {
    text: String,
    font_size_bits: u32,
    weight: u16,
    style: FontStyle,
    features: FontFeatures,
    family: FontFamily,
    line_height: (u8, u32),
    letter_spacing_bits: u32,
    align: TextAlign,
    width: u32,
    height: u32,
    /// Truncated, and in the key because it decides which lines of an uncut
    /// text are laid out: two masks alike in every other field can still be
    /// shaped differently.
    buffer_height: u32,
    /// By its bits, because it places the glyphs and a mask has to sit exactly
    /// under them.
    box_width_bits: u32,
    /// The glyph origin inside the frame, in quarter texels. Quantised because
    /// it follows a stroke width, and a mask per unique float would never hit.
    offset: (i32, i32),
    /// The cut, which decides which letters the mask holds at all.
    fit: Option<super::text_measurer::LineFitKey>,
}

struct CachedMask {
    #[allow(dead_code)] // Held to keep the view alive.
    texture: wgpu::Texture,
    view: Rc<wgpu::TextureView>,
    last_used: Cell<u64>,
}

/// The glyphon side of a path that rasterizes one text at a time into a
/// texture of its own — a frosted text's mask here, a turned text's texture in
/// [`text_quad`](super::text_quad) — built on the first such text and not
/// before.
///
/// A `FontSystem` costs the application's font database, copied or scanned,
/// and the atlas is two textures before it holds a glyph: not a cost to put on every app for paths
/// most of them never take.
pub(super) struct Shaper {
    pub(super) font_system: FontSystem,
    pub(super) swash_cache: SwashCache,
    cache: Cache,
    pub(super) atlas: TextAtlas,
    /// One per text the frame draws into a texture, kept for the next frame.
    /// The frame's passes run when it is submitted, after every upload it
    /// queued: a vertex buffer or a viewport two texts shared would hold only
    /// the last one's by then.
    targets: Vec<Target>,
    /// How many of `targets` this frame has drawn with.
    drawn: usize,
}

/// What one text drawn into a texture writes ahead of its pass.
struct Target {
    renderer: TextRenderer,
    viewport: Viewport,
}

impl Shaper {
    pub(super) fn new(device: &Device, queue: &Queue, format: TextureFormat) -> Self {
        let font_system = crate::fonts::font_system();
        let cache = Cache::new(device);
        let atlas = TextAtlas::with_color_mode(device, queue, &cache, format, ColorMode::Web);

        Self {
            font_system,
            swash_cache: SwashCache::new(),
            cache,
            atlas,
            targets: Vec::new(),
            drawn: 0,
        }
    }

    /// Draw one text into `view`, cleared first, in a pass of `encoder`: the
    /// frame's, so a frame that draws a hundred texts into textures still
    /// submits once (#1004). Answers whether the text could be prepared at
    /// all.
    ///
    /// Each text has a renderer and a viewport of its own for the frame. The
    /// glyphs share the atlas, which is what keeps them apart: nothing a frame
    /// prepared is evicted before the next [`begin_frame`](Self::begin_frame),
    /// so the next text's uploads never land in a slot this one's pass reads.
    pub(super) fn draw(
        &mut self,
        device: &Device,
        queue: &Queue,
        encoder: &mut wgpu::CommandEncoder,
        area: glyphon::TextArea<'_>,
        view: &wgpu::TextureView,
        label: &str,
    ) -> bool {
        if self.drawn == self.targets.len() {
            self.targets.push(Target {
                renderer: TextRenderer::new(
                    &mut self.atlas,
                    device,
                    MultisampleState::default(),
                    None,
                ),
                viewport: Viewport::new(device, &self.cache),
            });
        }
        let target = &mut self.targets[self.drawn];
        let texture = view.texture();
        target.viewport.update(
            queue,
            Resolution {
                width: texture.width(),
                height: texture.height(),
            },
        );
        if let Err(e) = target.renderer.prepare(
            device,
            queue,
            &mut self.font_system,
            &mut self.atlas,
            &target.viewport,
            [area],
            &mut self.swash_cache,
        ) {
            log::error!("{label} prepare failed: {e:?}");
            return false;
        }
        self.drawn += 1;

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(label),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            match target
                .renderer
                .render(&self.atlas, &target.viewport, &mut pass)
            {
                Ok(()) => render_stats::record_draw_calls(Pipeline::Text, 1),
                Err(e) => log::error!("{label} render failed: {e:?}"),
            }
        }
        true
    }

    /// Before a frame draws with this. The frame before is submitted, so its
    /// glyphs stop being in use and this one may evict them rather than grow
    /// the atlas around them; and the renderers it needed past this one's
    /// first are let go — the first stays, or a frame turning one text would
    /// build one every time.
    pub(super) fn begin_frame(&mut self) {
        self.atlas.trim();
        self.targets.truncate(self.drawn.max(1));
        self.drawn = 0;
    }
}

/// Rasterizes glyph coverage, and remembers it.
pub struct TextMaskRenderer {
    shaper: Option<Shaper>,
    format: TextureFormat,
    masks: FxHashMap<MaskKey, Rc<CachedMask>>,
    frame_gen: u64,
}

impl TextMaskRenderer {
    pub fn new(format: TextureFormat) -> Self {
        Self {
            shaper: None,
            format,
            masks: FxHashMap::default(),
            frame_gen: 0,
        }
    }

    /// Note a new frame, and drop masks nothing has asked for in a while.
    pub fn begin_frame(&mut self) {
        if let Some(shaper) = &mut self.shaper {
            shaper.begin_frame();
        }
        self.frame_gen += 1;
        if self.masks.len() > MAX_CACHED {
            let current = self.frame_gen;
            self.masks
                .retain(|_, mask| mask.last_used.get() + 1 >= current);
        }
    }

    /// The coverage of `spec`, rasterized or recalled.
    ///
    /// Rasterized in a pass of `encoder`, the frame's, recorded ahead of the
    /// pass that samples it.
    pub fn mask(
        &mut self,
        device: &Device,
        queue: &Queue,
        encoder: &mut wgpu::CommandEncoder,
        spec: &MaskSpec<'_>,
    ) -> Option<Rc<wgpu::TextureView>> {
        let (width, height) = spec.size;
        if spec.text.is_empty() || width == 0 || height == 0 {
            return None;
        }
        if width > MAX_SIDE || height > MAX_SIDE {
            log::warn!(
                "text backdrop blur skipped: mask would be {width}x{height}, over the {MAX_SIDE} limit"
            );
            return None;
        }

        let font_size = spec.font_size * spec.density;
        let weight = super::text::drawn_weight(spec.font_weight);
        let key = MaskKey {
            text: spec.text.to_owned(),
            font_size_bits: font_size.to_bits(),
            weight: weight.0,
            style: spec.font_style,
            features: spec.font_features,
            family: spec.font_family,
            line_height: spec.line_height.key(),
            letter_spacing_bits: spec.letter_spacing.to_bits(),
            align: spec.align,
            width,
            height,
            buffer_height: spec.buffer_height as u32,
            box_width_bits: spec.box_width.to_bits(),
            offset: (
                (spec.offset.0 * 4.0).round() as i32,
                (spec.offset.1 * 4.0).round() as i32,
            ),
            fit: spec.fit.map(|fit| fit.key()),
        };

        if let Some(cached) = self.masks.get(&key) {
            cached.last_used.set(self.frame_gen);
            return Some(Rc::clone(&cached.view));
        }

        let format = self.format;
        let shaper = self
            .shaper
            .get_or_insert_with(|| Shaper::new(device, queue, format));

        // Shaped the way the on-screen text is shaped, or the hole would not be
        // the shape of the letters that land in it.
        let buffer = super::text::shape(
            &mut shaper.font_system,
            spec.text,
            font_size,
            spec.font_family,
            spec.font_weight,
            spec.font_style,
            spec.font_features,
            spec.line_height,
            spec.letter_spacing,
            spec.align,
            (Some(spec.box_width), Some(spec.buffer_height)),
            spec.fit,
            spec.density,
        )
        .0;

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Text Mask"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());

        let area = TextArea {
            buffer: &buffer,
            left: spec.offset.0 + super::text::paint_offset(&buffer, spec.box_width, spec.align),
            top: spec.offset.1,
            scale: 1.0,
            bounds: TextBounds {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            },
            // Opaque white: what is wanted is coverage, and a translucent text
            // would otherwise thin its own hole.
            default_color: GlyphonColor::rgb(255, 255, 255),
            custom_glyphs: &[],
        };

        if !shaper.draw(device, queue, encoder, area, &view, "Text Mask") {
            return None;
        }

        let view = Rc::new(view);
        self.masks.insert(
            key,
            Rc::new(CachedMask {
                texture,
                view: Rc::clone(&view),
                last_used: Cell::new(self.frame_gen),
            }),
        );
        Some(view)
    }
}

/// The glyph atlas behind the masks holds one frame's glyphs, not every
/// frame's — see `the_glyph_atlas_holds_a_frame_not_a_history` in `text.rs`, whose pages this
/// frosts.
#[cfg(test)]
mod the_glyph_atlas_holds_a_frame_not_a_history {
    use super::{MaskSpec, Shaper, TextMaskRenderer};
    use crate::renderer::GpuContext;
    use crate::renderer::text::the_glyph_atlas_holds_a_frame_not_a_history::{
        holds_one_page, page,
    };
    use crate::renderer::types::TextEntry;
    use crate::transform::Transform;

    /// A renderer drawing with the vendored font.
    pub(super) fn renderer(gpu: &GpuContext) -> TextMaskRenderer {
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let mut renderer = TextMaskRenderer::new(format);
        let mut shaper = Shaper::new(&gpu.device, &gpu.queue, format);
        shaper.font_system = crate::renderer::text::vendored_font_system();
        renderer.shaper = Some(shaper);
        renderer
    }

    /// The mask of `entry`, upright and filling its box.
    pub(super) fn spec(entry: &TextEntry) -> MaskSpec<'_> {
        MaskSpec {
            text: &entry.text,
            font_size: entry.font_size,
            font_family: entry.font_family,
            font_weight: entry.font_weight,
            font_style: entry.font_style,
            font_features: entry.font_features,
            line_height: entry.line_height,
            letter_spacing: entry.letter_spacing,
            fit: None,
            align: entry.align,
            buffer_height: entry.rect.height,
            box_width: entry.rect.width,
            size: (entry.rect.width as u32, entry.rect.height as u32),
            offset: (0.0, 0.0),
            density: 1.0,
        }
    }

    /// The atlas a fresh renderer holds after frosting `frames`, one frame
    /// each — and only the atlas: the masks it rasterized are given back
    /// before the device is asked.
    fn atlas_after(gpu: &GpuContext, frames: &[String]) -> isize {
        let before = gpu.texture_bytes();
        let mut renderer = renderer(gpu);
        for text in frames {
            renderer.begin_frame();
            let entry = page(text, Transform::IDENTITY);
            let mut encoder = gpu.device.create_command_encoder(&Default::default());
            let mask = renderer.mask(&gpu.device, &gpu.queue, &mut encoder, &spec(&entry));
            assert!(mask.is_some(), "a frame's mask was not made");
            gpu.queue.submit([encoder.finish()]);
        }
        renderer.masks.clear();
        gpu.texture_bytes() - before
    }

    #[test]
    fn a_frosted_text_that_changes_every_frame_needs_no_more_atlas_than_one_frame() {
        holds_one_page(atlas_after);
    }
}

/// The masks a frame frosts are drawn from the frame's own encoder, as the
/// texts it turns are — see `a_frame_takes_no_encoder_per_text` in
/// `text_quad.rs`.
#[cfg(all(test, feature = "render-stats"))]
mod a_frame_takes_no_encoder_per_mask {
    use super::the_glyph_atlas_holds_a_frame_not_a_history::{renderer, spec};
    use crate::renderer::GpuContext;
    use crate::renderer::text::the_glyph_atlas_holds_a_frame_not_a_history::page;
    use crate::transform::Transform;

    #[test]
    fn twenty_frosted_texts_in_one_frame_make_no_encoder_of_their_own() {
        let Some(gpu) = crate::or_skip(GpuContext::try_new()) else {
            return;
        };
        let mut renderer = renderer(&gpu);
        crate::render_stats::reset_stats();

        renderer.begin_frame();
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        for n in 0..20 {
            let entry = page(&format!("label {n}"), Transform::IDENTITY);
            let mask = renderer.mask(&gpu.device, &gpu.queue, &mut encoder, &spec(&entry));
            assert!(mask.is_some(), "mask {n} was not made");
        }

        assert_eq!(
            crate::render_stats::get_stats().submits,
            0,
            "frosting 20 texts submitted on its own, not in the frame"
        );
    }
}
