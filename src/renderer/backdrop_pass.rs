//! Backdrop blur: filtering the render target in place.
//!
//! The effect reads pixels that have already been drawn, which a render pass
//! cannot do to its own attachment. So the frame is drawn into an offscreen
//! colour target, a group holding backdrop effects ends the pass, filters
//! their regions, and the pass resumes with `LoadOp::Load`; the target is
//! blitted to the swapchain once at the end. Frames with no backdrop blur skip
//! all of it and draw straight to the swapchain, so the machinery costs
//! nothing when unused.
//!
//! Per region: downsample into a working texture (rendering into a smaller
//! target with a linear sampler is already a box filter), two separable
//! gaussian passes, then composite back masked by the container's rounded
//! shape. Working at a quarter resolution is what keeps a wide radius cheap —
//! the same reason compositors downsample before blurring.
//!
//! The regions of a group share those passes, as WebRender packs its blurs
//! into shared targets: each is shrunk into its own slot of the working
//! texture, so one downsample and one gaussian each way serve all of them with
//! a draw per region, and the composites are drawn in the scene's pass as it
//! resumes, as GTK draws its last blur pass into the caller's. Only regions
//! that do not overlap can share, since a later one has to read what an
//! earlier one laid back; the rest are batches of their own, in paint order —
//! see [`batch_end`](BackdropRenderer::batch_end).
//!
//! The mask is the only part a caller can replace. A [`Frost`] with no mask is
//! shaped by the region's own corners; one with a coverage texture is shaped
//! by that instead, which is what lets glyphs be the window rather than a box —
//! see [`text_mask`](super::text_mask).
//!
//! What the passes read is kept from frame to frame, as the shape pipeline's
//! instances are: their uniforms are slots of one buffer, written once when the
//! frame is finished and grown only past what it has held, and a bind group is
//! made the first time a texture is bound and kept while frames go on binding
//! it — see [`Bindings`].

use std::cell::RefCell;

use bytemuck::Zeroable;

use crate::render_stats::{self, GpuObject, Pipeline};
use crate::shape::PlacedShape;
use crate::widgets::{Color, Rect};

use super::clip::ResolvedClip;
use super::clip_records::ClipRecord;
use super::merge::{MergeRecord, NO_MERGE};

/// How much the working texture is shrunk before blurring.
///
/// The downsample is a filter in its own right, so the gaussian afterwards
/// only smooths what the shrink left behind — at a sixteenth of the fragments.
const WORKING_SCALE: u32 = 4;

use super::layer_blur::{BlurPlan, IDLE_FRAMES_BEFORE_RELEASE};

/// Slots the uniform buffer starts with: a frosted panel's four draws and the
/// blit, with room for a second panel before it has to grow.
const INITIAL_SLOTS: u64 = 16;

/// The size every pass binds of the uniform buffer, at its own offset.
const PARAMS_SIZE: wgpu::BufferSize = wgpu::BufferSize::new(size_of::<Params>() as u64).unwrap();

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    src_rect: [f32; 4],
    direction: [f32; 2],
    sigma: f32,
    taps: f32,
    dst_size: [f32; 2],
    curvature: f32,
    /// Where the members of a merged outline begin in the frame's merge
    /// records, or [`NO_MERGE`] for a region cut by its own corners.
    merged: u32,
    radii: [f32; 4],
    /// The shape the mask cuts, `[x, y, width, height]`, in its own space.
    shape_rect: [f32; 4],
    /// Where this viewport sits on the target, in physical pixels — the
    /// fragment's uv is relative to the viewport and the shape is not.
    viewport_origin: [f32; 2],
    /// Size of the coverage mask in texels, for the passes that read one.
    mask_size: [f32; 2],
    /// Target physical pixels to shape space: `[a, b, tx, c, d, ty]`.
    to_shape: [f32; 6],
    _pad3: [f32; 2],
    /// Colour of the contour `fs_outline` draws, and how far out it reaches
    /// from the glyph edge in mask texels.
    stroke_color: [f32; 4],
    stroke_width: f32,
    /// Where the clip continues in the frame's clip records, or
    /// [`NO_CHAIN`](super::clip::NO_CHAIN) — see
    /// [`ResolvedClip`](super::clip::ResolvedClip).
    clip_chain: u32,
    _pad4: [f32; 2],
    /// The clip, in its own space: `[x, y, width, height]`. Negative extents
    /// are the no-clip sentinel and zero extents the lets-nothing-through one,
    /// as in [`NO_CLIP_RECT`](super::gpu::NO_CLIP_RECT) — the same two spellings
    /// the shape pipeline and the textured quad already read.
    clip_rect: [f32; 4],
    clip_radii: [f32; 4],
    /// Target physical pixels to clip space, and the clip's curvature.
    to_clip: [f32; 6],
    clip_curvature: f32,
    /// How opaque the composite and the contour are laid over the target —
    /// the fade the container's ancestors ask for.
    opacity: f32,
}

/// A rasterized coverage mask and how big it is, which the view alone does not
/// say — the passes that read one need its texel size to step by a texel.
pub struct CoverageMask {
    pub view: wgpu::TextureView,
    pub size: (u32, u32),
}

