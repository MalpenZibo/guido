//! Textured quad rendering for images with transform support.
//!
//! This module renders images as textured quads with full transform support
//! (rotation, scale, translate). Textures are cached for performance.

use std::borrow::Cow;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustc_hash::FxHashMap;
use wgpu::{
    BindGroup, Device, Extent3d, Queue, RenderPass, Texture, TextureDimension, TextureFormat,
    TextureUsages,
};

use super::commands::DrawCommand;
use super::constants::SVG_QUALITY_MULTIPLIER;
use super::flatten::FlattenedCommand;
use super::image_atlas::{AtlasEntry, ImageAtlas};
use super::textured_quad::{QuadDraw, TexturedQuadPipeline};
use super::textured_vertex::{NO_TINT, QuadClip, TexturedVertex};
use crate::image_decode::{DecodeKey, DecodedImage, Extent, SampledBytes, SvgRaster};
use crate::render_stats::Pipeline;
use crate::widgets::Color;
use crate::widgets::Rect;
use crate::widgets::image::{ContentFit, ImageSource};

/// A prepared image quad ready for rendering: the texture it samples, and
/// where its corners are among the frame's quads.
pub struct PreparedImageQuad {
    /// What it samples through: its cached texture's, or a composite's.
    bind_group: Rc<BindGroup>,
    /// The cached texture, held until the frame is drawn — an image evicted
    /// while a quad still names it keeps its place on its atlas page until
    /// then. `None` for a composite, whose texture the renderer holds.
    _texture: Option<Rc<CachedTexture>>,
    quad: u32,
}

/// A texture something else drew — a layer's, or a video's — as the image
/// bucket lays it down: what to sample it through, where its texels land in the
/// node's own space, and which of them to read.
pub(super) struct Composite {
    pub(super) bind_group: Rc<BindGroup>,
    pub(super) rect: Rect,
    /// `(u_min, v_min, u_max, v_max)`.
    pub(super) uv: (f32, f32, f32, f32),
}

impl QuadDraw for PreparedImageQuad {
    fn bind_group(&self) -> &Rc<BindGroup> {
        &self.bind_group
    }

    fn quad(&self) -> u32 {
        self.quad
    }
}

/// Where a cached image's texels live.
enum Backing {
    /// A texture of its own: an image larger than an atlas page takes.
    Own(Texture),
    /// A place on a shared page, given back when this is dropped.
    Atlas(AtlasEntry),
}

/// Cached texture data.
struct CachedTexture {
    backing: Backing,
    /// The bind group it is drawn through: its own texture's, or its page's.
    /// Made with the texture or the page and kept with it, so drawing it again
    /// makes nothing, and every image on one page draws through the same one.
    bind_group: Rc<BindGroup>,
    /// Its texels within that texture, `[x, y, width, height]` in texture
    /// coordinates — all of it, for a texture of its own.
    uv_rect: [f32; 4],
    /// The part of the image those texels hold, `[u_min, v_min, u_max,
    /// v_max]` in fractions of it: all of it, but for the middle of an SVG
    /// that `Cover` cropped.
    holds: [f32; 4],
    /// Original intrinsic dimensions
    intrinsic_width: f32,
    intrinsic_height: f32,
    /// When a frame last drew it. A `Cell` because the frame that draws it
    /// holds it through an `Rc` already.
    last_used: Cell<Instant>,
    /// The source and raster it was uploaded from, whose pixels went with the
    /// upload: the decode cache is told when this texture goes.
    decoded_from: Option<(DecodeKey, Extent)>,
}

impl CachedTexture {
    /// What it costs on the GPU, counted against the cache's budget.
    fn bytes(&self) -> usize {
        match &self.backing {
            Backing::Own(texture) => texture_bytes(texture),
            Backing::Atlas(entry) => entry.bytes(),
        }
    }
}

impl Drop for CachedTexture {
    fn drop(&mut self) {
        if let Some((key, extent)) = self.decoded_from.take() {
            crate::image_decode::texture_evicted(key, extent);
        }
    }
}

/// Cache key for image textures: the source, and which of its rasters.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    source: SourceKey,
    extent: Extent,
}

/// Which source a texture is of.
///
/// A source that decodes is its decode entry: `DecodeKey` settled whether two
/// sources are one when the entry was made, so finding its texture reads none
/// of its bytes. Raw pixels have no entry and are their own buffer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SourceKey {
    Decoded(DecodedImage),
    Rgba(RgbaKey),
}

impl SourceKey {
    /// `None` for a source that decodes and has no entry to name it by.
    fn of(source: &ImageSource, decoded: Option<&DecodedImage>) -> Option<Self> {
        match source {
            ImageSource::Rgba {
                width,
                height,
                pixels,
            } => Some(Self::Rgba(RgbaKey {
                width: *width,
                height: *height,
                pixels: SampledBytes(pixels.clone()),
            })),
            _ => decoded.cloned().map(Self::Decoded),
        }
    }

