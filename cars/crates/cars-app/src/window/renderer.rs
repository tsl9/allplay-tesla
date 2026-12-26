// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/PictureGl.kt).

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

use anyhow::{Context as _, anyhow, bail};
use cars_media::{ColorSpace, PixelFormat, VideoFrame};
use winit::window::Window;

use super::input::{content_area, letterbox};

const MODE_I420: u32 = 0;
const MODE_NV12: u32 = 1;
const MODE_RGBA: u32 = 2;
const MODE_SOLID: u32 = 3;
const PARAMS_SIZE: u64 = 80;
const PLACEHOLDER_RGB: [f32; 3] = [0.17, 0.17, 0.18];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaneSpec {
    pub texture_format: wgpu::TextureFormat,
    pub width: u32,
    pub height: u32,
    pub row_bytes: usize,
    pub stride: usize,
}

/// The textures `frame` needs, after checking that its planes hold every row they claim to.
pub fn plane_specs(frame: &VideoFrame) -> anyhow::Result<Vec<PlaneSpec>> {
    let (width, height) = (frame.width, frame.height);
    if width == 0 || height == 0 {
        bail!("empty frame {width}x{height}");
    }
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    let shapes: &[(wgpu::TextureFormat, u32, u32, usize)] = match frame.format {
        PixelFormat::I420 => &[
            (wgpu::TextureFormat::R8Unorm, width, height, 1),
            (wgpu::TextureFormat::R8Unorm, chroma_width, chroma_height, 1),
            (wgpu::TextureFormat::R8Unorm, chroma_width, chroma_height, 1),
        ],
        PixelFormat::Nv12 => &[
            (wgpu::TextureFormat::R8Unorm, width, height, 1),
            (wgpu::TextureFormat::Rg8Unorm, chroma_width, chroma_height, 2),
        ],
        PixelFormat::Rgba => &[(wgpu::TextureFormat::Rgba8Unorm, width, height, 4)],
    };
    if frame.planes.len() < shapes.len() || frame.strides.len() < shapes.len() {
        bail!(
            "{:?} frame with {} planes and {} strides",
            frame.format,
            frame.planes.len(),
            frame.strides.len()
        );
    }
    shapes
        .iter()
        .zip(frame.planes.iter().zip(&frame.strides))
        .enumerate()
        .map(
            |(index, (&(texture_format, w, h, bytes_per_pixel), (plane, &stride)))| {
                let row_bytes = usize::try_from(w)?
                    .checked_mul(bytes_per_pixel)
                    .ok_or_else(|| anyhow!("plane {index} row too long"))?;
                if stride < row_bytes {
                    bail!("plane {index} stride {stride} below its row of {row_bytes} bytes");
                }
                u32::try_from(stride).with_context(|| format!("plane {index} stride {stride}"))?;
                let needed = usize::try_from(h - 1)?
                    .checked_mul(stride)
                    .and_then(|rows| rows.checked_add(row_bytes))
                    .ok_or_else(|| anyhow!("plane {index} too large"))?;
                if plane.len() < needed {
                    bail!("plane {index} holds {} bytes, {needed} needed", plane.len());
                }
                Ok(PlaneSpec {
                    texture_format,
                    width: w,
                    height: h,
                    row_bytes,
                    stride,
                })
            },
        )
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlaneKey {
    format: PixelFormat,
    width: u32,
    height: u32,
}

struct Planes {
    key: PlaneKey,
    textures: Vec<wgpu::Texture>,
    bind_group: wgpu::BindGroup,
    color: ColorSpace,
}

/// Draws the newest picture letterboxed into the window's surface, black around it, or while there is none the
/// notice, or the placeholder.
pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    configured: bool,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
    blank: wgpu::BindGroup,
    planes: Option<Planes>,
    notice: Option<Planes>,
    srgb_target: bool,
}