/// A blur to apply: the shape it is cut to, and what it was flattened under.
///
/// Everything the pass works in is derived from these rather than stored beside
/// them. The viewport used to be a field, computed by the caller as the world
/// box of the very shape it travelled with — two values for one fact, free to
/// drift, and nothing that would have said so (#402).
#[derive(Debug, Clone, Copy)]
pub struct BackdropRegion {
    /// The shape the effect is cut to: the rect its widget declared, its
    /// corners, and the transform that placed it — all in the logical units it
    /// was written in.
    ///
    /// A `PlacedShape` and not four loose fields, because that is what a clip
    /// is and what the region tessellator takes, and this is the same object
    /// (#198). The masked composite reads coverage over the same rect instead
    /// of cutting corners out of it, so for a frosted text the corners are
    /// zero — which says "a plain frame", not "a field nobody filled".
    pub shape: PlacedShape,
    /// Physical pixels per logical one. The pass needs it to place `shape` on
    /// the target and, through [`pixels_per_unit`](Self::pixels_per_unit), to scale the
    /// radius; `shape` itself must stay logical.
    pub scale: f32,
    /// Blur radius, logical like the shape.
    pub radius: f32,
    /// What the effect is allowed to write: the clip it was flattened under,
    /// if any. The mask says which pixels of the region are filtered; this says
    /// which of them are on show at all.
    ///
    /// Shapes, like the one above and for the same reason: the first and the
    /// chain of those it could not be merged with. Each is tested per fragment
    /// in its own space, so a rounded scroller keeps its corners and a turned
    /// one keeps its edges; the viewport is still narrowed by the box they all
    /// leave open, because a viewport is four integers and narrowing it is
    /// free.
    pub clip: Option<ResolvedClip>,
    /// How opaque the result is laid back over the target: what the
    /// container's own opacity and every ancestor's multiply to. A frosted
    /// panel fading out takes its frost with it.
    pub opacity: f32,
    /// Where the members of the outline that cuts the effect begin in the
    /// frame's merge records, when it is a merged shape's rather than
    /// `shape`'s. `shape` is then the box around them, which is all the
    /// viewport needs.
    pub merged: Option<u32>,
}

impl BackdropRegion {
    /// Physical pixels per unit of the widget's own space, which its radius is
    /// in: the surface's scale and the transform that placed the shape. One
    /// factor where the axes differ, the mean of the two.
    pub(crate) fn pixels_per_unit(&self) -> f32 {
        self.scale * self.shape.placement.extract_scale()
    }

    /// The box on the target the effect may touch, in physical pixels.
    ///
    /// Derived from the shape rather than handed in beside it: a viewport has
    /// no choice but to be a box — under a rotation it is larger than the shape
    /// — and the mask is what cuts the difference back off.
    pub(crate) fn viewport(&self) -> Rect {
        let world = self.shape.world_aabb();
        Rect::new(
            world.x * self.scale,
            world.y * self.scale,
            world.width * self.scale,
            world.height * self.scale,
        )
    }

    /// Clamp to the target so a card running off-screen cannot ask for a
    /// viewport wgpu will reject.
    fn clamped(&self, width: u32, height: u32) -> Option<Viewport> {
        // The clip comes first: a region scrolled out of its container has
        // nothing on show, and filtering it would leave a blurred rectangle
        // where the content is not.
        let rect = self.viewport();
        let mut left = rect.x;
        let mut top = rect.y;
        let mut right_f = rect.x + rect.width;
        let mut bottom_f = rect.y + rect.height;
        if let Some(clip) = &self.clip {
            // The box every clip leaves open, which is all a viewport can be.
            // What the box over-claims is cut back off per fragment by the
            // shader, the same way the shape's own box is.
            let clip = clip.open;
            left = left.max(clip.x * self.scale);
            top = top.max(clip.y * self.scale);
            right_f = right_f.min((clip.x + clip.width) * self.scale);
            bottom_f = bottom_f.min((clip.y + clip.height) * self.scale);
        }

        let x = left.floor().max(0.0) as u32;
        let y = top.floor().max(0.0) as u32;
        let right = right_f.ceil().max(0.0) as u32;
        let bottom = bottom_f.ceil().max(0.0) as u32;
        let right = right.min(width);
        let bottom = bottom.min(height);
        if x >= right || y >= bottom {
            return None;
        }
        Some((x, y, right - x, bottom - y))
    }

    /// The half of the uniform that says where the shape is.
    ///
    /// Every pass that cuts something — the corners, a coverage mask, the
    /// contour around one — works by carrying its fragment from the target
    /// back into the shape's own space, so they all need the same fields and
    /// none of them should spell them out again.
    fn shape_params(&self, origin: (u32, u32), mask: Option<&CoverageMask>) -> Option<Params> {
        // A placement that collapses has no inverse, so there is no way back
        // into the shape's own space and nothing to cut. The effect is skipped,
        // which is what a zero-area shape deserves.
        let to_shape = self.shape.to_local(self.scale)?;
        let rect = self.shape.rect;
        // The two sentinels the shape pipeline already uses, spelled the same
        // way: negative extents mean there is no clip, zero extents mean one
        // that lets nothing through. A placement that collapses is the second —
        // it has no inverse, so there is no space to test a fragment in, and
        // the honest answer is that nothing shows rather than everything.
        let clip = match &self.clip {
            Some(clip) => ClipRecord::new(&clip.first, clip.rest, self.scale),
            None => ClipRecord::NONE,
        };
        Some(Params {
            curvature: self.shape.curvature,
            radii: self.shape.radii.to_array(),
            shape_rect: [rect.x, rect.y, rect.width, rect.height],
            viewport_origin: [origin.0 as f32, origin.1 as f32],
            to_shape: to_shape.data,
            mask_size: mask.map_or([1.0, 1.0], |m| [m.size.0 as f32, m.size.1 as f32]),
            clip_rect: clip.rect,
            clip_radii: clip.radii,
            clip_curvature: clip.curvature,
            to_clip: clip.inverse,
            clip_chain: clip.next,
            opacity: self.opacity,
            merged: self.merged.unwrap_or(NO_MERGE),
            ..Params::zeroed()
        })
    }
}

