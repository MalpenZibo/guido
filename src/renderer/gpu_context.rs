use std::sync::Arc;

use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use wgpu::{Device, Instance, Queue, Surface, SurfaceConfiguration};

/// How long a device outlives the last surface. Long enough that a dialog
/// closed and opened again straight away finds it still there, rather than
/// paying to build a device and a renderer twice.
pub(crate) const GPU_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// How the GPU device sets memory aside for textures and buffers.
///
/// A device reserves memory in blocks and lends each texture a piece of one.
/// A block goes back only once nothing in it is still alive, so one small
/// texture that lives long — a glyph atlas, a label's text — keeps its
/// whole block reserved after everything beside it has gone. Large blocks
/// mean fewer allocations as a surface animates; small ones mean less memory
/// held for nothing. On an integrated GPU what a block reserves is system
/// RAM, and the process's RSS does not show it.
///
/// Set once, with [`App::gpu_memory`](crate::App::gpu_memory): every surface
/// shares one device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GpuMemory {
    /// Blocks of 128 MB, growing to 256 MB — wgpu's own default. For an
    /// application that draws large textures and does not count its memory.
    Fast,
    /// Blocks of 8 MB, growing to 64 MB as more is needed.
    Balanced,
    /// Blocks of 8 MB that do not grow: the least memory held for nothing,
    /// for a few microseconds more on a frame that allocates. What guido is
    /// mostly for — a bar, a panel, a popup — holds a few small textures for
    /// as long as it runs, and with blocks that grow those keep 64 MB each
    /// reserved after the larger ones beside them have gone.
    #[default]
    Compact,
    /// Blocks of this many bytes: the first block's size, and the most one
    /// grows to. wgpu holds both to between 4 MB and 256 MB, and so does
    /// this. For an application that has measured.
    Blocks(std::ops::Range<u64>),
}

impl GpuMemory {
    /// What wgpu is asked for. wgpu-hal maps its two presets to blocks of
    /// 128-256 MB and 8-64 MB, and holds what it is asked by hand to
    /// between 4 MB and 256 MB.
    pub(crate) fn hints(&self) -> wgpu::MemoryHints {
        match self {
            GpuMemory::Fast => wgpu::MemoryHints::Performance,
            GpuMemory::Balanced => wgpu::MemoryHints::MemoryUsage,
            GpuMemory::Compact => blocks(8 * MB..8 * MB),
            GpuMemory::Blocks(size) => {
                let start = size.start.clamp(4 * MB, 256 * MB);
                blocks(start..size.end.clamp(start, 256 * MB))
            }
        }
    }
}

const MB: u64 = 1 << 20;

/// Blocks of `size` bytes, as wgpu is asked for them by hand.
fn blocks(size: std::ops::Range<u64>) -> wgpu::MemoryHints {
    wgpu::MemoryHints::Manual {
        suballocated_device_memory_block_size: size,
    }
}

/// Where the loop's device comes from.
///
/// The device is held inline although it makes `Lazy` hundreds of bytes
/// larger than the other variants: there is one slot per application, so
/// boxing it would save nothing.
#[allow(clippy::large_enum_variant)]
pub(crate) enum GpuSlot {
    /// Made when a surface needs it, dropped [`GPU_GRACE`] after the last.
    Lazy {
        gpu: Option<GpuContext>,
        /// What the device is asked for each time it is made.
        memory: GpuMemory,
        /// When the last surface closed, while the device is still held.
        idle_since: Option<std::time::Instant>,
    },
    /// One device, held by somebody else for longer than the loop — the test
    /// binary's, which `testing::shared_device` makes once.
    #[cfg(feature = "testing")]
    Shared(&'static GpuContext),
    /// No adapter to be had: what a machine without Vulkan hands the loop.
    #[cfg(feature = "testing")]
    Absent,
}

impl GpuSlot {
    pub(crate) fn lazy(memory: GpuMemory) -> Self {
        GpuSlot::Lazy {
            gpu: None,
            memory,
            idle_since: None,
        }
    }