impl Renderer {
    pub fn new(window: Arc<Window>) -> anyhow::Result<Self> {
        let size = window.inner_size();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(
            window.clone(),
        )));
        let surface = instance
            .create_surface(window)
            .context("cannot create the window surface")?;
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .context("no graphics adapter can draw to the window")?;
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("cars window"),
            required_limits: wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .context("cannot open the graphics device")?;
        tracing::info!(
            "window renderer on {:?} ({:?})",
            adapter.get_info().name,
            adapter.get_info().backend
        );

        let capabilities = surface.get_capabilities(&adapter);
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(|&format| !is_srgb(format))
            .or_else(|| capabilities.formats.first().copied())
            .context("the window surface offers no format")?;
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .context("the window surface is not supported by the adapter")?;
        config.format = format;
        config.present_mode = wgpu::PresentMode::AutoNoVsync;
        config.desired_maximum_frame_latency = 1;
        let configured = size.width > 0 && size.height > 0;
        if configured {
            surface.configure(&device, &config);
        }

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("picture"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });
        let texture_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("picture"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(PARAMS_SIZE),
                    },
                    count: None,
                },
                texture_entry(1),
                texture_entry(2),
                texture_entry(3),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("picture"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("picture"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("picture"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("picture params"),
            size: PARAMS_SIZE,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let blank_texture = device.create_texture(&texture_descriptor(wgpu::TextureFormat::R8Unorm, 1, 1));
        let blank_view = blank_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let blank = bind_group(
            &device,
            &layout,
            &params,
            &sampler,
            [&blank_view, &blank_view, &blank_view],
        );

        Ok(Self {
            surface,
            device,
            queue,
            config,
            configured,
            pipeline,
            layout,
            sampler,
            params,
            blank,
            planes: None,
            notice: None,
            srgb_target: is_srgb(format),
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            self.configured = false;
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        self.configured = true;
    }

    pub fn surface_size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    pub fn picture_size(&self) -> Option<(u32, u32)> {
        self.planes.as_ref().map(|planes| (planes.key.width, planes.key.height))
    }

    pub fn clear_picture(&mut self) {
        self.planes = None;
    }

    pub fn has_picture(&self) -> bool {
        self.planes.is_some()
    }

    /// Copies `frame`'s planes into the picture's textures; nothing changes when the frame is malformed.
    pub fn upload(&mut self, frame: &VideoFrame) -> anyhow::Result<()> {
        let mut planes = self.planes.take();
        let result = self.upload_into(&mut planes, frame);
        self.planes = planes;
        result
    }

    /// `frame`, drawn in place of the placeholder until it is replaced or `None` takes it away.
    pub fn set_notice(&mut self, frame: Option<&VideoFrame>) -> anyhow::Result<()> {
        let Some(frame) = frame else {
            self.notice = None;
            return Ok(());
        };
        let mut notice = self.notice.take();
        let result = self.upload_into(&mut notice, frame);
        self.notice = notice;
        result
    }

    fn upload_into(&self, slot: &mut Option<Planes>, frame: &VideoFrame) -> anyhow::Result<()> {
        let specs = plane_specs(frame)?;
        let key = PlaneKey {
            format: frame.format,
            width: frame.width,
            height: frame.height,
        };
        if slot.as_ref().map(|planes| planes.key) != Some(key) {
            *slot = Some(self.create_planes(key, &specs));
        }
        let Some(planes) = slot else {
            return Ok(());
        };
        planes.color = frame.color;
        for ((spec, texture), data) in specs.iter().zip(&planes.textures).zip(&frame.planes) {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(u32::try_from(spec.stride)?),
                    rows_per_image: Some(spec.height),
                },
                wgpu::Extent3d {
                    width: spec.width,
                    height: spec.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        Ok(())
    }

    /// Draws one frame: the picture, or the notice or placeholder at `placeholder`'s shape, letterboxed on black
    /// below the surface's top `top` pixels.
    pub fn render(&mut self, placeholder: (u32, u32), top: u32) {
        if !self.configured {
            return;
        }
        let (texture, suboptimal) = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture) => (texture, false),
            wgpu::CurrentSurfaceTexture::Suboptimal(texture) => (texture, true),
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => return,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                tracing::warn!("window surface validation error");
                return;
            }
        };
        let (bind_group, mode, picture, color) = match (&self.planes, &self.notice) {
            (Some(planes), _) => (
                &planes.bind_group,
                mode_of(planes.key.format),
                (planes.key.width, planes.key.height),
                planes.color,
            ),
            (None, Some(notice)) => (
                &notice.bind_group,
                mode_of(notice.key.format),
                placeholder,
                notice.color,
            ),
            (None, None) => (&self.blank, MODE_SOLID, placeholder, ColorSpace::default()),
        };
        self.queue.write_buffer(
            &self.params,
            0,
            &params_bytes(mode, self.srgb_target, PLACEHOLDER_RGB, color),
        );
        let view = texture.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("picture") });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("picture"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let content = content_area(self.surface_size(), top);
            if let Some(rect) = letterbox(content.size, picture) {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, bind_group, &[]);
                pass.set_viewport(
                    rect.x as f32,
                    (rect.y + content.top) as f32,
                    rect.width as f32,
                    rect.height as f32,
                    0.0,
                    1.0,
                );
                pass.draw(0..4, 0..1);
            }
        }
        self.queue.submit([encoder.finish()]);
        self.queue.present(texture);
        if suboptimal {
            self.surface.configure(&self.device, &self.config);
        }
    }

    fn create_planes(&self, key: PlaneKey, specs: &[PlaneSpec]) -> Planes {
        let textures: Vec<wgpu::Texture> = specs
            .iter()
            .map(|spec| {
                self.device
                    .create_texture(&texture_descriptor(spec.texture_format, spec.width, spec.height))
            })
            .collect();
        let views: Vec<wgpu::TextureView> = textures
            .iter()
            .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()))
            .collect();
        let view = |index: usize| &views[index.min(views.len().saturating_sub(1))];
        let bind_group = bind_group(
            &self.device,
            &self.layout,
            &self.params,
            &self.sampler,
            [view(0), view(1), view(2)],
        );
        Planes {
            key,
            textures,
            bind_group,
            color: ColorSpace::default(),
        }
    }
}