/// What a backdrop effect filters in place: the surface's offscreen target,
/// or a layer's texture — inside a layer, a backdrop sees only what the layer
/// has drawn beneath it, as CSS's Backdrop Root says.
#[derive(Clone)]
pub struct Scene {
    pub view: wgpu::TextureView,
    pub width: u32,
    pub height: u32,
    /// Whether it is a layer's texture, transparent wherever its content is
    /// not, rather than the surface's.
    pub layer: bool,
}

/// The surface's offscreen target, drawn into when a backdrop effect is on it.
struct SceneTarget {
    width: u32,
    height: u32,
    // Held for the view, which addresses it.
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
}

/// Offscreen target plus the working textures the blur ping-pongs between.
struct Targets {
    /// `None` for a frame whose only backdrop effects are inside layers,
    /// which filter their layer's texture and need no target of the surface's.
    scene: Option<SceneTarget>,
    /// Size of the working textures, `WORKING_SCALE` smaller than the largest
    /// scene they serve.
    work_width: u32,
    work_height: u32,
    #[allow(dead_code)]
    working: [wgpu::Texture; 2],
    working_views: [wgpu::TextureView; 2],
}

pub struct BackdropRenderer {
    format: wgpu::TextureFormat,
    sampler: wgpu::Sampler,
    bind_group_layout: wgpu::BindGroupLayout,
    /// The same three bindings plus the coverage texture the masked composite
    /// reads. Kept apart so the three shape passes bind nothing they never use.
    mask_bind_group_layout: wgpu::BindGroupLayout,
    /// The frame's merge records, which the composites cut a merged outline
    /// by — see [`merge_group`](Self::merge_group).
    merge_layout: wgpu::BindGroupLayout,
    downsample: wgpu::RenderPipeline,
    blur: wgpu::RenderPipeline,
    composite: wgpu::RenderPipeline,
    composite_mask: wgpu::RenderPipeline,
    /// The composite into a layer's texture, as an erase and an add — see
    /// `fs_erase` in the shader — by the shape and by a mask.
    layer_composite: [wgpu::RenderPipeline; 2],
    layer_composite_mask: [wgpu::RenderPipeline; 2],
    outline: wgpu::RenderPipeline,
    blit: wgpu::RenderPipeline,
    targets: Option<Targets>,
    idle_frames: u32,
    /// Behind a cell because the passes take `&self`: every pass stages its
    /// uniforms and looks its bind group up, and none of them owns the
    /// renderer.
    bindings: RefCell<Bindings>,
    /// The backdrop effects of the group being filtered, in paint order —
    /// kept from group to group so taking them allocates nothing.
    group: Vec<Planned>,
}

/// Where a pass's uniforms are: the bind group that reads them, and their
/// offset in the buffer it binds.
struct Bound {
    group: wgpu::BindGroup,
    offset: u32,
}

/// The uniforms of every draw a frame's passes make, and the bind groups that
/// read them.
///
/// Each draw takes the next slot of one buffer, read through a dynamic offset,
/// so a bind group says only which textures a draw reads: one per texture, or
/// per texture and mask, made the first time it is bound and kept while frames
/// go on binding it. The slots are gathered here and written in one
/// `write_buffer` when the frame is [finished](BackdropRenderer::finish),
/// because each write is a staging buffer of wgpu's own and a frame makes
/// several draws per backdrop.
struct Bindings {
    queue: wgpu::Queue,
    /// `None` until a pass needs it, and again once the targets are released.
    buffer: Option<wgpu::Buffer>,
    /// A slot's size: the uniforms, padded to the offset alignment the device
    /// asks of a dynamic offset.
    stride: u64,
    /// This frame's slots, in the order the passes took them.
    staged: Vec<u8>,
    kept: Vec<KeptGroup>,
}

struct KeptGroup {
    view: wgpu::TextureView,
    mask: Option<wgpu::TextureView>,
    group: wgpu::BindGroup,
    /// Bound by the frame in progress. A group the last frame that blurred did
    /// not bind is let go, so a texture no longer drawn is not kept alive by it.
    used: bool,
}

impl Bindings {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let align = u64::from(device.limits().min_uniform_buffer_offset_alignment);
        Self {
            queue: queue.clone(),
            buffer: None,
            stride: PARAMS_SIZE.get().next_multiple_of(align),
            staged: Vec::new(),
            kept: Vec::new(),
        }
    }

    /// Take the next slot for `params`, growing the buffer if every slot is
    /// taken, and answer the slot's offset.
    fn stage(&mut self, device: &wgpu::Device, params: Params) -> u32 {
        let capacity = self.buffer.as_ref().map_or(0, wgpu::Buffer::size);
        if self.staged.len() as u64 == capacity {
            self.grow(device, capacity);
        }
        let offset = self.staged.len();
        self.staged.extend_from_slice(bytemuck::bytes_of(&params));
        self.staged.resize(offset + self.stride as usize, 0);
        offset as u32
    }

    /// Replace the buffer with one twice the size.
    ///
    /// The frame goes on at the slot it reached, so by the time it finishes
    /// the buffer holds all of it and the next frame like it fits. The passes
    /// already recorded keep the buffer they were bound to, so what they
    /// staged is written to it first. Every kept bind group names the old
    /// buffer, so they all go with it.
    fn grow(&mut self, device: &wgpu::Device, capacity: u64) {
        if let Some(buffer) = &self.buffer {
            self.queue.write_buffer(buffer, 0, &self.staged);
        }
        let size = (capacity * 2).max(INITIAL_SLOTS * self.stride);
        self.buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Backdrop Params"),
            size,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
        render_stats::record_backdrop_allocation(GpuObject::Buffer);
        self.kept.clear();
    }

    fn release(&mut self) {
        self.buffer = None;
        self.staged = Vec::new();
        self.kept.clear();
    }
}