    /// The device, made now if it has to be. `None` when there is no usable
    /// adapter, which is logged by `GpuContext::try_with`.
    pub(crate) fn get(&mut self) -> Option<&GpuContext> {
        match self {
            GpuSlot::Lazy {
                gpu,
                memory,
                idle_since,
            } => {
                *idle_since = None;
                if gpu.is_none() {
                    *gpu = GpuContext::try_with(memory);
                }
                gpu.as_ref()
            }
            #[cfg(feature = "testing")]
            GpuSlot::Shared(gpu) => Some(gpu),
            #[cfg(feature = "testing")]
            GpuSlot::Absent => None,
        }
    }

    /// No surface is left at `now`: let the device go if it has outlived the
    /// last one by [`GPU_GRACE`]. Whether it went.
    pub(crate) fn release_if_idle(&mut self, now: std::time::Instant) -> bool {
        let GpuSlot::Lazy {
            gpu: gpu @ Some(_),
            idle_since,
            ..
        } = self
        else {
            return false;
        };
        if now < *idle_since.get_or_insert(now) + GPU_GRACE {
            return false;
        }
        *gpu = None;
        *idle_since = None;
        true
    }

    /// When the loop has to wake to let the device go, if it is waiting to.
    pub(crate) fn release_at(&self) -> Option<std::time::Instant> {
        match self {
            GpuSlot::Lazy {
                gpu: Some(_),
                idle_since: Some(since),
                ..
            } => Some(*since + GPU_GRACE),
            _ => None,
        }
    }

    /// The device, if one is held right now.
    #[cfg(feature = "testing")]
    pub(crate) fn held(&self) -> Option<&GpuContext> {
        match self {
            GpuSlot::Lazy { gpu, .. } => gpu.as_ref(),
            GpuSlot::Shared(gpu) => Some(gpu),
            GpuSlot::Absent => None,
        }
    }
}

pub struct GpuContext {
    pub instance: Instance,
    pub device: Arc<Device>,
    pub queue: Arc<Queue>,
    /// Which adapter answered. Kept because a timing is only a fact about the
    /// hardware that produced it: lavapipe and a discrete GPU both draw the
    /// same frame, and only one of them says anything about what a frame
    /// costs. Asking wgpu again later would ask a *second* request_adapter,
    /// which is free to answer differently.
    pub adapter_info: wgpu::AdapterInfo,
}

impl GpuContext {
    /// A device on the first Vulkan adapter that answers, or `None` when there
    /// is none. The reason is logged at error level.
    pub fn try_new() -> Option<Self> {
        Self::try_with(&GpuMemory::default())
    }

    /// [`try_new`](Self::try_new), reserving memory as `memory` says.
    pub(crate) fn try_with(memory: &GpuMemory) -> Option<Self> {
        let instance = Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });

        let adapter =
            match pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: None,
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            })) {
                Ok(adapter) => adapter,
                Err(e) => {
                    log::error!("No Vulkan adapter: {e}");
                    return None;
                }
            };

        let (device, queue) =
            match pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("Guido Device"),
                required_features: wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
                required_limits: wgpu::Limits::default(),
                memory_hints: memory.hints(),
                experimental_features: wgpu::ExperimentalFeatures::default(),
                trace: wgpu::Trace::Off,
            })) {
                Ok(pair) => pair,
                Err(e) => {
                    log::error!(
                        "Adapter {:?} cannot make a device: {e}",
                        adapter.get_info().name
                    );
                    return None;
                }
            };

        Some(Self {
            instance,
            device: Arc::new(device),
            queue: Arc::new(queue),
            adapter_info: adapter.get_info(),
        })
    }

    pub fn create_surface<W>(&self, window: W, width: u32, height: u32) -> SurfaceState
    where
        W: HasWindowHandle + HasDisplayHandle,
    {
        let surface = unsafe {
            self.instance
                .create_surface_unsafe(
                    wgpu::SurfaceTargetUnsafe::from_display_and_window(&window, &window).unwrap(),
                )
                .expect("Failed to create surface")
        };

        // Get surface capabilities and use preferred format
        let caps = surface.get_capabilities(
            &pollster::block_on(self.instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            }))
            .unwrap(),
        );

        // Select a renderable format - prefer Bgra8Unorm or Rgba8Unorm for compatibility
        let format = caps
            .formats
            .iter()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .copied()
            .unwrap_or_else(|| {
                // Fallback to first format that is not 16-bit
                caps.formats
                    .iter()
                    .find(|f| !matches!(f, wgpu::TextureFormat::Rgba16Unorm))
                    .copied()
                    .unwrap_or(caps.formats[0])
            });

        log::info!("Using surface format: {:?}", format);

        let config = SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width,
            height,
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: caps
                .alpha_modes
                .iter()
                .find(|m| **m == wgpu::CompositeAlphaMode::PreMultiplied)
                .copied()
                .unwrap_or_else(|| {
                    caps.alpha_modes
                        .first()
                        .copied()
                        .unwrap_or(wgpu::CompositeAlphaMode::Auto)
                }),
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };

        surface.configure(&self.device, &config);

        SurfaceState {
            surface,
            config,
            device: self.device.clone(),
            queue: self.queue.clone(),
        }
    }

    /// The bytes of texture memory this device holds right now, once what has
    /// been dropped is really gone.
    ///
    /// For the tests that ask whether a glyph atlas keeps growing: glyphon
    /// will not say how big its atlas is, but the device it allocates from
    /// can. Needs wgpu's `counters`, which the dev-dependency turns on.
    #[cfg(test)]
    pub(crate) fn texture_bytes(&self) -> isize {
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("the device never went idle");
        self.device
            .get_internal_counters()
            .hal
            .texture_memory
            .read()
    }
}

pub struct SurfaceState {
    pub surface: Surface<'static>,
    pub config: SurfaceConfiguration,
    pub device: Arc<Device>,
    pub queue: Arc<Queue>,
}

impl SurfaceState {
    pub fn resize(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.config.width = width;
            self.config.height = height;
            self.surface.configure(&self.device, &self.config);
        }
    }

    pub fn width(&self) -> u32 {
        self.config.width
    }

    pub fn height(&self) -> u32 {
        self.config.height
    }
}

/// Where a drawn frame lands.
///
/// A swapchain is a compositor's: it hands out a texture, takes it back, and
/// shows it. A texture is the caller's, and nobody shows it — which is the only
/// difference, and the reason a frame can be inspected without a compositor at
/// all. Everything upstream of here draws the same commands either way.
pub enum RenderTarget {
    /// The compositor's swapchain. Acquired per frame, presented after.
    Swapchain(SurfaceState),
    /// A texture the caller owns and can read back.
    #[cfg(any(test, feature = "testing"))]
    Offscreen(OffscreenTarget),
}

/// A texture a frame is drawn into, with the handles needed to read it back.
///
/// The texture is the only state: it already knows its size and its format, so
/// storing either beside it would be a second copy of a fact that cannot drift
/// while it is derived.
#[cfg(any(test, feature = "testing"))]
pub struct OffscreenTarget {
    pub texture: wgpu::Texture,
    pub device: Arc<Device>,
    pub queue: Arc<Queue>,
}

#[cfg(any(test, feature = "testing"))]
impl OffscreenTarget {
    /// The colour at one pixel, in the texture's own format.
    pub fn read_pixel(&self, x: u32, y: u32) -> [u8; 4] {
        self.read_back(|data, bytes_per_row| {
            let at = (y * bytes_per_row + x * 4) as usize;
            [data[at], data[at + 1], data[at + 2], data[at + 3]]
        })
    }

    /// Every pixel, row by row and tightly packed, in the texture's own
    /// format — for a test that compares whole frames rather than points.
    pub fn read_pixels(&self) -> Vec<u8> {
        let row = (self.texture.width() * 4) as usize;
        self.read_back(|data, bytes_per_row| {
            let mut out = Vec::with_capacity(row * self.texture.height() as usize);
            for padded in data.chunks(bytes_per_row as usize) {
                out.extend_from_slice(&padded[..row]);
            }
            out
        })
    }

