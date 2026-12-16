//! A video's textures, and the pass that turns a frame into one an image quad
//! can draw.
//!
//! A frame arrives as NV12. Its two planes are written into textures the
//! stream keeps, and one draw converts them into a third, an ordinary RGBA
//! texture. From there a video is an image: its quad is cut, turned and faded
//! by the code that cuts, turns and fades every other, and the shader they
//! share knows nothing of it.
//!
//! All of it is done once a frame of *video*. A surface repainting around a
//! paused one finds its frame already converted and only draws the quad.

use std::rc::{Rc, Weak};

use wgpu::util::DeviceExt;
use wgpu::{BindGroup, BindGroupLayout, CommandEncoder, Device, Queue, RenderPipeline};
use wgpu::{Sampler, Texture, TextureFormat, TextureView};

use super::backdrop_pass::make_target;
use super::commands::DrawCommand;
use super::flatten::FlattenedCommand;
use super::image_quad::{Composite, display_rect_and_uv};
use super::render::begin_pass;
use crate::video::frame::{FrameFormat, FrameMark, VideoFrame, VideoStream};

/// The pass's uniform: what a [`FrameFormat`] asks of it.
#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    red: [f32; 4],
    green: [f32; 4],
    blue: [f32; 4],
    across: [f32; 4],
    down: [f32; 4],
}

impl Params {
    fn of(format: &FrameFormat) -> Self {
        let [red, green, blue] = format.colour.to_rgb();
        let [across, down] = format
            .orientation
            .to_stored(format.size)
            .map(|[x, y, one]| [x, y, one, 0.0]);
        Self {
            red,
            green,
            blue,
            across,
            down,
        }
    }
}

/// What converts, the same for every stream.
struct Converter {
    pipeline: RenderPipeline,
    layout: BindGroupLayout,
    sampler: Sampler,
}

/// What one stream keeps from frame to frame, remade only when the format of
/// its frames changes.
struct StreamTextures {
    stream: Weak<()>,
    format: FrameFormat,
    luma: Texture,
    chroma: Texture,
    /// Reads the two above, with what the format asks of the pass.
    source: BindGroup,
    converted: TextureView,
    /// Reads `converted`, as any image's texture is read.
    drawn: Rc<BindGroup>,
    /// The frame `converted` holds.
    holds: FrameMark,
}

/// What videos have cost the GPU so far.
#[cfg(feature = "testing")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoCounts {
    /// Videos that have textures now.
    pub streams: usize,
    /// How many times a set of textures was made for one.
    pub textures_made: u64,
    /// How many frames were written into them.
    pub frames_written: u64,
}

/// Every stream's textures.
#[derive(Default)]
pub(super) struct VideoTextures {
    /// Made with the first frame, so a surface without a video has none.
    converter: Option<Converter>,
    streams: Vec<StreamTextures>,
    /// The size last said to be too large.
    refused: Option<(u32, u32)>,
    #[cfg(feature = "testing")]
    counts: VideoCounts,
}

impl VideoTextures {
    /// What to lay down for `cmd`, if it is a video's: the frame
    /// [`convert`](Self::convert) was last given.
    pub(super) fn composite(&self, cmd: &FlattenedCommand) -> Option<Composite> {
        let DrawCommand::Video {
            stream,
            frame,
            rect,
            content_fit,
        } = &*cmd.command
        else {
            return None;
        };
        let textures = self.streams.iter().find(|t| stream.is(&t.stream))?;
        let (width, height) = frame.natural_size();
        let (rect, uv) = display_rect_and_uv(rect, width, height, *content_fit);
        Some(Composite {
            bind_group: textures.drawn.clone(),
            rect,
            uv,
        })
    }

    /// Have every video among `commands` hold the frame it is to draw, written
    /// and converted if it is not the one it holds already. `bind` makes the
    /// bind group the result is drawn through.
    pub(super) fn convert(
        &mut self,
        device: &Device,
        queue: &Queue,
        encoder: &mut CommandEncoder,
        commands: &[FlattenedCommand],
        bind: impl Fn(&TextureView) -> Rc<BindGroup>,
    ) {
        for cmd in commands {
            if let DrawCommand::Video { stream, frame, .. } = &*cmd.command {
                self.convert_one(device, queue, encoder, (stream, frame), &bind);
            }
        }
    }