    /// Whether nothing but this key holds the source, so no image can draw it
    /// again. Only raw pixels can be orphaned: a decode entry outlives every
    /// texture of it.
    fn orphaned(&self) -> bool {
        matches!(self, Self::Rgba(key) if Arc::strong_count(&key.pixels.0) == 1)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RgbaKey {
    width: u32,
    height: u32,
    pixels: SampledBytes,
}

/// The raster to make of an SVG of `intrinsic` size.
///
/// The raster is made at the size `fit` draws the SVG at in a box of
/// `box_size` logical pixels, rather than at its intrinsic size: a 16px
/// weather icon with a 104px viewBox costs a 16px raster, not a 104px one,
/// which is both faster and sharper. `Contain` scales by the smaller of the
/// box's ratios to the image, `Cover` by the larger and keeps only the middle
/// its box shows, and `Fill` by each axis's own, stretching the image in the
/// raster as it is stretched on screen. `None` draws it at its intrinsic size,
/// whatever the box. `scale` carries transform scale, HiDPI factor and the
/// quality multiplier.
///
/// Both are quantized first — the scale to quarters, the box to whole pixels —
/// so a scale animation asks for a raster per step rather than per frame. The
/// part a `Cover` raster keeps is the exception: it follows the box as it is,
/// because the draw crops by that box, and a raster cut to the rounded one
/// could hold less than the draw reads.
fn svg_extent(
    (width, height): (f32, f32),
    scale: f32,
    fit: ContentFit,
    (box_width, box_height): (f32, f32),
    limit: u32,
) -> Option<SvgRaster> {
    let scale = (scale * 4.0).round() / 4.0;
    let (across, down) = (box_width.round() / width, box_height.round() / height);
    // How much the document is scaled on each axis, and what part of it the
    // box shows.
    let ((fit_x, fit_y), shown) = match fit {
        _ if box_width < 1.0 || box_height < 1.0 => ((1.0, 1.0), (1.0, 1.0)),
        ContentFit::None => ((1.0, 1.0), (1.0, 1.0)),
        ContentFit::Contain => {
            let fit = across.min(down);
            ((fit, fit), (1.0, 1.0))
        }
        ContentFit::Cover => {
            // What the box shows is the draw's to say, which crops by the box
            // it has rather than the one rounded here.
            let (across_exact, down_exact) = (box_width / width, box_height / height);
            let shown_of = across_exact.max(down_exact);
            let fit = across.max(down);
            ((fit, fit), (across_exact / shown_of, down_exact / shown_of))
        }
        ContentFit::Fill => ((across, down), (1.0, 1.0)),
    };
    let whole = (width * scale * fit_x, height * scale * fit_y);
    let shrink = (limit as f32 / (whole.0 * shown.0).max(whole.1 * shown.1)).min(1.0);
    let whole = ((whole.0 * shrink).ceil(), (whole.1 * shrink).ceil());
    // Rounded up from the whole raster's own pixels, so it holds at least
    // what the box shows.
    let size = (
        (whole.0 * shown.0).ceil().min(whole.0),
        (whole.1 * shown.1).ceil().min(whole.1),
    );
    (size.0 >= 1.0 && size.1 >= 1.0).then(|| SvgRaster {
        size: ((size.0 as u32).min(limit), (size.1 as u32).min(limit)),
        whole: (whole.0 as u32, whole.1 as u32),
    })
}

/// The part of an SVG `raster` holds, in fractions of the image: the middle
/// `size` of its `whole`.
fn held_part(SvgRaster { size, whole }: SvgRaster) -> [f32; 4] {
    let margin = |size: u32, whole: u32| (1.0 - size as f32 / whole as f32) / 2.0;
    let (u, v) = (margin(size.0, whole.0), margin(size.1, whole.1));
    [u, v, 1.0 - u, 1.0 - v]
}

/// Where the part `[u_min, v_min, u_max, v_max]` of an image falls in the
/// texels of a texture that `holds` only some of it. A crop reaching past what
/// they hold — an older raster, drawn while the one for a new box is on the
/// worker — is clamped to it, so the part the texels hold is stretched over
/// the crop rather than read past into an atlas neighbour.
fn uv_within(
    (u_min, v_min, u_max, v_max): (f32, f32, f32, f32),
    [h_u_min, h_v_min, h_u_max, h_v_max]: [f32; 4],
) -> (f32, f32, f32, f32) {
    let u = |u: f32| (u.clamp(h_u_min, h_u_max) - h_u_min) / (h_u_max - h_u_min);
    let v = |v: f32| (v.clamp(h_v_min, h_v_max) - h_v_min) / (h_v_max - h_v_min);
    (u(u_min), v(v_min), u(u_max), v(v_max))
}

/// Calculate the display rect and UV coordinates based on content fit.
pub(super) fn display_rect_and_uv(
    rect: &Rect,
    intrinsic_width: f32,
    intrinsic_height: f32,
    content_fit: ContentFit,
) -> (Rect, (f32, f32, f32, f32)) {
    let img_width = intrinsic_width;
    let img_height = intrinsic_height;
    let img_aspect = img_width / img_height;
    let widget_aspect = rect.width / rect.height;

    match content_fit {
        ContentFit::Fill => {
            // Stretch to fill - use full rect and full UV
            (*rect, (0.0, 0.0, 1.0, 1.0))
        }
        ContentFit::Contain => {
            // Fit within bounds, preserving aspect ratio (letterbox/pillarbox)
            let (scaled_w, scaled_h) = if widget_aspect > img_aspect {
                // Widget is wider - fit to height, center horizontally
                (rect.height * img_aspect, rect.height)
            } else {
                // Widget is taller - fit to width, center vertically
                (rect.width, rect.width / img_aspect)
            };
            let offset_x = (rect.width - scaled_w) / 2.0;
            let offset_y = (rect.height - scaled_h) / 2.0;
            (
                Rect::new(rect.x + offset_x, rect.y + offset_y, scaled_w, scaled_h),
                (0.0, 0.0, 1.0, 1.0),
            )
        }
        ContentFit::Cover => {
            // Cover bounds, cropping as needed (adjust UV to crop)
            let (u_min, v_min, u_max, v_max) = if widget_aspect > img_aspect {
                // Widget is wider - crop top/bottom
                let visible_height = img_aspect / widget_aspect;
                let v_offset = (1.0 - visible_height) / 2.0;
                (0.0, v_offset, 1.0, v_offset + visible_height)
            } else {
                // Widget is taller - crop left/right
                let visible_width = widget_aspect / img_aspect;
                let u_offset = (1.0 - visible_width) / 2.0;
                (u_offset, 0.0, u_offset + visible_width, 1.0)
            };
            (*rect, (u_min, v_min, u_max, v_max))
        }
        ContentFit::None => {
            // Use intrinsic size, centered in widget
            let offset_x = (rect.width - img_width) / 2.0;
            let offset_y = (rect.height - img_height) / 2.0;
            (
                Rect::new(rect.x + offset_x, rect.y + offset_y, img_width, img_height),
                (0.0, 0.0, 1.0, 1.0),
            )
        }
    }
}

/// Fit premultiplied pixels within the texture limit.
fn resized_raster(width: u32, height: u32, rgba: &[u8], limit: u32) -> Option<(u32, u32, Vec<u8>)> {
    let source = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(width, height, rgba)?;
    let longest = width.max(height) as u64;
    if longest == 0 || limit == 0 {
        return None;
    }
    let new_width = ((width as u64 * limit as u64 + longest / 2) / longest).max(1) as u32;
    let new_height = ((height as u64 * limit as u64 + longest / 2) / longest).max(1) as u32;
    let pixels = image::imageops::resize(
        &source,
        new_width,
        new_height,
        image::imageops::FilterType::Triangle,
    );
    Some((new_width, new_height, pixels.into_raw()))
}

fn raster_upload_pixels(
    width: u32,
    height: u32,
    rgba: &[u8],
    limit: u32,
) -> Option<(u32, u32, Cow<'_, [u8]>)> {
    if width == 0 || height == 0 {
        return None;
    }
    if width > limit || height > limit {
        let Some((w, h, pixels)) = resized_raster(width, height, rgba, limit) else {
            log::warn!("Failed to resize image {width}x{height} to texture limit {limit}");
            return None;
        };
        log::warn!("Resized image {width}x{height} to {w}x{h} for texture limit {limit}");
        Some((w, h, Cow::Owned(pixels)))
    } else {
        Some((width, height, Cow::Borrowed(rgba)))
    }
}

/// A texture of its own, for an image too large for an atlas page.
///
/// `Rgba8Unorm`, like the pages, so colours pass through without an sRGB
/// conversion.
fn own_texture(device: &Device, queue: &Queue, width: u32, height: u32, rgba: &[u8]) -> Texture {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Image Texture"),
        size: Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: TextureFormat::Rgba8Unorm,
        usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4 * width),
            rows_per_image: Some(height),
        },
        Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    texture
}