impl BackdropRenderer {
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        clip_records: &wgpu::BindGroupLayout,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Backdrop Shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("backdrop_shader.wgsl").into()),
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Backdrop Sampler"),
            // Clamped so a tap near the edge smears the border rather than
            // pulling in whatever sits outside the region.
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Backdrop Bind Group Layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        multisampled: false,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: Some(PARAMS_SIZE),
                    },
                    count: None,
                },
            ],
        });

        // The masked composite reads one more texture; everything else would
        // only be declaring a binding it never touches.
        let mask_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("Backdrop Mask Bind Group Layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            multisampled: false,
                            view_dimension: wgpu::TextureViewDimension::D2,
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: true,
                            min_binding_size: Some(PARAMS_SIZE),
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            multisampled: false,
                            view_dimension: wgpu::TextureViewDimension::D2,
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        },
                        count: None,
                    },
                ],
            });

        // The members of the frame's merged shapes, the same records the
        // shape pipeline reads. Sized, for the reason the renderer's binding of
        // them is.
        let merge_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Backdrop Merge Bind Group Layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(size_of::<MergeRecord>() as u64),
                },
                count: None,
            }],
        });

        // Group 1 is the frame's clip chains, which only the composites walk:
        // the downsample, the blur and the blit read no clip and bind none.
        // Group 2 is the merge records, which only the composites by a shape
        // read: a coverage mask is never a merged outline.
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Backdrop Pipeline Layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let clipped_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Backdrop Clipped Pipeline Layout"),
            bind_group_layouts: &[
                Some(&bind_group_layout),
                Some(clip_records),
                Some(&merge_layout),
            ],
            immediate_size: 0,
        });
        let mask_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Backdrop Mask Pipeline Layout"),
            bind_group_layouts: &[Some(&mask_bind_group_layout), Some(clip_records)],
            immediate_size: 0,
        });

        let build = |label: &str,
                     entry: &str,
                     blend: Option<wgpu::BlendState>,
                     layout: &wgpu::PipelineLayout| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let pipeline = |label: &str, entry: &str, blend: Option<wgpu::BlendState>| {
            build(label, entry, blend, &layout)
        };

        // The composite is the only step that blends: it lays the blurred
        // patch over the target, faded out by the shape mask at the edges.
        // Everything else writes a fresh working texture.
        let composite_blend = super::gpu::STRAIGHT_ALPHA_BLEND;

        // Into a layer: what is there scaled by one minus the coverage, then
        // the premultiplied blur added by it — the same in every channel.
        let both = |component: wgpu::BlendComponent| wgpu::BlendState {
            color: component,
            alpha: component,
        };
        let erase = both(wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::Zero,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        });
        let add = both(wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        });

        Self {
            format,
            sampler,
            layer_composite: [
                build(
                    "Layer Backdrop Erase",
                    "fs_erase",
                    Some(erase),
                    &clipped_layout,
                ),
                build(
                    "Layer Backdrop Add",
                    "fs_replace",
                    Some(add),
                    &clipped_layout,
                ),
            ],
            layer_composite_mask: [
                build(
                    "Layer Backdrop Erase Mask",
                    "fs_erase_mask",
                    Some(erase),
                    &mask_layout,
                ),
                build(
                    "Layer Backdrop Add Mask",
                    "fs_replace_mask",
                    Some(add),
                    &mask_layout,
                ),
            ],
            downsample: pipeline("Backdrop Downsample", "fs_downsample", None),
            blur: pipeline("Backdrop Blur", "fs_blur", None),
            composite: build(
                "Backdrop Composite",
                "fs_composite",
                Some(composite_blend),
                &clipped_layout,
            ),
            composite_mask: build(
                "Backdrop Composite Mask",
                "fs_composite_mask",
                Some(composite_blend),
                &mask_layout,
            ),
            outline: build(
                "Text Outline",
                "fs_outline",
                Some(composite_blend),
                &mask_layout,
            ),
            blit: pipeline("Backdrop Blit", "fs_downsample", None),
            bind_group_layout,
            mask_bind_group_layout,
            merge_layout,
            targets: None,
            idle_frames: 0,
            bindings: RefCell::new(Bindings::new(device, queue)),
            group: Vec::new(),
        }
    }

    /// The bind group the composites read `merges` through: the renderer's
    /// merge records, made again whenever that buffer is.
    pub fn merge_group(&self, device: &wgpu::Device, merges: &wgpu::Buffer) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Backdrop Merge Bind Group"),
            layout: &self.merge_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: merges.as_entire_binding(),
            }],
        })
    }

    /// Allocate the offscreen target, or reallocate it after a resize.
    ///
    /// `scene` is the surface's size when a backdrop effect is drawn onto the
    /// surface itself; `largest` is the largest scene any effect this frame
    /// filters — the surface or a layer's texture — which the working
    /// textures are sized against.
    pub fn ensure_targets(
        &mut self,
        device: &wgpu::Device,
        scene: Option<(u32, u32)>,
        largest: (u32, u32),
    ) {
        let work = (
            (largest.0.max(1) / WORKING_SCALE).max(1),
            (largest.1.max(1) / WORKING_SCALE).max(1),
        );
        // A frame whose only effects are inside layers keeps the surface's
        // target it already has: the next frame may frost the surface again.
        let stale = match &self.targets {
            Some(targets) => {
                scene.is_some_and(|size| {
                    targets.scene.as_ref().map(|s| (s.width, s.height)) != Some(size)
                }) || targets.work_width < work.0
                    || targets.work_height < work.1
            }
            None => true,
        };
        if stale {
            self.targets = Some(Targets::new(device, self.format, scene, work));
        }
        self.idle_frames = 0;
    }

    /// The surface's offscreen target, which the frame should be drawn into.
    /// `None` until [`ensure_targets`](Self::ensure_targets) has asked for one.
    pub fn scene(&self) -> Option<Scene> {
        let scene = self.targets.as_ref()?.scene.as_ref()?;
        Some(Scene {
            view: scene.view.clone(),
            width: scene.width,
            height: scene.height,
            layer: false,
        })
    }

    /// Note a frame that needed no backdrop effect, releasing the offscreen
    /// target once enough of them go by.
    ///
    /// Not released on the first such frame: a menu that blurs while open
    /// would otherwise reallocate a surface-sized target every time it opens,
    /// which costs far more than holding it across a few idle frames.
    pub fn note_unused(&mut self) {
        // The bindings too: a layer's blur stages its passes through them
        // without asking for a target, and they are let go the same way.
        if self.targets.is_none() && self.bindings.get_mut().buffer.is_none() {
            return;
        }
        self.idle_frames += 1;
        if self.idle_frames > IDLE_FRAMES_BEFORE_RELEASE {
            self.targets = None;
            self.bindings.get_mut().release();
            self.idle_frames = 0;
        }
    }

    /// Note a frame whose only blur ran over a layer's texture: it used the
    /// passes and their bindings, if not the targets, and is not an idle one.
    pub fn note_used(&mut self) {
        self.idle_frames = 0;
    }

    /// Write the uniforms this frame's passes staged, before the frame's
    /// commands are submitted, and let go of the bind groups it did not use.
    ///
    /// A frame that blurred nothing lets go of nothing: the targets outlive a
    /// few such frames on purpose, and so do the groups that bind them.
    pub fn finish(&self) {
        let bindings = &mut *self.bindings.borrow_mut();
        let Some(buffer) = &bindings.buffer else {
            return;
        };
        if bindings.staged.is_empty() {
            return;
        }
        bindings.queue.write_buffer(buffer, 0, &bindings.staged);
        bindings.staged.clear();
        bindings
            .kept
            .retain_mut(|kept| std::mem::take(&mut kept.used));
    }

    /// Stage `params` for a draw reading `view`, and `mask` for the masked
    /// ones, and answer where the draw finds them.
    fn bind(
        &self,
        device: &wgpu::Device,
        view: &wgpu::TextureView,
        mask: Option<&wgpu::TextureView>,
        params: Params,
    ) -> Bound {
        let bindings = &mut *self.bindings.borrow_mut();
        let offset = bindings.stage(device, params);
        let buffer = bindings.buffer.as_ref().expect("staging made the buffer");
        let index = bindings
            .kept
            .iter()
            .position(|kept| kept.view == *view && kept.mask.as_ref() == mask)
            .unwrap_or_else(|| {
                let group = self.make_group(device, buffer, view, mask);
                bindings.kept.push(KeptGroup {
                    view: view.clone(),
                    mask: mask.cloned(),
                    group,
                    used: false,
                });
                bindings.kept.len() - 1
            });
        let kept = &mut bindings.kept[index];
        kept.used = true;
        Bound {
            group: kept.group.clone(),
            offset,
        }
    }

    fn make_group(
        &self,
        device: &wgpu::Device,
        buffer: &wgpu::Buffer,
        view: &wgpu::TextureView,
        mask: Option<&wgpu::TextureView>,
    ) -> wgpu::BindGroup {
        let mut entries = vec![
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&self.sampler),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer,
                    offset: 0,
                    size: Some(PARAMS_SIZE),
                }),
            },
        ];
        // The masked passes read the coverage texture as well.
        let (layout, label) = match mask {
            Some(mask) => {
                entries.push(wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(mask),
                });
                (&self.mask_bind_group_layout, "Backdrop Mask Bind Group")
            }
            None => (&self.bind_group_layout, "Backdrop Bind Group"),
        };
        render_stats::record_backdrop_allocation(GpuObject::BindGroup);
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout,
            entries: &entries,
        })
    }

    /// Open a render pass of the backdrop's own into `target`.
    fn open<'e>(
        encoder: &'e mut wgpu::CommandEncoder,
        target: &'e wgpu::TextureView,
        load: wgpu::LoadOp<wgpu::Color>,
        label: &str,
    ) -> wgpu::RenderPass<'e> {
        render_stats::record_backdrop_pass();
        super::render::begin_pass(encoder, target, load, label)
    }

    /// Draw one full-screen triangle over `viewport` of `pass`'s target,
    /// with `frame` — the frame's clip chains, and its merge records for a
    /// composite by a shape — bound from group 1.
    fn draw(
        pass: &mut wgpu::RenderPass<'_>,
        pipeline: &wgpu::RenderPipeline,
        bind: &Bound,
        frame: &[&wgpu::BindGroup],
        (x, y, w, h): Viewport,
    ) {
        pass.set_viewport(x as f32, y as f32, w as f32, h as f32, 0.0, 1.0);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bind.group, &[bind.offset]);
        for (index, group) in frame.iter().enumerate() {
            pass.set_bind_group(index as u32 + 1, *group, &[]);
        }
        pass.draw(0..3, 0..1);
        render_stats::record_draw_calls(Pipeline::Backdrop, 1);
    }

    /// Start taking the backdrop effects of one group, in paint order.
    pub fn begin_group(&mut self) {
        self.group.clear();
    }

    /// Take one backdrop effect of the group begun last, filtering `scene`.
    ///
    /// Where its region lands in the shrunk working texture is worked out
    /// here: the working texture is the scene shrunk, so each region shrinks
    /// into the place its own pixels shrink to, and regions that do not meet
    /// on the scene do not meet there either — save one too thin to shrink,
    /// which still takes a texel, and is moved back inside the texture when
    /// that texel would be past its edge.
    pub fn push(&mut self, scene: &Scene, frost: Frost) {
        let Some(targets) = &self.targets else {
            return;
        };
        let Some(viewport) = frost.region.clamped(scene.width, scene.height) else {
            return;
        };
        let (x, y, width, height) = viewport;
        let Some(shape) = frost.region.shape_params((x, y), frost.mask.as_ref()) else {
            return;
        };
        // Radius shrinks with the working texture; the downsample already
        // spent the rest of it.
        let BlurPlan { sigma, taps, .. } = BlurPlan::shrunk(
            frost.region.radius,
            frost.region.pixels_per_unit(),
            WORKING_SCALE,
        );
        let shrunk = |at: u32, span: u32, room: u32| {
            let span = (span / WORKING_SCALE).max(1);
            ((at / WORKING_SCALE).min(room - span), span)
        };
        let (slot_x, slot_width) = shrunk(x, width, targets.work_width);
        let (slot_y, slot_height) = shrunk(y, height, targets.work_height);
        self.group.push(Planned {
            viewport,
            slot: Slot {
                source: normalised(viewport, (scene.width, scene.height)),
                at: (slot_x, slot_y, slot_width, slot_height),
                params: Params {
                    sigma,
                    taps,
                    dst_size: [width as f32, height as f32],
                    ..shape
                },
            },
            mask: frost.mask,
            outline: frost.outline,
        });
    }

    /// Filter the effects of the group begun last, and resume the scene's
    /// pass for what the group draws after them.
    ///
    /// Batch by batch: the regions of a batch are shrunk and blurred in
    /// three passes of their own, a draw per region in each, then laid back
    /// in the scene's pass as it resumes, cut out by each one's shape or
    /// mask, with the contour round a frosted text after its frost. The last
    /// batch's pass is the one returned.
    ///
    /// `frame` is the frame's clip chains and its merge records.
    pub fn filter_group<'e>(
        &self,
        device: &wgpu::Device,
        encoder: &'e mut wgpu::CommandEncoder,
        scene: &'e Scene,
        frame: [&wgpu::BindGroup; 2],
    ) -> wgpu::RenderPass<'e> {
        let Some(targets) = self.targets.as_ref().filter(|_| !self.group.is_empty()) else {
            return resume(encoder, scene);
        };
        let working = targets.working();
        let mut batch = 0..self.batch_end(0);
        loop {
            self.gaussian(
                device,
                encoder,
                &scene.view,
                working,
                self.group[batch.clone()].iter().map(|planned| planned.slot),
            );
            if batch.end == self.group.len() {
                break;
            }
            let mut pass = resume(encoder, scene);
            self.lay_back(device, &mut pass, scene, working, batch.clone(), frame);
            batch = batch.end..self.batch_end(batch.end);
        }
        let mut pass = resume(encoder, scene);
        self.lay_back(device, &mut pass, scene, working, batch, frame);
        pass
    }

    /// Lay the regions of `batch`, blurred into the first working texture,
    /// back over the scene in `pass`, and leave the pass with the whole scene
    /// as its viewport for what the group draws next.
    fn lay_back(
        &self,
        device: &wgpu::Device,
        pass: &mut wgpu::RenderPass<'_>,
        scene: &Scene,
        working: Working<'_>,
        batch: std::ops::Range<usize>,
        frame: [&wgpu::BindGroup; 2],
    ) {
        for planned in &self.group[batch] {
            self.composite(device, pass, scene, working, planned, frame);
        }
        pass.set_viewport(0.0, 0.0, scene.width as f32, scene.height as f32, 0.0, 1.0);
    }

    /// Where the batch beginning at the group's `start`-th effect ends.
    ///
    /// A batch blurs every region before laying any back, so a region may join
    /// only if it reads nothing an earlier one of the batch writes — its
    /// viewport meets none of theirs — and its slot in the working texture is
    /// its own, which only a region too thin to shrink can fail. The first
    /// that cannot ends the batch and begins the next, so the effects still
    /// run in paint order and each reads everything painted before it.
    fn batch_end(&self, start: usize) -> usize {
        let group = &self.group;
        (start..group.len())
            .find(|&at| {
                group[start..at].iter().any(|earlier| {
                    meet(earlier.viewport, group[at].viewport)
                        || meet(earlier.slot.at, group[at].slot.at)
                })
            })
            .unwrap_or(group.len())
    }

    /// Lay one region, blurred into the first working texture, back over the
    /// scene in `pass`.
    fn composite(
        &self,
        device: &wgpu::Device,
        pass: &mut wgpu::RenderPass<'_>,
        scene: &Scene,
        working: Working<'_>,
        planned: &Planned,
        frame: [&wgpu::BindGroup; 2],
    ) {
        let [clip_records, _] = frame;
        let blurred = working.views[0];
        let params = Params {
            src_rect: normalised(planned.slot.at, working.size),
            ..planned.slot.params
        };
        let mask = planned.mask.as_ref().map(|mask| &mask.view);
        let pipelines: &[wgpu::RenderPipeline] = match (mask.is_some(), scene.layer) {
            (true, true) => &self.layer_composite_mask,
            (true, false) => std::slice::from_ref(&self.composite_mask),
            (false, true) => &self.layer_composite,
            (false, false) => std::slice::from_ref(&self.composite),
        };
        let bind = self.bind(device, blurred, mask, params);
        // A coverage mask's pipelines are laid out without the merge records.
        let groups: &[&wgpu::BindGroup] = if mask.is_some() { &frame[..1] } else { &frame };
        for pipeline in pipelines {
            Self::draw(pass, pipeline, &bind, groups, planned.viewport);
        }

        // After the frost and before the glyphs: a contour on the glass, not
        // under it.
        if let (Some(mask), Some((color, width))) = (mask, planned.outline) {
            let params = Params {
                src_rect: [0.0, 0.0, 1.0, 1.0],
                stroke_color: [color.r, color.g, color.b, color.a],
                stroke_width: width,
                ..planned.slot.params
            };
            // Binding 0 goes unread by this pipeline; the working texture
            // fills it because the scene is the target and may not be bound
            // as a resource at the same time.
            let bind = self.bind(device, blurred, Some(mask), params);
            Self::draw(
                pass,
                &self.outline,
                &bind,
                &[clip_records],
                planned.viewport,
            );
        }
    }

    /// Shrink each of `slots` from `source` into its place in the first
    /// working texture and blur it both ways, leaving the results there.
    ///
    /// The two steps every blur here takes, the backdrop's and a layer's:
    /// rendering into a smaller target through a linear sampler is the box
    /// filter, and the gaussian smooths what it left behind. Three passes
    /// however many slots, a draw per slot in each.
    fn gaussian(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::TextureView,
        working: Working<'_>,
        slots: impl Iterator<Item = Slot> + Clone,
    ) {
        // 1. Each source region → its slot of working[0], shrunk.
        let mut pass = Self::open(
            encoder,
            working.views[0],
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            "Backdrop Downsample",
        );
        for slot in slots.clone() {
            let params = Params {
                src_rect: slot.source,
                ..slot.params
            };
            let bind = self.bind(device, source, None, params);
            Self::draw(&mut pass, &self.downsample, &bind, &[], slot.at);
        }
        drop(pass);

        // 2. Two separable gaussian passes, ping-ponging. The step is a texel
        // of the *working* texture, which is what the blur samples — stepping
        // by a source texel would blur as many times too narrowly as the
        // shrink. Each slot's reads are kept inside it by the shader, since
        // its neighbours share the texture.
        let texel_x = 1.0 / working.size.0 as f32;
        let texel_y = 1.0 / working.size.1 as f32;
        for (index, direction) in [[texel_x, 0.0], [0.0, texel_y]].into_iter().enumerate() {
            let mut pass = Self::open(
                encoder,
                working.views[1 - index],
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                "Backdrop Blur",
            );
            for slot in slots.clone() {
                let params = Params {
                    src_rect: normalised(slot.at, working.size),
                    direction,
                    ..slot.params
                };
                let bind = self.bind(device, working.views[index], None, params);
                Self::draw(&mut pass, &self.blur, &bind, &[], slot.at);
            }
        }
    }

    /// Blur a layer's texture into `into`, by `plan`.
    ///
    /// `source` holds the layer's content in its top-left `content` texels;
    /// the result covers that and `plan.reach()` pixels beyond it on every
    /// side, shrunk by `plan.shrink`, in `into.views[0]`'s top-left `region`
    /// texels. Past the content the source reads transparent — the layer
    /// keeps a texel of empty edge, and the clamped sampler repeats it.
    pub(super) fn blur_layer(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        source: (&wgpu::TextureView, (u32, u32)),
        into: Working<'_>,
        region: (u32, u32),
        plan: super::layer_blur::BlurPlan,
    ) {
        let (view, (width, height)) = source;
        let reach = plan.reach() as f32;
        let span = (
            (region.0 * plan.shrink) as f32,
            (region.1 * plan.shrink) as f32,
        );
        let slot = Slot {
            source: [
                -reach / width as f32,
                -reach / height as f32,
                span.0 / width as f32,
                span.1 / height as f32,
            ],
            at: (0, 0, region.0, region.1),
            params: Params {
                sigma: plan.sigma,
                taps: plan.taps,
                ..Params::zeroed()
            },
        };
        self.gaussian(device, encoder, view, into, std::iter::once(slot));
    }

    /// Copy the offscreen scene onto the swapchain.
    pub fn present(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
    ) {
        let Some(scene) = self.scene() else {
            return;
        };
        let bind = self.bind(
            device,
            &scene.view,
            None,
            // The blit runs `fs_downsample`, which reads `src_rect` and
            // nothing else. A `curvature` and a `dst_size` were set here too
            // and went unread — copied from the passes that do read them, and
            // kept by nobody noticing, until a mutant deleted one and no test
            // objected.
            Params {
                src_rect: [0.0, 0.0, 1.0, 1.0],
                ..Params::zeroed()
            },
        );
        let mut pass = Self::open(
            encoder,
            target,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            "Backdrop Blit",
        );
        Self::draw(
            &mut pass,
            &self.blit,
            &bind,
            &[],
            (0, 0, scene.width, scene.height),
        );
    }
}