    /// Copy the texture out and hand `read` the mapped bytes and their row
    /// stride.
    ///
    /// Reading a target back is the whole reason to draw into one, so it lives
    /// here rather than beside whoever asks: the row padding wgpu requires and
    /// the map-then-poll order are the sort of thing that is written correctly
    /// once and copied wrongly after.
    fn read_back<R>(&self, read: impl FnOnce(&[u8], u32) -> R) -> R {
        let (width, height) = (self.texture.width(), self.texture.height());
        let bytes_per_row = (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("guido offscreen readback"),
            size: (bytes_per_row * height) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            self.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([encoder.finish()]);
        buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("readback never completed");
        let data = buffer
            .slice(..)
            .get_mapped_range()
            .expect("the readback buffer was just mapped whole");
        read(&data, bytes_per_row)
    }
}

impl RenderTarget {
    /// A target of `width` by `height` physical pixels, drawn into and kept.
    ///
    /// `COPY_SRC` because a target nobody presents is only useful if it can be
    /// read, and `Rgba8Unorm` because eight bits a channel makes an exact byte
    /// a fair thing to assert.
    #[cfg(any(test, feature = "testing"))]
    pub fn offscreen(gpu: &GpuContext, width: u32, height: u32) -> Self {
        Self::Offscreen(OffscreenTarget {
            texture: offscreen_texture(&gpu.device, width, height),
            device: gpu.device.clone(),
            queue: gpu.queue.clone(),
        })
    }

    pub fn width(&self) -> u32 {
        match self {
            Self::Swapchain(s) => s.width(),
            #[cfg(any(test, feature = "testing"))]
            Self::Offscreen(o) => o.texture.width(),
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            Self::Swapchain(s) => s.height(),
            #[cfg(any(test, feature = "testing"))]
            Self::Offscreen(o) => o.texture.height(),
        }
    }

    /// A swapchain is reconfigured; a texture is replaced.
    ///
    /// Not a no-op for the texture, however tempting: `resolve_geometry` asks
    /// whether the target matches the frame and calls this when it does not, so
    /// a target that quietly declined would report a resize every frame for
    /// ever, repainting the whole tree each time and defeating the incremental
    /// paint the rest of the pipeline is built around.
    pub fn resize(&mut self, width: u32, height: u32) {
        match self {
            Self::Swapchain(s) => s.resize(width, height),
            #[cfg(any(test, feature = "testing"))]
            Self::Offscreen(o) => {
                if width > 0 && height > 0 {
                    o.texture = offscreen_texture(&o.device, width, height);
                }
            }
        }
    }

    pub fn device(&self) -> &Arc<Device> {
        match self {
            Self::Swapchain(s) => &s.device,
            #[cfg(any(test, feature = "testing"))]
            Self::Offscreen(o) => &o.device,
        }
    }

    pub fn queue(&self) -> &Arc<Queue> {
        match self {
            Self::Swapchain(s) => &s.queue,
            #[cfg(any(test, feature = "testing"))]
            Self::Offscreen(o) => &o.queue,
        }
    }