/// Renderer for images as textured quads.
pub struct ImageQuadRenderer {
    /// Pipeline, layout, sampler and index buffer — shared with the text
    /// renderer, which draws the same quad from a different texture.
    quad: TexturedQuadPipeline,

    /// The pages small images are packed onto.
    atlas: ImageAtlas,
    // Texture cache
    texture_cache: FxHashMap<CacheKey, Rc<CachedTexture>>,
    texture_limit: u32,
    /// The size of the raster each SVG source was last drawn from: what is
    /// drawn, stretched, while a new size is on its way.
    last_svg_raster: FxHashMap<DecodedImage, Extent>,
    /// When the frame being prepared started: what a texture drawn in it is
    /// stamped with.
    frame_started: Instant,
    /// The sum of every cached texture's `bytes`.
    cached_bytes: usize,
    /// How many times an image has been drawn as something other than what
    /// it will settle into — not at all, while its pixels are on their way, or
    /// from an SVG's last raster while a new size is. Only ever counts up.
    ///
    /// A layer drawn while this moved has to be drawn again: its texture
    /// holds the picture as it was, and the frame the pixels land in may
    /// not change a single command inside it.
    unsettled: u64,
}

/// What a quad's vertices carry for its opacity and its tint. A tint's own
/// alpha fades the image as an opacity would.
fn opacity_and_tint(opacity: f32, tint: Option<Color>) -> (f32, [f32; 4]) {
    match tint {
        Some(c) => (opacity * c.a, [c.r, c.g, c.b, 1.0]),
        None => (opacity, NO_TINT),
    }
}

/// How long a texture no frame has drawn is kept once the cache is past its
/// budget. One drawn more recently is never evicted — the cache grows past its
/// budget instead — because a raster texture's pixels went with its upload: an
/// image still in view whose texture was evicted is blank until it is decoded
/// again, and evicting it every frame would decode it every frame.
const KEEP_UNUSED: Duration = Duration::from_secs(1);

/// The bytes `texture` holds on the GPU, every mip level of it.
fn texture_bytes(texture: &Texture) -> usize {
    let size = texture.size();
    let texel = texture.format().block_copy_size(None).unwrap_or(4) as usize;
    (0..texture.mip_level_count())
        .map(|level| {
            let width = (size.width >> level).max(1) as usize;
            let height = (size.height >> level).max(1) as usize;
            width * height * texel
        })
        .sum()
}

impl ImageQuadRenderer {
    pub fn new(
        device: &Device,
        format: TextureFormat,
        clip_records: &wgpu::BindGroupLayout,
    ) -> Self {
        Self {
            quad: TexturedQuadPipeline::new(device, format, clip_records, "ImageQuad"),
            atlas: ImageAtlas::default(),
            texture_cache: FxHashMap::default(),
            texture_limit: device.limits().max_texture_dimension_2d,
            last_svg_raster: FxHashMap::default(),
            frame_started: Instant::now(),
            cached_bytes: 0,
            unsettled: 0,
        }
    }

    /// How many images have been drawn unsettled so far — see the field.
    pub(super) fn unsettled(&self) -> u64 {
        self.unsettled
    }

    /// Bind a texture a [`Composite`] is to name for sampling by this pipeline,
    /// once per texture.
    pub(super) fn bind_texture(&self, device: &Device, view: &wgpu::TextureView) -> Rc<BindGroup> {
        self.quad.bind_texture(device, view, "Composite Bind Group")
    }

    /// Update screen dimensions for NDC conversion.
    pub fn set_screen_size(&mut self, width: f32, height: f32) {
        self.quad.set_screen_size(width, height);
    }

    /// Begin a new frame: what a texture drawn in it is stamped with.
    pub fn begin_frame(&mut self) {
        self.frame_started = Instant::now();
        self.quad.begin_frame();
    }

