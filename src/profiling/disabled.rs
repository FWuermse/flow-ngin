//! Zero-sized stand-ins for more readable feature toggles.
#[path = "target.rs"]
mod target;
use crate::{
    context::Context,
    flow::GraphicsFlow,
    frame::{FrameStage, FrameTargets, GpuWork, RunConfig},
};
pub use target::Timestamp;
use wgpu::{CommandEncoder, RenderPass, RenderPassTimestampWrites, TextureView};
use winit::event::{DeviceEvent, WindowEvent};

pub(crate) struct Recorder;
pub(crate) struct Batch;
pub(crate) struct Job;
#[derive(Debug, Default, Clone)]
pub struct Worker;

#[inline]
pub fn measure<R>(_: &'static str, work: impl FnOnce() -> R) -> R {
    work()
}
#[inline]
pub fn gpu<T: Timestamp, R>(_: &'static str, target: &mut T, work: impl FnOnce(&mut T) -> R) -> R {
    work(target)
}
#[inline]
pub fn worker() -> Worker {
    Worker
}
impl Worker {
    #[inline]
    pub fn measure<R>(&self, _: &'static str, work: impl FnOnce() -> R) -> R {
        work()
    }
}
#[inline]
pub(crate) fn callback<R>(
    _: &Context,
    _: &'static str,
    _: Option<usize>,
    work: impl FnOnce() -> R,
) -> R {
    work()
}
#[inline]
pub(crate) fn configure_flow(ctx: &mut Context, _: usize, work: impl FnOnce(&mut Context)) {
    work(ctx)
}
#[inline]
pub(crate) fn configure(config: RunConfig) -> RunConfig {
    config
}
#[inline]
pub(crate) fn install<S, E: Send>(_: &mut Vec<Box<dyn GraphicsFlow<S, E>>>) {}
#[inline]
pub(crate) fn window(_: &mut Context, _: &WindowEvent) -> bool {
    false
}
#[inline]
pub(crate) fn device(_: &mut Context, _: &DeviceEvent) -> bool {
    false
}
#[inline]
pub(crate) fn job(_: &Context, _: usize, _: &'static str) -> Job {
    Job
}
impl Job {
    #[inline]
    pub(crate) fn finish(self) {}
}

// Preserve the original bulk extend. No owner IDs in the queue.
type Work<'a> = Vec<GpuWork<'a>>;

#[inline]
pub(crate) fn collect_work<'a, S, E: Send>(
    work: &mut Work<'a>,
    _: &Context,
    _: usize,
    flow: &'a dyn GraphicsFlow<S, E>,
    stage: FrameStage,
) {
    work.extend(flow.on_gpu_work(stage));
}

impl Recorder {
    #[inline]
    pub(crate) fn run_work(
        &self,
        ctx: &Context,
        targets: &FrameTargets<'_>,
        encoder: &mut CommandEncoder,
        work: Work<'_>,
    ) {
        for record in work {
            record(ctx, targets, encoder);
        }
    }

    #[inline]
    pub(crate) fn new<S, E: Send>(_: &mut Context, _: &[Box<dyn GraphicsFlow<S, E>>]) -> Self {
        Self
    }
    #[inline]
    pub(crate) fn track_draws(&self, _: usize, _: usize, _: usize) {}
    #[inline]
    pub(crate) fn opaque(&self, _: usize) -> Option<usize> {
        None
    }
    #[inline]
    pub(crate) fn custom(&self, _: usize) -> Option<usize> {
        None
    }
    #[inline]
    pub(crate) fn begin(&self, _: &mut CommandEncoder) {}
    #[inline]
    pub(crate) fn pass(&self, _: &'static str) -> Option<RenderPassTimestampWrites<'_>> {
        None
    }
    #[inline]
    pub(crate) fn main_pass(&self, _: bool, _: bool) -> Option<RenderPassTimestampWrites<'_>> {
        None
    }
    #[inline]
    pub(crate) fn shadow(&self, _: usize, work: impl FnOnce()) {
        work()
    }
    #[inline]
    pub(crate) fn after_shadows(&self, _: usize, work: impl FnOnce()) {
        work()
    }
    #[inline]
    pub(crate) fn stage<T: Timestamp>(
        &self,
        target: &mut T,
        _: &'static str,
        _: Option<usize>,
        work: impl FnOnce(&mut T),
    ) {
        work(target)
    }
    #[inline]
    pub(crate) fn batch(&self, _: &mut RenderPass<'_>, _: &'static str, _: usize) -> Batch {
        Batch
    }
    #[inline]
    pub(crate) fn finish<S, E: Send>(
        &mut self,
        _: &[Box<dyn GraphicsFlow<S, E>>],
        _: &mut CommandEncoder,
        _: &TextureView,
    ) {
    }
    #[inline]
    pub(crate) fn recorded(&self) {}
    #[inline]
    pub(crate) fn present(self) {}
}
impl Batch {
    #[inline]
    pub(crate) fn finish(self, _: &mut RenderPass<'_>) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_storage_or_extra_execution() {
        assert_eq!(std::mem::size_of::<Recorder>(), 0);
        assert_eq!(std::mem::size_of::<Worker>(), 0);
        // Keep the original callback vector, including its bulk-copy extend.
        let _: Work<'_> = Vec::<GpuWork<'_>>::new();
        let mut calls = 0;
        measure("test", || worker().measure("work", || calls += 1));
        assert_eq!(calls, 1);
    }
}
