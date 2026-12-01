//! From the frame MDK draws to the texture the host shows: box-filter halvings on the host's queue.
//!
//! MDK scales the decoded frame to its target in one bilinear pass, which reads 2×2 source pixels
//! per target pixel: shrinking further skips source pixels, which shimmer as the picture moves. So
//! MDK draws into a target [`doublings`] times twice the shown size, shrinking at most 2×, and each
//! pass here halves it, every pixel the mean of the 2×2 below it, down to the shown size.
//!
//! Render thread only.

/// How many times the target is twice the shown `output`, so that MDK shrinks `frame` (the
/// decoded size, as displayed) at most 2×, while the target stays within `max_side`.
pub(crate) fn doublings(output: (u32, u32), frame: (u32, u32), max_side: u32) -> u32 {
    // `KeepAspectRatioCrop` covers the target, shrinking the frame by the smaller ratio.
    let shrink = f64::min(
        f64::from(frame.0) / f64::from(output.0),
        f64::from(frame.1) / f64::from(output.1),
    );
    let longest = u64::from(output.0.max(output.1));
    let mut count = 0;
    while shrink / f64::from(1u32 << count) > 2.0 && longest << (count + 1) <= u64::from(max_side) {
        count += 1;
    }
    count
}

const SHADER: &str = r"
@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var bilinear: sampler;

struct Varyings {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// One triangle over the whole target.
@vertex
fn vertex(@builtin(vertex_index) index: u32) -> Varyings {
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: Varyings;
    out.position = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    return out;
}

// At half the source's size, a target pixel's centre lies on the corner its 2×2 source pixels
// share, where bilinear sampling is their mean. At the same size it is a copy.
@fragment
fn fragment(in: Varyings) -> @location(0) vec4<f32> {
    return textureSampleLevel(source, bilinear, in.uv, 0.0);
}
";

/// The pipeline and sampler every chain shares; one per device.
pub(crate) struct Downscaler {
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
}

impl Downscaler {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("video playback downscale"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("video playback downscale"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vertex"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fragment"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("video playback downscale"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self { pipeline, sampler }
    }

    /// The passes from `source` (MDK's target, `output`'s size times 2^`doublings`) to `output`:
    /// one per doubling, or one copy without any. Both are `Rgba8Unorm`; `output` is a render
    /// attachment.
    pub(crate) fn chain(
        &self,
        device: &wgpu::Device,
        source: &wgpu::Texture,
        output: &wgpu::Texture,
        doublings: u32,
    ) -> Chain {
        let size = (output.width(), output.height());
        // The halvings' targets, largest first, then `output`.
        let mut targets: Vec<wgpu::Texture> = (1..doublings)
            .rev()
            .map(|level| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("video playback downscale level"),
                    size: wgpu::Extent3d {
                        width: size.0 << level,
                        height: size.1 << level,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
                    view_formats: &[],
                })
            })
            .collect();
        targets.push(output.clone());
        let layout = self.pipeline.get_bind_group_layout(0);
        let mut from = source.clone();
        let passes = targets
            .into_iter()
            .map(|target| {
                let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("video playback downscale"),
                    layout: &layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(
                                &from.create_view(&wgpu::TextureViewDescriptor::default()),
                            ),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&self.sampler),
                        },
                    ],
                });
                let view = target.create_view(&wgpu::TextureViewDescriptor::default());
                from = target;
                Pass { bind_group, view }
            })
            .collect();
        Chain {
            pipeline: self.pipeline.clone(),
            passes,
        }
    }
}

struct Pass {
    bind_group: wgpu::BindGroup,
    view: wgpu::TextureView,
}

/// The passes from one MDK target to one shown texture.
pub(crate) struct Chain {
    pipeline: wgpu::RenderPipeline,
    passes: Vec<Pass>,
}

impl Chain {
    /// Submits the passes on `queue`, after MDK's draw, which the queue already waits for.
    pub(crate) fn run(&self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("video playback downscale"),
        });
        for pass in &self.passes {
            let mut render = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("video playback downscale"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &pass.view,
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
            render.set_pipeline(&self.pipeline);
            render.set_bind_group(0, &pass.bind_group, &[]);
            render.draw(0..3, 0..1);
        }
        queue.submit([encoder.finish()]);
    }
}