    /// Write this frame's image quads to the GPU, once they are all prepared.
    pub fn upload(&mut self, device: &Device, queue: &Queue) {
        self.quad.upload(device, queue);
    }

    /// Bring the cache back under `budget` bytes, once the frame has drawn
    /// what it draws.
    ///
    /// After the frame rather than before it, so every texture this frame drew
    /// is stamped as drawn now: before it, a surface that sat idle for longer
    /// than [`KEEP_UNUSED`] would have its own images evicted by the frame
    /// about to draw them.
    pub fn trim(&mut self, budget: usize) {
        // Before the budget is looked at: a page empties when the last frame's
        // quads let go of what was evicted from it, which is not this call.
        self.atlas.drop_empty_pages();
        // Under the budget too: the key holds the pixels, and would keep a
        // buffer the application let go for as long as its texture stayed.
        self.texture_cache.retain(|key, texture| {
            let orphaned = key.source.orphaned();
            if orphaned {
                self.cached_bytes -= texture.bytes();
            }
            !orphaned
        });
        if self.cached_bytes <= budget {
            return;
        }
        let mut idle: Vec<(Instant, CacheKey)> = self
            .texture_cache
            .iter()
            .filter(|(_, texture)| {
                self.frame_started
                    .saturating_duration_since(texture.last_used.get())
                    > KEEP_UNUSED
            })
            .map(|(key, texture)| (texture.last_used.get(), key.clone()))
            .collect();
        idle.sort_unstable_by_key(|(last_used, _)| *last_used);
        for (_, key) in idle {
            if self.cached_bytes <= budget {
                break;
            }
            if let Some(texture) = self.texture_cache.remove(&key) {
                self.cached_bytes -= texture.bytes();
                if let SourceKey::Decoded(decoded) = &key.source
                    && self.last_svg_raster.get(decoded) == Some(&key.extent)
                {
                    self.last_svg_raster.remove(decoded);
                }
            }
        }
    }

    /// How many textures are cached.
    #[cfg(feature = "testing")]
    pub(crate) fn texture_count(&self) -> usize {
        self.texture_cache.len()
    }

    /// Drop every texture, as eviction does, and say so as eviction does.
    #[cfg(feature = "testing")]
    pub(crate) fn forget_textures(&mut self) {
        self.texture_cache.clear();
        self.last_svg_raster.clear();
        self.cached_bytes = 0;
    }

    /// How many atlas pages there are.
    #[cfg(feature = "testing")]
    pub(crate) fn atlas_pages(&self) -> usize {
        self.atlas.pages()
    }

    /// Get or create a cached texture for the given source.
    ///
    /// `fit` and `box_size` — the box in logical pixels — are how the SVG is
    /// drawn, which its raster is sized to: see [`svg_extent`].
    ///
    /// An SVG with no raster of that size yet draws one now if it is small;
    /// a larger one is asked of the worker, and is drawn from the raster it
    /// was last drawn from until the new one lands.
    fn get_or_create_texture(
        &mut self,
        device: &Device,
        queue: &Queue,
        source: &ImageSource,
        render_scale: f32,
        (fit, box_size): (ContentFit, (f32, f32)),
        decoded: Option<&DecodedImage>,
    ) -> Option<Rc<CachedTexture>> {
        let extent = match decoded.and_then(DecodedImage::svg_size) {
            Some(size) => Some(svg_extent(
                size,
                render_scale,
                fit,
                box_size,
                self.texture_limit,
            )?),
            None => None,
        };
        let key = CacheKey {
            source: SourceKey::of(source, decoded)?,
            extent,
        };
        let texture = match self.texture_cache.get_key_value(&key) {
            Some((cached_key, cached)) => {
                let cached = cached.clone();
                // Equal pixels in a new buffer, and nothing else holds the old
                // one: keyed by the new one from now on, so the next lookup is
                // settled by the pointer and `trim` keeps a texture still drawn.
                if cached_key.source.orphaned() {
                    self.texture_cache.remove(&key);
                    self.texture_cache.insert(key.clone(), cached.clone());
                }
                Some(cached)
            }
            None => self.load_texture(device, queue, source, key.clone(), decoded),
        };
        let svg = extent.and(decoded);
        let texture = match texture {
            Some(texture) => {
                if let Some(svg) = svg
                    && self.last_svg_raster.get(svg) != Some(&extent)
                {
                    self.last_svg_raster.insert(svg.clone(), extent);
                }
                texture
            }
            None => {
                let last = svg
                    .and_then(|svg| self.last_svg_raster.get(svg))
                    .and_then(|&extent| {
                        self.texture_cache.get(&CacheKey {
                            source: key.source.clone(),
                            extent,
                        })
                    });
                match (last, decoded) {
                    (Some(last), _) => {
                        self.unsettled += 1;
                        last.clone()
                    }
                    (None, Some(decoded)) if extent.is_some() => {
                        decoded.drew_nothing();
                        return None;
                    }
                    (None, _) => return None,
                }
            }
        };
        texture.last_used.set(self.frame_started);
        Some(texture)
    }