/// A viewport on a target, in pixels: `(x, y, width, height)`.
type Viewport = (u32, u32, u32, u32);

/// The scene's own pass, resumed over what the effects filtered.
fn resume<'e>(encoder: &'e mut wgpu::CommandEncoder, scene: &'e Scene) -> wgpu::RenderPass<'e> {
    super::render::begin_pass(
        encoder,
        &scene.view,
        wgpu::LoadOp::Load,
        "Renderer Render Pass",
    )
}

/// Whether two viewports share a pixel.
fn meet(a: Viewport, b: Viewport) -> bool {
    a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3
}

/// A backdrop effect of a group, as the renderer hands it over: the region it
/// filters, the mask that cuts it when the shape's own corners do not, and the
/// contour drawn round that mask.
pub struct Frost {
    pub region: BackdropRegion,
    pub mask: Option<CoverageMask>,
    pub outline: Option<(Color, f32)>,
}

/// A frost of the group, placed: where it reads and writes on the scene, and
/// how it is shrunk and blurred.
struct Planned {
    viewport: Viewport,
    slot: Slot,
    mask: Option<CoverageMask>,
    outline: Option<(Color, f32)>,
}

/// One region a [`gaussian`](BackdropRenderer::gaussian) shrinks and blurs:
/// the rect of the source it reads, normalised, the texels of the working
/// texture it is shrunk into, and the uniforms its draws share.
#[derive(Clone, Copy)]
struct Slot {
    source: [f32; 4],
    at: Viewport,
    params: Params,
}

