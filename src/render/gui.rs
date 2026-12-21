//! Flat drawing and picking share the same optional batch. Custom draws
//! (including scissored ones) stay available without the widget library.
use crate::{context::Context, profiler::Recorder};
use wgpu::RenderPass;

#[cfg(not(feature = "ui"))]
#[derive(Default)]
pub(crate) struct GuiBatch<'a>(std::marker::PhantomData<&'a ()>);

#[cfg(not(feature = "ui"))]
const _: () = assert!(std::mem::size_of::<GuiBatch<'_>>() == 0);

#[cfg(not(feature = "ui"))]
impl GuiBatch<'_> {
    #[inline]
    pub fn is_empty(&self) -> bool {
        true
    }

    #[inline]
    pub fn draw(&self, _: &Context, _: &mut RenderPass<'_>, _: Option<&Recorder>) {}

    #[inline]
    pub fn pick(&self, _: &Context, _: &mut RenderPass<'_>) {}
}

#[cfg(feature = "ui")]
#[derive(Default)]
pub(crate) struct GuiBatch<'a>(pub(super) Vec<super::Flat<'a>>);

#[cfg(feature = "ui")]
impl GuiBatch<'_> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn draw(&self, ctx: &Context, pass: &mut RenderPass<'_>, profile: Option<&Recorder>) {
        if self.is_empty() {
            return;
        }
        pass.set_pipeline(&ctx.pipelines.gui);
        pass.set_bind_group(1, &ctx.screen_size.bind_group, &[]);
        // Clipped batches are already timed as part of their custom draw.
        let batch = profile.map(|p| {
            let name = if ctx.frame.temporal.is_some() {
                "UI controls"
            } else {
                "GUI"
            };
            p.batch(pass, name, self.0.len())
        });
        for flat in &self.0 {
            pass.set_bind_group(0, flat.group, &[]);
            draw_flat(pass, flat);
        }
        if let Some(batch) = batch {
            batch.finish(pass);
        }
    }

    pub fn pick(&self, ctx: &Context, pass: &mut RenderPass<'_>) {
        if self.is_empty() {
            return;
        }
        pass.set_pipeline(&ctx.pipelines.flat_pick);
        pass.set_bind_group(1, &ctx.screen_size.bind_group, &[]);
        for flat in &self.0 {
            let group = crate::resources::pick::load_pick_texture(flat.id, &ctx.device);
            pass.set_bind_group(0, &group, &[]);
            draw_flat(pass, flat);
        }
    }
}

#[cfg(feature = "ui")]
fn draw_flat(pass: &mut RenderPass<'_>, flat: &super::Flat<'_>) {
    let Ok(count) = u32::try_from(flat.amount) else {
        log::error!("Too many indices for GUI object {:?}", flat.id);
        return;
    };
    pass.set_vertex_buffer(0, flat.vertex.slice(..));
    pass.set_index_buffer(flat.index.slice(..), wgpu::IndexFormat::Uint16);
    pass.draw_indexed(0..count, 0, 0..1);
}