    /// Upload a texture to the GPU, and cache it under `key`.
    ///
    /// A raster `Path` or `Bytes` source arrives already decoded and an SVG
    /// already rasterized — the worker in `image_decode` did that off the
    /// frame. Oversized rasters are resized here before upload. Taking the
    /// pixels for upload drops them from the cache. A raster source whose
    /// pixels were already taken has none left: this draws nothing and reports
    /// the texture missing, which sends the source back to the worker. An SVG
    /// with none of this size rasterizes them here if they are few, and asks
    /// the worker for them if not. Decoding a raster image or rasterizing a
    /// large SVG here instead is the stall that module exists to remove.
    fn load_texture(
        &mut self,
        device: &Device,
        queue: &Queue,
        source: &ImageSource,
        key: CacheKey,
        decoded: Option<&DecodedImage>,
    ) -> Option<Rc<CachedTexture>> {
        let mut texture = match source {
            ImageSource::Path(_) | ImageSource::Bytes(_) => {
                let Some(pixels) = decoded.and_then(DecodedImage::take) else {
                    crate::image_decode::texture_missing(source);
                    return None;
                };
                match self.upload_raster(device, queue, pixels.width, pixels.height, &pixels.rgba) {
                    Some(texture) => texture,
                    None => {
                        decoded?.upload_failed();
                        return None;
                    }
                }
            }
            ImageSource::Rgba {
                width,
                height,
                pixels,
            } => {
                let expected = (*width as usize)
                    .checked_mul(*height as usize)
                    .and_then(|v| v.checked_mul(4));
                if Some(pixels.len()) != expected {
                    log::warn!(
                        "Rgba image source size mismatch: {}x{} expects {:?} bytes, got {}",
                        width,
                        height,
                        expected,
                        pixels.len()
                    );
                    return None;
                }
                // Raw pixels are straight; the pipeline takes them
                // premultiplied.
                let pixels = crate::image_decode::premultiplied(pixels);
                self.upload_raster(device, queue, *width, *height, &pixels)?
            }
            ImageSource::SvgPath(_) | ImageSource::SvgBytes(_) => {
                let decoded = decoded?;
                let raster = key.extent?;
                let pixels = decoded.take_or_rasterize(key.extent)?;
                let mut texture = self.store(
                    device,
                    queue,
                    pixels.width,
                    pixels.height,
                    &pixels.rgba,
                    decoded.svg_size()?,
                )?;
                texture.holds = held_part(raster);
                texture
            }
        };
        texture.decoded_from = decoded.map(|decoded| (decoded.key().clone(), key.extent));

        let cached = Rc::new(texture);
        self.cached_bytes += cached.bytes();
        self.texture_cache.insert(key, cached.clone());
        Some(cached)
    }