fn is_srgb(format: wgpu::TextureFormat) -> bool {
    format.remove_srgb_suffix() != format
}

fn mode_of(format: PixelFormat) -> u32 {
    match format {
        PixelFormat::I420 => MODE_I420,
        PixelFormat::Nv12 => MODE_NV12,
        PixelFormat::Rgba => MODE_RGBA,
    }
}

fn params_bytes(mode: u32, srgb_target: bool, color: [f32; 3], yuv: ColorSpace) -> [u8; PARAMS_SIZE as usize] {
    let mut bytes = [0u8; PARAMS_SIZE as usize];
    let header = [mode, u32::from(srgb_target), 0, 0];
    let solid = [color[0], color[1], color[2], 1.0].map(f32::to_bits);
    let rows = yuv.yuv_to_rgb_rows().into_iter().flatten().map(f32::to_bits);
    let words = header.into_iter().chain(solid).chain(rows);
    for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *chunk = word.to_le_bytes();
    }
    bytes
}

fn texture_descriptor(format: wgpu::TextureFormat, width: u32, height: u32) -> wgpu::TextureDescriptor<'static> {
    wgpu::TextureDescriptor {
        label: Some("picture plane"),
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
        texture_binding_view_dimension: None,
    }
}

fn bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    params: &wgpu::Buffer,
    sampler: &wgpu::Sampler,
    planes: [&wgpu::TextureView; 3],
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("picture"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: params.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(planes[0]),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(planes[1]),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(planes[2]),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

/// Runs a future to completion on this thread; wgpu's adapter and device requests resolve at once on
/// native backends, so no executor is needed.
fn block_on<F: Future>(future: F) -> F::Output {
    struct ThreadWaker(Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(format: PixelFormat, width: u32, height: u32, planes: Vec<Vec<u8>>, strides: Vec<usize>) -> VideoFrame {
        VideoFrame {
            width,
            height,
            format,
            planes,
            strides,
            sender_nanos: 0,
            color: ColorSpace::default(),
        }
    }

    #[test]
    fn i420_planes_with_padded_strides() {
        let f = frame(
            PixelFormat::I420,
            5,
            3,
            vec![vec![0; 8 * 2 + 5], vec![0; 4 + 3], vec![0; 4 + 3]],
            vec![8, 4, 4],
        );
        let specs = plane_specs(&f).unwrap();
        assert_eq!(specs.len(), 3);
        assert_eq!(
            (specs[0].width, specs[0].height, specs[0].row_bytes, specs[0].stride),
            (5, 3, 5, 8)
        );
        assert_eq!((specs[1].width, specs[1].height, specs[1].row_bytes), (3, 2, 3));
        assert_eq!(specs[2].texture_format, wgpu::TextureFormat::R8Unorm);
    }

    #[test]
    fn nv12_has_an_interleaved_chroma_plane() {
        let f = frame(PixelFormat::Nv12, 4, 4, vec![vec![0; 16], vec![0; 8]], vec![4, 4]);
        let specs = plane_specs(&f).unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[1].texture_format, wgpu::TextureFormat::Rg8Unorm);
        assert_eq!((specs[1].width, specs[1].height, specs[1].row_bytes), (2, 2, 4));
    }

    #[test]
    fn rgba_is_one_plane_of_four_bytes_per_pixel() {
        let f = frame(PixelFormat::Rgba, 2, 2, vec![vec![0; 16]], vec![8]);
        let specs = plane_specs(&f).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].row_bytes, 8);
    }

    #[test]
    fn malformed_frames_are_rejected() {
        assert!(plane_specs(&frame(PixelFormat::Rgba, 0, 2, vec![vec![]], vec![0])).is_err());
        assert!(plane_specs(&frame(PixelFormat::I420, 4, 4, vec![vec![0; 16]], vec![4])).is_err());
        assert!(plane_specs(&frame(PixelFormat::Rgba, 2, 2, vec![vec![0; 16]], vec![4])).is_err());
        assert!(plane_specs(&frame(PixelFormat::Rgba, 2, 2, vec![vec![0; 15]], vec![8])).is_err());
    }

    #[test]
    fn params_layout_matches_the_shader() {
        let yuv = ColorSpace {
            range: cars_media::ColorRange::Full,
            matrix: cars_media::ColorMatrix::Bt601,
        };
        let bytes = params_bytes(MODE_SOLID, true, [0.5, 0.25, 1.0], yuv);
        assert_eq!(&bytes[0..4], &3u32.to_le_bytes());
        assert_eq!(&bytes[4..8], &1u32.to_le_bytes());
        assert_eq!(&bytes[16..20], &0.5f32.to_le_bytes());
        assert_eq!(&bytes[28..32], &1.0f32.to_le_bytes());
        let rows = yuv.yuv_to_rgb_rows();
        assert_eq!(&bytes[32..36], &rows[0][0].to_le_bytes());
        assert_eq!(&bytes[56..60], &rows[1][2].to_le_bytes());
        assert_eq!(&bytes[76..80], &rows[2][3].to_le_bytes());
    }

    #[test]
    fn shader_parses_and_validates() {
        let module = wgpu::naga::front::wgsl::parse_str(include_str!("shader.wgsl")).unwrap();
        wgpu::naga::valid::Validator::new(
            wgpu::naga::valid::ValidationFlags::all(),
            wgpu::naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
    }
}