    pub fn format(&self) -> wgpu::TextureFormat {
        match self {
            Self::Swapchain(s) => s.config.format,
            #[cfg(any(test, feature = "testing"))]
            Self::Offscreen(o) => o.texture.format(),
        }
    }
}

#[cfg(any(test, feature = "testing"))]
fn offscreen_texture(device: &Device, width: u32, height: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("guido offscreen target"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::Renderer;

    /// Every guido process holds a device, and on an integrated GPU what it
    /// reserves is system RAM that RSS does not show (#530).
    #[test]
    fn a_renderer_reserves_megabytes_not_hundreds_of_them() {
        let Some(gpu) = crate::or_skip(GpuContext::try_new()) else {
            return;
        };
        let _renderer = Renderer::new(
            gpu.device.clone(),
            gpu.queue.clone(),
            wgpu::TextureFormat::Bgra8UnormSrgb,
        );
        assert_reserves_at_most(&gpu, 16 * MB);
    }

    /// `MemoryHints` cannot be compared, so what it says of itself is.
    fn shown(hints: &wgpu::MemoryHints) -> String {
        format!("{hints:?}")
    }

    fn assert_asks(memory: GpuMemory, hints: wgpu::MemoryHints) {
        assert_eq!(shown(&memory.hints()), shown(&hints), "{memory:?}");
    }

    fn assert_reserves_at_most(gpu: &GpuContext, bytes: u64) {
        let report = gpu
            .device
            .generate_allocator_report()
            .expect("Vulkan sub-allocates, so there is a report");
        assert!(
            report.total_reserved_bytes <= bytes,
            "{} MB reserved for {:.2} MB allocated",
            report.total_reserved_bytes >> 20,
            report.total_allocated_bytes as f64 / f64::from(1 << 20),
        );
    }

    #[test]
    fn each_choice_asks_wgpu_for_its_blocks() {
        assert_asks(GpuMemory::Fast, wgpu::MemoryHints::Performance);
        assert_asks(GpuMemory::Balanced, wgpu::MemoryHints::MemoryUsage);
        assert_asks(GpuMemory::Compact, blocks(8 * MB..8 * MB));
        assert_asks(
            GpuMemory::Blocks(16 * MB..32 * MB),
            blocks(16 * MB..32 * MB),
        );
    }

    /// wgpu holds a block to between 4 MB and 256 MB whatever it is asked,
    /// so what the application asks is held there too, and a block never
    /// grows to less than it started at.
    #[test]
    #[expect(clippy::reversed_empty_ranges, reason = "what is held is the point")]
    fn a_block_size_is_held_to_what_wgpu_allows() {
        assert_asks(GpuMemory::Blocks(0..1 << 40), blocks(4 * MB..256 * MB));
        assert_asks(
            GpuMemory::Blocks(64 * MB..16 * MB),
            blocks(64 * MB..64 * MB),
        );
    }

    /// What `Compact` is for: a small texture that outlives larger ones —
    /// a glyph atlas beside a panel's layers — keeps a block of its own size
    /// reserved, not one grown to hold all of them. What is still reserved
    /// once the larger ones have gone.
    fn reserved_behind_a_small_texture(gpu: &GpuContext) -> u64 {
        let texture = |side| offscreen_texture(&gpu.device, side, side);
        // Forty layers of 1 MB, and an atlas made after them.
        let layers: Vec<_> = (0..40).map(|_| texture(512)).collect();
        let _atlas = texture(64);
        drop(layers);
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("the device answers");
        gpu.device
            .generate_allocator_report()
            .expect("Vulkan sub-allocates, so there is a report")
            .total_reserved_bytes
    }

    /// An application that says nothing has the device a bar wants: one
    /// that does not keep 64 MB reserved behind a glyph atlas.
    #[test]
    fn a_device_nobody_chose_for_keeps_a_small_block() {
        let Some(gpu) = crate::or_skip(GpuContext::try_new()) else {
            return;
        };
        let reserved = reserved_behind_a_small_texture(&gpu);
        assert!(reserved <= 16 * MB, "{} MB reserved", reserved >> 20);
    }

    /// The loop lets its device go when no surface has needed it for a while
    /// and makes another when one does: each reserves as it was asked to.
    /// Asked for what is not the default, so a slot that forgot what it was
    /// asked would be seen to.
    #[test]
    fn every_device_a_slot_makes_reserves_as_asked() {
        let grown = |gpu: &GpuContext| {
            let reserved = reserved_behind_a_small_texture(gpu);
            assert!(
                reserved > 16 * MB,
                "{} MB reserved: blocks that grow keep a grown one",
                reserved >> 20
            );
        };
        let mut slot = GpuSlot::lazy(GpuMemory::Balanced);
        let Some(first) = crate::or_skip(slot.get()) else {
            return;
        };
        grown(first);

        let closed = std::time::Instant::now();
        assert!(!slot.release_if_idle(closed), "the grace starts");
        assert!(slot.release_if_idle(closed + GPU_GRACE), "and ends");
        grown(slot.get().expect("an adapter that answered answers again"));
    }
}