    /// Upload raw RGBA8 pixel data to GPU.
    fn upload_raster(
        &mut self,
        device: &Device,
        queue: &Queue,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Option<CachedTexture> {
        let (upload_width, upload_height, rgba) =
            raster_upload_pixels(width, height, rgba, self.texture_limit)?;
        self.store(
            device,
            queue,
            upload_width,
            upload_height,
            &rgba,
            (width as f32, height as f32),
        )
    }

    /// Put `rgba`, `width` by `height` texels, where it will be drawn from: on
    /// an atlas page if it is small enough for one, in a texture of its own if
    /// not. `intrinsic` is the size the image lays out at, which for an SVG is
    /// not the size it was rasterized at.
    fn store(
        &mut self,
        device: &Device,
        queue: &Queue,
        width: u32,
        height: u32,
        rgba: &[u8],
        (intrinsic_width, intrinsic_height): (f32, f32),
    ) -> Option<CachedTexture> {
        let (backing, bind_group, uv_rect) = match self
            .atlas
            .insert(device, queue, &self.quad, width, height, rgba)
        {
            Some((entry, uv_rect)) => {
                let bind_group = entry.bind_group().clone();
                (Backing::Atlas(entry), bind_group, uv_rect)
            }
            None => {
                let texture = own_texture(device, queue, width, height, rgba);
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                let bind_group = self
                    .quad
                    .bind_texture(device, &view, "ImageQuad Bind Group");
                (Backing::Own(texture), bind_group, [0.0, 0.0, 1.0, 1.0])
            }
        };
        Some(CachedTexture {
            backing,
            bind_group,
            uv_rect,
            holds: [0.0, 0.0, 1.0, 1.0],
            intrinsic_width,
            intrinsic_height,
            last_used: Cell::new(self.frame_started),
            decoded_from: None,
        })
    }

    /// Prepare image commands for rendering, appending them to `out`.
    ///
    /// The caller's buffer rather than one of ours: every group's quads end up
    /// in the same frame-long `Vec` addressed by range, so a `Vec` returned
    /// here would be allocated per group only to be drained into that one.
    ///
    /// A layer's composite, and a video's frame, are in the same bucket, in
    /// paint order between the images around them: pictures something else has
    /// drawn, and `composite` says what each samples.
    pub(super) fn prepare(
        &mut self,
        device: &Device,
        queue: &Queue,
        commands: &[FlattenedCommand],
        scale_factor: f32,
        composite: &dyn Fn(&FlattenedCommand) -> Option<Composite>,
        out: &mut Vec<PreparedImageQuad>,
    ) {
        out.extend(commands.iter().filter_map(|cmd| {
            if !matches!(&*cmd.command, DrawCommand::Image { .. }) {
                let laid = composite(cmd)?;
                return Some(PreparedImageQuad {
                    bind_group: laid.bind_group,
                    _texture: None,
                    quad: self.push_quad(cmd, &laid.rect, laid.uv, scale_factor, None),
                });
            }
            self.prepare_single(device, queue, cmd, scale_factor)
        }));
    }

    /// Prepare a single image command.
    fn prepare_single(
        &mut self,
        device: &Device,
        queue: &Queue,
        cmd: &FlattenedCommand,
        scale_factor: f32,
    ) -> Option<PreparedImageQuad> {
        let (source, decoded, rect, content_fit, tint) = match &*cmd.command {
            DrawCommand::Image {
                source,
                decoded,
                rect,
                content_fit,
                tint,
            } => (source, decoded, rect, content_fit, tint),
            _ => return None,
        };

        // Extract scale from transform for SVG quality
        let transform_scale = cmd.world_transform.extract_scale().max(1.0);

        // Get or create the texture
        // An SVG is rasterised at the scale it is shown at; a raster image is
        // uploaded at its own size.
        let render_scale = if source.is_svg() {
            transform_scale * scale_factor * SVG_QUALITY_MULTIPLIER
        } else {
            1.0
        };

        let Some(cached) = self.get_or_create_texture(
            device,
            queue,
            source,
            render_scale,
            (*content_fit, (rect.width, rect.height)),
            decoded.as_ref(),
        ) else {
            self.unsettled += 1;
            return None;
        };

        // Calculate display rect and UV coordinates based on content fit
        let (display_rect, part) = display_rect_and_uv(
            rect,
            cached.intrinsic_width,
            cached.intrinsic_height,
            *content_fit,
        );
        let (u_min, v_min, u_max, v_max) = uv_within(part, cached.holds);
        // From the image's own coordinates to the texture it is drawn from,
        // which for one on an atlas page is a corner of the page.
        let [x, y, width, height] = cached.uv_rect;
        let uv = (
            x + u_min * width,
            y + v_min * height,
            x + u_max * width,
            y + v_max * height,
        );

        Some(PreparedImageQuad {
            quad: self.push_quad(cmd, &display_rect, uv, scale_factor, *tint),
            bind_group: cached.bind_group.clone(),
            _texture: Some(cached),
        })
    }

    /// Add the quad that draws `cmd`'s picture in `rect`, cut and faded as the
    /// command says.
    fn push_quad(
        &mut self,
        cmd: &FlattenedCommand,
        rect: &Rect,
        uv: (f32, f32, f32, f32),
        scale_factor: f32,
        tint: Option<Color>,
    ) -> u32 {
        // An image is cut in the clip's own space, so a turned clip cuts the
        // turned shape.
        let clip = cmd.clip().map_or(QuadClip::NONE, |clip| {
            QuadClip::resolved(&clip, scale_factor)
        });
        let corners = self.compute_vertices(
            rect,
            &cmd.world_transform,
            uv,
            scale_factor,
            clip,
            opacity_and_tint(cmd.opacity, tint),
        );
        self.quad.push(corners)
    }

    /// Compute vertex positions by applying world transform to local corners.
    fn compute_vertices(
        &self,
        rect: &Rect,
        world_transform: &crate::transform::Transform,
        uv: (f32, f32, f32, f32),
        scale_factor: f32,
        clip: QuadClip,
        (opacity, tint): (f32, [f32; 4]),
    ) -> [TexturedVertex; 4] {
        // Get local rect corners
        let local_corners = [
            (rect.x, rect.y),                            // top-left
            (rect.x + rect.width, rect.y),               // top-right
            (rect.x, rect.y + rect.height),              // bottom-left
            (rect.x + rect.width, rect.y + rect.height), // bottom-right
        ];

        // Apply world_transform to get screen coordinates (in logical pixels)
        // Then multiply by scale_factor to get physical pixels
        let screen_corners: [(f32, f32); 4] = [
            {
                let (sx, sy) =
                    world_transform.transform_point(local_corners[0].0, local_corners[0].1);
                (sx * scale_factor, sy * scale_factor)
            },
            {
                let (sx, sy) =
                    world_transform.transform_point(local_corners[1].0, local_corners[1].1);
                (sx * scale_factor, sy * scale_factor)
            },
            {
                let (sx, sy) =
                    world_transform.transform_point(local_corners[2].0, local_corners[2].1);
                (sx * scale_factor, sy * scale_factor)
            },
            {
                let (sx, sy) =
                    world_transform.transform_point(local_corners[3].0, local_corners[3].1);
                (sx * scale_factor, sy * scale_factor)
            },
        ];

        let (u_min, v_min, u_max, v_max) = uv;
        let uvs = [
            [u_min, v_min],
            [u_max, v_min],
            [u_min, v_max],
            [u_max, v_max],
        ];

        std::array::from_fn(|i| {
            let (x, y) = screen_corners[i];
            TexturedVertex::corner(self.quad.to_ndc(x, y), uvs[i], (x, y), &clip, opacity, tint)
        })
    }

    /// Render the prepared image quads.
    pub fn render<'a>(
        &'a self,
        render_pass: &mut RenderPass<'a>,
        quads: &'a [PreparedImageQuad],
        clip_records: &'a wgpu::BindGroup,
    ) {
        self.quad
            .draw(render_pass, quads, clip_records, Pipeline::Images);
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    #[test]
    fn supported_raster_uploads_borrow_the_original_pixels() {
        for (width, height) in [(7, 1), (1, 7), (8, 1), (1, 8), (8, 8)] {
            let pixels = vec![255; (width * height * 4) as usize];
            let (w, h, upload) = raster_upload_pixels(width, height, &pixels, 8).unwrap();
            assert_eq!((w, h), (width, height));
            assert!(
                matches!(upload, Cow::Borrowed(_)),
                "copied {width}x{height}"
            );
            assert_eq!(upload.as_ptr(), pixels.as_ptr());
        }
    }

    #[test]
    fn oversized_raster_uploads_own_only_the_resized_pixels() {
        for (width, height) in [(9, 1), (1, 9), (9, 9)] {
            let pixels = vec![255; (width * height * 4) as usize];
            let (w, h, upload) = raster_upload_pixels(width, height, &pixels, 8).unwrap();
            assert_eq!((w, h), (width.min(8), height.min(8)));
            assert!(matches!(upload, Cow::Owned(_)));
            assert_eq!(upload.as_ref(), vec![255; (w * h * 4) as usize]);
        }
        assert!(raster_upload_pixels(0, 1, &[], 8).is_none());
        assert!(raster_upload_pixels(1, 0, &[], 8).is_none());
        assert!(raster_upload_pixels(9, 1, &[0; 4], 8).is_none());
        assert!(raster_upload_pixels(1, 1, &[0; 4], 0).is_none());
    }

    #[test]
    fn svg_raster_extents_fit_both_axes() {
        let size = |intrinsic, scale, fit, box_size| {
            svg_extent(intrinsic, scale, fit, box_size, 8192).map(|raster| raster.size)
        };
        let intrinsic = |intrinsic, scale| size(intrinsic, scale, ContentFit::None, (0.0, 0.0));
        for ((width, height), expected) in [
            ((8193.0, 1.0), (8192, 1)),
            ((1.0, 8193.0), (1, 8192)),
            ((12000.0, 6000.0), (8192, 4096)),
            ((6000.0, 12000.0), (4096, 8192)),
        ] {
            assert_eq!(intrinsic((width, height), 2.0), Some(expected));
        }
        assert_eq!(intrinsic((20.0, 10.0), 2.0), Some((40, 20)));
        assert_eq!(
            size((8193.0, 1.0), 2.0, ContentFit::Contain, (20.0, 20.0)),
            Some((40, 1))
        );
        assert_eq!(intrinsic((0.0, 10.0), 2.0), None);
        assert_eq!(intrinsic((10.0, 0.0), 2.0), None);
        assert_eq!(intrinsic((20.0, 10.0), 0.0), None);
    }

    /// An SVG is rasterized at the size its fit draws it at, so a stretched or
    /// cropped one is as sharp as a contained one (#813).
    #[test]
    fn svg_raster_extents_are_the_size_each_fit_draws() {
        let raster = |intrinsic, scale, fit, box_size| {
            svg_extent(intrinsic, scale, fit, box_size, 8192).unwrap()
        };
        let fill = raster((10.0, 10.0), 1.0, ContentFit::Fill, (400.0, 4.0)).size;
        assert!(
            fill.0 >= 400 && fill.1 >= 4,
            "Fill in 400×4 asks for {fill:?}"
        );
        let cover = raster((16.0, 16.0), 1.0, ContentFit::Cover, (64.0, 16.0)).size;
        assert!(cover.0 >= 64, "Cover in 64×16 asks for {cover:?}");

        for (intrinsic, fit, box_size, size, whole) in [
            (
                (10.0, 10.0),
                ContentFit::Fill,
                (400.0, 4.0),
                (800, 8),
                (800, 8),
            ),
            (
                (16.0, 16.0),
                ContentFit::Cover,
                (64.0, 16.0),
                (128, 32),
                (128, 128),
            ),
            (
                (16.0, 16.0),
                ContentFit::Contain,
                (64.0, 16.0),
                (32, 32),
                (32, 32),
            ),
            (
                (16.0, 16.0),
                ContentFit::None,
                (64.0, 16.0),
                (32, 32),
                (32, 32),
            ),
            // The limit shrinks a stretched or cropped raster as it does any
            // other, keeping the shape the fit asked for.
            (
                (10.0, 10.0),
                ContentFit::Fill,
                (8000.0, 40.0),
                (8192, 41),
                (8192, 41),
            ),
            (
                (10.0, 10.0),
                ContentFit::Cover,
                (8000.0, 40.0),
                (8192, 41),
                (8192, 8192),
            ),
        ] {
            assert_eq!(
                raster(intrinsic, 2.0, fit, box_size),
                SvgRaster { size, whole },
                "{fit:?} in {box_size:?}"
            );
        }
    }

    /// A covering SVG is rasterized only where its box shows it: a square icon
    /// across a 1920 × 32 bar at 2× is the bar's 3840 × 64 pixels, not the
    /// 7680 × 7680 square it is cut from.
    #[test]
    fn a_covering_svg_is_rasterized_only_where_its_box_shows_it() {
        let raster = svg_extent((16.0, 16.0), 2.0, ContentFit::Cover, (1920.0, 32.0), 8192);
        assert_eq!(
            raster,
            Some(SvgRaster {
                size: (3840, 64),
                whole: (3840, 3840),
            })
        );
    }

    /// What a covering SVG's raster holds is at least the crop its box draws,
    /// in a box of any size — the raster is keyed by a box rounded to whole
    /// pixels, the crop is worked out from the box as it is — so drawing it
    /// never reads past its texels into an atlas neighbour.
    #[test]
    fn a_covering_rasters_crop_holds_what_its_box_draws() {
        for scale in [2.0, 4.0, 8.0] {
            for (intrinsic, tenths) in [((16.0, 16.0), 300..500), ((24.0, 10.0), 80..400)] {
                for (width, height) in tenths
                    .clone()
                    .step_by(7)
                    .flat_map(|w| tenths.clone().step_by(11).map(move |h| (w, h)))
                {
                    let rect = Rect::new(0.0, 0.0, width as f32 / 10.0, height as f32 / 10.0);
                    let raster = svg_extent(
                        intrinsic,
                        scale,
                        ContentFit::Cover,
                        (rect.width, rect.height),
                        8192,
                    )
                    .unwrap();
                    let [u_min, v_min, u_max, v_max] = held_part(raster);
                    let (_, (du_min, dv_min, du_max, dv_max)) =
                        display_rect_and_uv(&rect, intrinsic.0, intrinsic.1, ContentFit::Cover);
                    let inside = du_min >= u_min - 1e-6
                        && dv_min >= v_min - 1e-6
                        && du_max <= u_max + 1e-6
                        && dv_max <= v_max + 1e-6;
                    assert!(
                        inside,
                        "{intrinsic:?} covering {rect:?} at {scale}: {raster:?} holds \
                         {:?}, the draw crops {:?}",
                        [u_min, v_min, u_max, v_max],
                        (du_min, dv_min, du_max, dv_max),
                    );
                }
            }
        }
    }

    /// A crop is drawn from the texels that hold it, and what lies past them
    /// — an older raster drawn while a wider crop is on the worker — from
    /// their edge, never past it.
    #[test]
    fn a_crop_is_drawn_from_the_texels_that_hold_it() {
        let middle = held_part(SvgRaster {
            size: (100, 50),
            whole: (100, 100),
        });
        assert_eq!(middle, [0.0, 0.25, 1.0, 0.75]);
        assert_eq!(
            uv_within((0.0, 0.25, 1.0, 0.75), middle),
            (0.0, 0.0, 1.0, 1.0)
        );
        assert_eq!(
            uv_within((0.0, 0.375, 1.0, 0.625), middle),
            (0.0, 0.25, 1.0, 0.75)
        );
        assert_eq!(
            uv_within((0.0, 0.1, 1.0, 0.9), middle),
            (0.0, 0.0, 1.0, 1.0)
        );
        let whole = [0.0, 0.0, 1.0, 1.0];
        assert_eq!(
            uv_within((0.25, 0.0, 0.75, 1.0), whole),
            (0.25, 0.0, 0.75, 1.0)
        );
    }

    #[test]
    fn raster_resize_preserves_aspect_ratio_and_premultiplied_color() {
        for (width, height, expected) in [
            (12, 6, (8, 4)),
            (6, 12, (4, 8)),
            (12, 1, (8, 1)),
            (1, 12, (1, 8)),
        ] {
            let pixels = [128, 0, 0, 128].repeat((width * height) as usize);
            let (w, h, resized) = resized_raster(width, height, &pixels, 8).unwrap();
            assert_eq!((w, h), expected);
            assert_eq!(resized.len(), (w * h * 4) as usize);
            assert!(
                resized
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| *pixel == [128, 0, 0, 128])
            );
        }
    }