/// Two textures a blur ping-pongs between, and how large they are.
#[derive(Clone, Copy)]
pub(super) struct Working<'a> {
    pub(super) views: [&'a wgpu::TextureView; 2],
    pub(super) size: (u32, u32),
}

impl Targets {
    fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        scene: Option<(u32, u32)>,
        (work_width, work_height): (u32, u32),
    ) -> Self {
        let make = |label: &str, width: u32, height: u32| {
            make_target(device, format, label, (width, height))
        };

        let scene = scene.map(|(width, height)| {
            let (width, height) = (width.max(1), height.max(1));
            let texture = make("Backdrop Scene", width, height);
            let view = texture.create_view(&Default::default());
            SceneTarget {
                width,
                height,
                _texture: texture,
                view,
            }
        });
        // One allocation serves every card on screen — each writes only the
        // slot its own pixels shrink to — and at `WORKING_SCALE` down it costs
        // a sixteenth of a full-size target.
        let working = [
            make("Backdrop Working 0", work_width, work_height),
            make("Backdrop Working 1", work_width, work_height),
        ];
        let working_views = [
            working[0].create_view(&Default::default()),
            working[1].create_view(&Default::default()),
        ];

        Self {
            scene,
            work_width,
            work_height,
            working,
            working_views,
        }
    }

    fn working(&self) -> Working<'_> {
        Working {
            views: [&self.working_views[0], &self.working_views[1]],
            size: (self.work_width, self.work_height),
        }
    }
}

