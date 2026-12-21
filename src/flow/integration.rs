//! Offscreen attachments and readback used only by integration tests.
use super::{AppState, FlowEvent, GraphicsFlow, ImageTestResult};
use std::time::Duration;
use wgpu::{Texture, TextureView};
use winit::{dpi::PhysicalSize, event_loop::EventLoopProxy};

// Match the golden images so pixel-space UI layout and scissor coordinates agree.
pub(super) const IMAGE_SIZE: PhysicalSize<u32> = PhysicalSize::new(1024, 768);

pub(super) struct TestFrame {
    texture: Texture,
    pub(super) color: TextureView,
    pub(super) msaa: Option<TextureView>,
    pub(super) depth: TextureView,
}

impl<State: Default> AppState<State> {
    fn get_test_texture(&self, extent3d: wgpu::Extent3d) -> wgpu::Texture {
        self.ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Golden Image Test Output Texture"),
            size: extent3d,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.ctx.config.format.add_srgb_suffix(),
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
    }

    /// Keep depth across frames for work that reads the previous scene.
    fn get_test_depth_texture(
        &mut self,
        extent3d: wgpu::Extent3d,
        sample_count: u32,
    ) -> wgpu::Texture {
        if let Some(depth) = self
            .test_depth
            .as_ref()
            .filter(|d| d.size() == extent3d && d.sample_count() == sample_count)
        {
            return depth.clone();
        }
        let depth = self.ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Test depth texture"),
            size: extent3d,
            mip_level_count: 1,
            sample_count,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            // Readable in the frame stages, like the screen's (`crate::frame`).
            usage: if sample_count > 1 {
                if self.ctx.frame.ms_depth_readable {
                    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING
                } else {
                    wgpu::TextureUsages::RENDER_ATTACHMENT
                }
            } else {
                wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
            },
            view_formats: &[],
        });
        self.test_depth = Some(depth.clone());
        depth
    }

    pub(super) fn test_frame(&mut self) -> TestFrame {
        // WGPU requires a row stride aligned to 256 bytes for RGBA8 copies.
        let extent3d = wgpu::Extent3d {
            width: self
                .ctx
                .config
                .width
                .next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT / 4),
            height: self.ctx.config.height,
            depth_or_array_layers: 1,
        };
        let sample_count = self.ctx.anti_aliasing.sample_count();
        let tex = self.get_test_texture(extent3d);
        let msaa_tex = if sample_count > 1 {
            Some(self.ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("Test MSAA Color Texture"),
                size: extent3d,
                mip_level_count: 1,
                sample_count,
                dimension: wgpu::TextureDimension::D2,
                format: self.ctx.config.format.add_srgb_suffix(),
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            }))
        } else {
            None
        };
        let depth = self.get_test_depth_texture(extent3d, sample_count);

        TestFrame {
            color: tex.create_view(&Default::default()),
            msaa: msaa_tex.map(|texture| texture.create_view(&Default::default())),
            depth: depth.create_view(&Default::default()),
            texture: tex,
        }
    }
}

impl TestFrame {
    pub(super) fn size(&self) -> [u32; 2] {
        [self.texture.width(), self.texture.height()]
    }

    pub(super) fn copy(
        &self,
        device: &wgpu::Device,
        mut encoder: wgpu::CommandEncoder,
    ) -> (wgpu::CommandEncoder, wgpu::Buffer) {
        let bytes_per_pixel = 4;
        let [width, height] = self.size();
        let output_buffer_size = u64::from(bytes_per_pixel * width) * u64::from(height);
        let output_buffer_desc = wgpu::BufferDescriptor {
            size: output_buffer_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            label: None,
            mapped_at_creation: false,
        };
        let output_buffer = device.create_buffer(&output_buffer_desc);
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                aspect: wgpu::TextureAspect::All,
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &output_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_pixel * width),
                    rows_per_image: Some(height),
                },
            },
            self.texture.size(),
        );
        (encoder, output_buffer)
    }

    pub(super) fn check<S, E: Send>(
        &self,
        app: &mut AppState<S>,
        flows: &[Box<dyn GraphicsFlow<S, E>>],
        output_buffer: wgpu::Buffer,
        runtime: &tokio::runtime::Runtime,
        event_loop: &EventLoopProxy<FlowEvent<S, E>>,
    ) {
        let fut_img = async {
            let (tx, rx) = futures_intrusive::channel::shared::oneshot_channel();
            let buffer_slice = output_buffer.slice(..);
            buffer_slice.map_async(wgpu::MapMode::Read, move |result| {
                tx.send(result).unwrap();
            });
            app.ctx
                .device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: Some(Duration::from_secs(3)),
                })
                .unwrap();
            rx.receive().await.unwrap().unwrap();
            let data = buffer_slice
                .get_mapped_range()
                .expect("GPU readback buffer must be mapped");
            let [width, height] = self.size();
            image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(width, height, data).unwrap()
        };
        let mut image = runtime.block_on(fut_img);
        let passed = flows.iter().all(|flow| {
            match flow.render_to_texture(&app.ctx, &mut app.state, &mut image) {
                Ok(ImageTestResult::Passed) => true,
                Ok(ImageTestResult::Waiting) => false,
                Ok(ImageTestResult::Failed) => panic!("Assertion failed"),
                Err(error) => panic!("{error}"),
            }
        });
        if passed {
            event_loop
                .send_event(FlowEvent::Exit)
                .expect("Event loop closed before test exit");
        }
    }
}