    #[test]
    fn raster_resize_rounds_nonintegral_dimensions_to_the_nearest_texel() {
        for (width, height, limit, expected) in [
            (9, 2, 8, (8, 2)),
            (2, 9, 8, (2, 8)),
            (9, 3, 8, (8, 3)),
            (3, 9, 8, (3, 8)),
            (5, 2, 3, (3, 1)),
            (2, 5, 3, (1, 3)),
            (6, 3, 3, (3, 2)),
            (3, 6, 3, (2, 3)),
        ] {
            let pixels = [255; 4].repeat((width * height) as usize);
            let (w, h, _) = resized_raster(width, height, &pixels, limit).unwrap();
            assert_eq!((w, h), expected);
        }
    }

    #[test]
    fn raster_resize_keeps_distinct_nearly_unscaled_rows_and_columns() {
        for (width, height, expected) in [(9, 2, (8, 2)), (2, 9, (2, 8))] {
            let mut pixels = Vec::new();
            for y in 0..height {
                for x in 0..width {
                    pixels.extend_from_slice(
                        if (height == 2 && y == 0) || (width == 2 && x == 0) {
                            &[255, 0, 0, 255]
                        } else {
                            &[0, 0, 255, 255]
                        },
                    );
                }
            }
            let (w, h, resized) = resized_raster(width, height, &pixels, 8).unwrap();
            assert_eq!((w, h), expected);
            for y in 0..h {
                for x in 0..w {
                    let offset = ((y * w + x) * 4) as usize;
                    let expected = if (h == 2 && y == 0) || (w == 2 && x == 0) {
                        [255, 0, 0, 255]
                    } else {
                        [0, 0, 255, 255]
                    };
                    assert_eq!(&resized[offset..offset + 4], &expected);
                }
            }
        }
    }