/// `viewport` as a fraction of a texture `size` texels large.
fn normalised((x, y, width, height): Viewport, size: (u32, u32)) -> [f32; 4] {
    [
        x as f32 / size.0 as f32,
        y as f32 / size.1 as f32,
        width as f32 / size.0 as f32,
        height as f32 / size.1 as f32,
    ]
}

/// A texture the passes here can draw into and read back from.
pub(super) fn make_target(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    label: &str,
    (width, height): (u32, u32),
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    /// The uniform is one layout written twice, and the chain head took four
    /// bytes that were padding: the shader has to read it, and everything
    /// after it, from the bytes the struct wrote them to.
    #[test]
    fn the_shader_reads_the_clip_where_the_params_put_it() {
        let (wgsl, size) = super::super::gpu::instance_layout::wgsl_fields(
            "src/renderer/backdrop_shader.wgsl",
            "Params",
        );
        let at = |name: &str| {
            wgsl.iter()
                .find(|(field, _)| field == name)
                .unwrap_or_else(|| panic!("`Params` in the shader has no `{name}`"))
                .1
        };
        assert_eq!(at("stroke_width"), offset_of!(Params, stroke_width));
        assert_eq!(at("clip_chain"), offset_of!(Params, clip_chain));
        assert_eq!(at("clip_rect"), offset_of!(Params, clip_rect));
        assert_eq!(at("opacity"), offset_of!(Params, opacity));
        assert_eq!(at("merged"), offset_of!(Params, merged));
        assert_eq!(size, size_of::<Params>());
    }
}