    fn convert_one(
        &mut self,
        device: &Device,
        queue: &Queue,
        encoder: &mut CommandEncoder,
        (stream, frame): (&VideoStream, &VideoFrame),
        bind: &impl Fn(&TextureView) -> Rc<BindGroup>,
    ) {
        let at = self.streams.iter().position(|t| stream.is(&t.stream));
        if at.is_some_and(|at| self.streams[at].holds.is(frame)) {
            return;
        }
        let Some([luma, chroma]) = frame.planes() else {
            return;
        };
        let format = frame.format();
        let (width, height) = format.size;
        let limit = device.limits().max_texture_dimension_2d;
        if width == 0 || height == 0 {
            return;
        }
        if width > limit || height > limit {
            // Once, and not for every frame of it.
            if self.refused != Some(format.size) {
                log::error!("a {width}x{height} video is past the texture limit of {limit}");
                self.refused = Some(format.size);
            }
            return;
        }

        let converter = self.converter.get_or_insert_with(|| Converter::new(device));
        let at = match at {
            Some(at) if self.streams[at].format == format => at,
            _ => {
                self.streams.retain(|t| !stream.is(&t.stream));
                self.streams
                    .push(StreamTextures::new(device, converter, stream, frame, bind));
                #[cfg(feature = "testing")]
                {
                    self.counts.textures_made += 1;
                }
                self.streams.len() - 1
            }
        };
        let textures = &mut self.streams[at];
        write_plane(queue, &textures.luma, luma);
        write_plane(queue, &textures.chroma, chroma);
        textures.holds = frame.mark();
        #[cfg(feature = "testing")]
        {
            self.counts.frames_written += 1;
        }

        let mut pass = begin_pass(
            encoder,
            &textures.converted,
            wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            "Video Pass",
        );
        pass.set_pipeline(&converter.pipeline);
        pass.set_bind_group(0, &textures.source, &[]);
        pass.draw(0..3, 0..1);
    }

    /// Let go of what belongs to videos that are gone.
    pub(super) fn trim(&mut self) {
        self.streams
            .retain(|textures| textures.stream.strong_count() > 0);
    }

    #[cfg(feature = "testing")]
    pub(super) fn counts(&self) -> VideoCounts {
        VideoCounts {
            streams: self.streams.len(),
            ..self.counts
        }
    }
}

/// Write a whole plane, whose rows may be longer than what they hold.
fn write_plane(queue: &Queue, texture: &Texture, (samples, stride): (&[u8], u32)) {
    queue.write_texture(
        texture.as_image_copy(),
        samples,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride),
            rows_per_image: None,
        },
        texture.size(),
    );
}

impl StreamTextures {
    fn new(
        device: &Device,
        converter: &Converter,
        stream: &VideoStream,
        frame: &VideoFrame,
        bind: &impl Fn(&TextureView) -> Rc<BindGroup>,
    ) -> Self {
        let format = frame.format();
        let size = format.size;
        let plane = |label, (width, height), format| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let luma = plane("Video Luma", size, TextureFormat::R8Unorm);
        let chroma = plane(
            "Video Chroma",
            (size.0.div_ceil(2), size.1.div_ceil(2)),
            TextureFormat::Rg8Unorm,
        );
        let params = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Video Params"),
            contents: bytemuck::bytes_of(&Params::of(&format)),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let converted = make_target(
            device,
            TextureFormat::Rgba8Unorm,
            "Video Frame",
            format.stood(),
        )
        .create_view(&Default::default());
        let source = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Video Bind Group"),
            layout: &converter.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(
                        &luma.create_view(&Default::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(
                        &chroma.create_view(&Default::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&converter.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: params.as_entire_binding(),
                },
            ],
        });
        Self {
            stream: stream.mark(),
            format,
            luma,
            chroma,
            source,
            drawn: bind(&converted),
            converted,
            holds: frame.mark(),
        }
    }
}

impl Converter {
    fn new(device: &Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Video Shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("video_shader.wgsl").into()),
        });
        let texture = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                multisampled: false,
                view_dimension: wgpu::TextureViewDimension::D2,
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Video Bind Group Layout"),
            entries: &[
                texture(0),
                texture(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(size_of::<Params>() as u64),
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Video Pipeline Layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Video Pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(TextureFormat::Rgba8Unorm.into())],
                compilation_options: Default::default(),
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        // Clamped, as every sampler's default is.
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Video Chroma Sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            pipeline,
            layout,
            sampler,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    /// The uniform is one layout written twice.
    #[test]
    fn the_shader_reads_the_params_where_rust_puts_them() {
        let (wgsl, size) = super::super::gpu::instance_layout::wgsl_fields(
            "src/renderer/video_shader.wgsl",
            "Params",
        );
        let rust = [
            ("red", offset_of!(Params, red)),
            ("green", offset_of!(Params, green)),
            ("blue", offset_of!(Params, blue)),
            ("across", offset_of!(Params, across)),
            ("down", offset_of!(Params, down)),
        ];
        assert_eq!(wgsl.len(), rust.len());
        for ((field, at), (name, offset)) in wgsl.iter().zip(rust) {
            assert_eq!((field.as_str(), *at), (name, offset));
        }
        assert_eq!(size, size_of::<Params>());
    }
}