    #[test]
    fn raster_shrinking_keeps_thin_lines_between_sample_centers() {
        for (width, height) in [(40, 1), (1, 40)] {
            let mut pixels = Vec::new();
            for y in 0..height {
                for x in 0..width {
                    pixels.extend_from_slice(if (x + y) % 5 == 0 {
                        &[128, 0, 0, 128]
                    } else {
                        &[0, 0, 0, 0]
                    });
                }
            }
            let (_, _, resized) = resized_raster(width, height, &pixels, 8).unwrap();
            // One translucent line in every five texels must still contribute.
            for pixel in resized.as_chunks::<4>().0 {
                assert!((16..=36).contains(&pixel[0]), "lost line: {pixel:?}");
                assert_eq!(*pixel, [pixel[0], 0, 0, pixel[0]]);
            }
        }
    }

    #[test]
    fn raster_resize_filters_both_axes_in_premultiplied_space() {
        let pixels = [
            128, 0, 0, 128, 0, 128, 0, 128, 0, 0, 128, 128, 128, 128, 128, 128, 0, 0, 0, 0, 64, 0,
            0, 64, 0, 64, 0, 64, 0, 0, 64, 64,
        ];
        let (width, height, resized) = resized_raster(4, 2, &pixels, 2).unwrap();
        assert_eq!((width, height), (2, 1));
        // Horizontal weights are [3, 3, 1]/7 and [1, 3, 3]/7;
        // both rows contribute equally before rounding to bytes.
        assert_eq!(resized, [41, 32, 9, 82, 32, 50, 69, 96]);
    }

    #[test]
    fn an_unresizable_raster_returns_no_pixels() {
        assert!(resized_raster(12, 1, &[0; 4], 8).is_none());
        assert!(resized_raster(12, 1, &[0; 48], 0).is_none());
        assert!(resized_raster(0, 0, &[], 8).is_none());
    }

    #[test]
    fn raster_uploads_below_the_limit_keep_their_texel_dimensions() {
        let Some(gpu) = crate::or_skip(crate::renderer::GpuContext::try_new()) else {
            return;
        };
        let mut renderer = ImageQuadRenderer::new(
            &gpu.device,
            TextureFormat::Rgba8Unorm,
            super::super::clip_records::ClipRecords::new(&gpu.device).layout(),
        );
        let limit = gpu.device.limits().max_texture_dimension_2d;
        for (width, height) in [(limit - 1, 1), (1, limit - 1)] {
            let pixels = vec![255; (width * height * 4) as usize];
            let texture = renderer
                .upload_raster(&gpu.device, &gpu.queue, width, height, &pixels)
                .unwrap();
            let Backing::Own(texture) = &texture.backing else {
                panic!("a near-limit image has its own texture");
            };
            assert_eq!((texture.width(), texture.height()), (width, height));
        }
    }
}
