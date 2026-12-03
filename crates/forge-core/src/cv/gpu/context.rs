use std::{
    mem::MaybeUninit,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use wgpu::{Buffer, BufferUsages as Usage};

use super::{Job, MAX_IMAGE_PIXELS, MAX_TEMPLATE_PIXELS};

// One bounded, reusable workspace for all devices. The caller uses try_lock,
// so concurrent scripts never queue behind an occupied GPU workspace.
pub(super) struct GpuContext {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    bind: wgpu::BindGroup,
    input: Buffer,
    template: Buffer,
    output: Buffer,
    staging: Buffer,
    params: Buffer,
    image_pixels: Vec<u32>,
    template_pixels: Vec<u32>,
    last_image: u64,
    last_used: Instant,
    failed: Arc<AtomicBool>,
}

impl GpuContext {
    pub(super) fn new() -> Result<Self> {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::PRIMARY;
        let instance = wgpu::Instance::new(descriptor);
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .context("no native GPU adapter")?;
        let info = adapter.get_info();
        if !matches!(
            info.device_type,
            wgpu::DeviceType::DiscreteGpu
                | wgpu::DeviceType::IntegratedGpu
                | wgpu::DeviceType::VirtualGpu
        ) {
            bail!("no hardware GPU adapter");
        }
        // The workspace has a few fixed compute buffers, not a game's
        // texture heap. Avoid the much larger performance-oriented default
        // allocator blocks, especially on integrated/low-memory GPUs.
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .context("could not open compute device")?;
        let failed = Arc::new(AtomicBool::new(false));
        let errors = failed.clone();
        device.on_uncaptured_error(Arc::new(move |error| {
            errors.store(true, Ordering::Release);
            tracing::warn!(%error, "GPU vision device error; using CPU");
        }));
        let lost = failed.clone();
        device.set_device_lost_callback(move |reason, message| {
            lost.store(true, Ordering::Release);
            tracing::debug!(?reason, %message, "GPU vision device lost");
        });
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("forge coarse correlation"),
            source: wgpu::ShaderSource::Wgsl(include_str!("correlation.wgsl").into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("forge coarse correlation"),
            layout: None,
            module: &module,
            entry_point: Some("correlate"),
            compilation_options: Default::default(),
            cache: None,
        });
        if let Some(error) = pollster::block_on(validation.pop()) {
            bail!("GPU shader: {error}");
        }
        let buffer = |name, bytes, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(name),
                size: bytes,
                usage,
                mapped_at_creation: false,
            })
        };
        let image_bytes = (MAX_IMAGE_PIXELS * 4) as u64;
        let input = buffer(
            "forge search",
            image_bytes,
            Usage::STORAGE | Usage::COPY_DST,
        );
        let template = buffer(
            "forge template",
            (MAX_TEMPLATE_PIXELS * 4) as u64,
            Usage::STORAGE | Usage::COPY_DST,
        );
        let output = buffer(
            "forge scores",
            image_bytes,
            Usage::STORAGE | Usage::COPY_SRC,
        );
        let staging = buffer(
            "forge score readback",
            image_bytes,
            Usage::MAP_READ | Usage::COPY_DST,
        );
        let params = buffer("forge dimensions", 64, Usage::UNIFORM | Usage::COPY_DST);
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("forge correlation buffers"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: input.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: template.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: output.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: params.as_entire_binding(),
                },
            ],
        });
        if failed.load(Ordering::Acquire) {
            bail!("GPU initialization failed");
        }
        tracing::info!(gpu = %info.name, backend = ?info.backend, "GPU vision compute adapter available");
        Ok(Self {
            device,
            queue,
            pipeline,
            bind,
            input,
            template,
            output,
            staging,
            params,
            image_pixels: Vec::new(),
            template_pixels: Vec::new(),
            last_image: 0,
            last_used: Instant::now(),
            failed,
        })
    }

    pub(super) fn idle_for(&self) -> Duration {
        self.last_used.elapsed()
    }

    pub(super) fn score(
        &mut self,
        job: &Job<'_>,
        output: &mut [MaybeUninit<f32>],
        image_key: u64,
    ) -> Result<bool> {
        if self.failed.load(Ordering::Acquire) {
            bail!("GPU device is unavailable");
        }
        self.last_used = Instant::now();
        job.template.pack(&mut self.template_pixels);
        let Some((anchor, sums, variance)) = template_statistics(&self.template_pixels) else {
            // Constant or very low-variance templates are numerically sensitive.
            return Ok(false);
        };
        if image_key == 0 || self.last_image != image_key {
            job.image.pack(&mut self.image_pixels);
            self.queue
                .write_buffer(&self.input, 0, bytemuck::cast_slice(&self.image_pixels));
            self.last_image = image_key;
        }
        self.queue.write_buffer(
            &self.template,
            0,
            bytemuck::cast_slice(&self.template_pixels),
        );
        let (width, height) = job.output_size();
        let area = self.template_pixels.len() as u32;
        let params = [
            job.image.width as u32,
            job.image.height as u32,
            job.template.width as u32,
            job.template.height as u32,
            width as u32,
            height as u32,
            anchor,
            area,
            sums[0] as u32,
            sums[1] as u32,
            sums[2] as u32,
            0,
            variance.to_bits(),
            (1.0f32 / area as f32).to_bits(),
            0,
            0,
        ];
        self.queue
            .write_buffer(&self.params, 0, bytemuck::cast_slice(&params));
        let size = (output.len() * 4) as u64;
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind, &[]);
            pass.dispatch_workgroups((width as u32).div_ceil(8), (height as u32).div_ceil(8), 1);
        }
        encoder.copy_buffer_to_buffer(&self.output, 0, &self.staging, 0, size);
        let submission = self.queue.submit([encoder.finish()]);
        let slice = self.staging.slice(..size);
        let (tx, rx) = mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(Duration::from_secs(1)),
            })
            .map_err(|error| anyhow!("GPU readback wait: {error}"))?;
        rx.try_recv()
            .context("GPU readback callback not completed")??;
        {
            let view = slice
                .get_mapped_range()
                .context("GPU score buffer is not mapped")?;
            let values: &[f32] = bytemuck::cast_slice(&view);
            if self.failed.load(Ordering::Acquire)
                || values.iter().any(|v| !v.is_finite() || v.abs() > 1.001)
            {
                bail!("invalid GPU correlation scores");
            }
            for (destination, &value) in output.iter_mut().zip(values) {
                destination.write(value);
            }
        }
        self.staging.unmap();
        Ok(true)
    }
}

fn template_statistics(pixels: &[u32]) -> Option<(u32, [i32; 3], f32)> {
    let n = pixels.len() as i64;
    let mut sums = [0i64; 3];
    let mut squares = [0i64; 3];
    for &pixel in pixels {
        for c in 0..3 {
            let v = ((pixel >> (8 * c)) & 255) as i64;
            sums[c] += v;
            squares[c] += v * v;
        }
    }
    let mut anchor = 0u32;
    let mut centered = [0i32; 3];
    let mut variance = 0.0;
    for c in 0..3 {
        let mean = (sums[c] + n / 2) / n;
        anchor |= (mean as u32) << (8 * c);
        centered[c] = (sums[c] - mean * n) as i32;
        variance += (squares[c] * n - sums[c] * sums[c]) as f64 / n as f64;
    }
    // Avoid unstable comparison with OpenCV's floating-point correlation on
    // nearly solid colors. The normal CPU matcher handles those exactly as before.
    (variance >= 4.0 * n as f64).then_some((anchor, centered, variance as f32))
}
