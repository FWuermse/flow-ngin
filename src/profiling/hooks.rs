//! Engine adapters and application scopes. All instrumentation below runs
//! inside the current callback, including when a flow delegates to child flows.
use super::{Capture, Job, Jobs, Label, PerformanceFlow, Profile, Timestamp, draw, gpu as queries};
use crate::{
    context::Context,
    flow::GraphicsFlow,
    frame::{FrameStage, FrameTargets, GpuWork, RunConfig},
};
use instant::Instant;
use scoped_tls::scoped_thread_local;
use std::{
    cell::{Cell, RefCell},
    sync::{Arc, Mutex, Weak},
};
use wgpu::{CommandEncoder, RenderPass, RenderPassTimestampWrites, TextureView};
use winit::event::{DeviceEvent, WindowEvent};

scoped_thread_local!(static CURRENT: Capture);
scoped_thread_local!(static CPU: Label);
scoped_thread_local!(static RECORDING: queries::Recording);
scoped_thread_local!(static GPU: Label);

/// Time a synchronous block on the main thread. Nest calls to subdivide work.
/// Outside an active flow callback this simply returns the result of the block.
#[inline]
pub fn measure<R>(name: &'static str, work: impl FnOnce() -> R) -> R {
    if !CPU.is_set() {
        return work();
    }
    CURRENT.with(|capture| {
        let label = CPU.with(|parent| capture.child(*parent, name));
        timed(capture, label, work)
    })
}

/// Time commands on the current frame's encoder, render pass or compute pass.
/// Always use the target supplied by the engine (or a pass on that encoder).
#[inline]
pub fn gpu<T: Timestamp, R>(
    name: &'static str,
    target: &mut T,
    work: impl FnOnce(&mut T) -> R,
) -> R {
    if !GPU.is_set() {
        return work(target);
    }
    let key = CURRENT.with(|capture| {
        GPU.with(|parent| {
            let owner = CPU.with(|s| s.owner);
            if *parent == queries::SPAN {
                return Label::application(name, owner);
            }
            let mut key = capture.child(*parent, name);
            // A shared shadow pass can contain scopes from several components.
            key.owner = key.owner.or(owner);
            key
        })
    });
    RECORDING.with(|rec| record(rec, key, target, work))
}

fn record<T: Timestamp, R>(
    rec: &queries::Recording,
    key: Label,
    target: &mut T,
    work: impl FnOnce(&mut T) -> R,
) -> R {
    let Some(end) = rec.start(target, key) else {
        return work(target);
    };
    let result = GPU.set(&key, || work(target));
    rec.end(target, end);
    result
}

/// Pass a handle with a task. It cannot retain the capture or attach results
/// to a later F3 session.
#[derive(Clone, Debug, Default)]
pub struct Worker {
    jobs: Weak<Mutex<Jobs>>,
    owner: Option<usize>,
}

/// Capture the calling component for a task sent to another thread.
#[inline]
pub fn worker() -> Worker {
    if !CPU.is_set() {
        return Worker::default();
    }
    Worker {
        jobs: CURRENT.with(|c| Arc::downgrade(&c.jobs)),
        owner: CPU.with(|s| s.owner),
    }
}
impl Worker {
    /// Measure only the work inside this closure, excluding queue delay.
    #[inline]
    pub fn measure<R>(&self, name: &'static str, work: impl FnOnce() -> R) -> R {
        let _task = self
            .jobs
            .upgrade()
            .map(|j| Jobs::start(&j, Label::application(name, self.owner)));
        work()
    }
}

fn timed<R>(capture: &Capture, label: Label, work: impl FnOnce() -> R) -> R {
    let start = Instant::now();
    let result = CPU.set(&label, work);
    capture.cpu(label, start);
    result
}
#[inline]
pub(crate) fn callback<R>(
    ctx: &Context,
    name: &'static str,
    owner: Option<usize>,
    work: impl FnOnce() -> R,
) -> R {
    let Some(c) = &ctx.profile else { return work() };
    CURRENT.set(c, || timed(c, Label::new(name, owner), work))
}
pub(crate) fn configure_flow(ctx: &mut Context, id: usize, work: impl FnOnce(&mut Context)) {
    let Some(c) = ctx.profile.clone() else {
        return work(ctx);
    };
    CURRENT.set(&c, || {
        timed(&c, Label::new("Configure", Some(id)), || work(ctx))
    })
}
pub(crate) fn configure(mut config: RunConfig) -> RunConfig {
    config.optional_features |= queries::FEATURES;
    config
}
pub(crate) fn install<S, E: Send>(flows: &mut Vec<Box<dyn GraphicsFlow<S, E>>>) {
    flows.push(Box::new(PerformanceFlow::default()));
}
pub(crate) fn device(ctx: &mut Context, event: &DeviceEvent) -> bool {
    ctx.profile
        .as_ref()
        .is_some_and(|c| c.pointer.lock().unwrap().blocks_device(event, &ctx.mouse))
}
pub(crate) fn window(ctx: &mut Context, event: &WindowEvent) -> bool {
    ctx.profile
        .as_ref()
        .is_some_and(|c| c.pointer.lock().unwrap().handle(event, &mut ctx.mouse))
}
pub(crate) fn job(ctx: &Context, id: usize, name: &'static str) -> Job {
    ctx.profile.as_ref().map_or(Job(None), |c| c.job(id, name))
}

pub(crate) struct Recorder {
    capture: Profile,
    start: Option<Instant>,
    id: u64,
    gpu: Option<queries::Recording>,
    span: Cell<Option<u32>>,
    opaque: RefCell<Vec<usize>>,
    custom: RefCell<Vec<usize>>,
}

pub(crate) type Work<'a> = Vec<(usize, GpuWork<'a>)>;

pub(crate) fn collect_work<'a, S, E: Send>(
    work: &mut Work<'a>,
    ctx: &Context,
    id: usize,
    flow: &'a dyn GraphicsFlow<S, E>,
    stage: FrameStage,
) {
    let items = callback(ctx, "Build GPU work", Some(id), || flow.on_gpu_work(stage));
    work.extend(items.into_iter().map(|record| (id, record)));
}

impl Recorder {
    pub fn run_work(
        &self,
        ctx: &Context,
        targets: &FrameTargets<'_>,
        encoder: &mut CommandEncoder,
        work: Work<'_>,
    ) {
        let name = match targets.stage {
            FrameStage::BeforeScene => "Before scene",
            FrameStage::AfterOpaque => "After opaque",
            FrameStage::AfterScene => "After scene",
        };
        for (id, record) in work {
            self.stage(encoder, name, Some(id), |encoder| {
                record(ctx, targets, encoder)
            });
        }
    }

    pub fn new<S, E: Send>(ctx: &mut Context, flows: &[Box<dyn GraphicsFlow<S, E>>]) -> Self {
        if let Some(c) = ctx.profile.as_mut().and_then(Arc::get_mut) {
            c.prepare(flows)
        }
        Self {
            capture: ctx.profile.clone(),
            start: ctx.profile.as_ref().map(|_| Instant::now()),
            id: ctx.frame.frame_index,
            gpu: ctx.profile.as_ref().and_then(|c| c.begin(ctx)),
            span: Cell::new(None),
            opaque: Default::default(),
            custom: Default::default(),
        }
    }

    // Batch collection is shared with the engine. Store ownership only while active.
    pub fn track_draws(&self, n: usize, m: usize, id: usize) {
        if self.capture.is_some() {
            self.opaque.borrow_mut().resize(n, id);
            self.custom.borrow_mut().resize(m, id);
        }
    }
    pub fn opaque(&self, n: usize) -> Option<usize> {
        self.opaque.borrow().get(n).copied()
    }
    pub fn custom(&self, n: usize) -> Option<usize> {
        self.custom.borrow().get(n).copied()
    }
    pub fn begin(&self, encoder: &mut CommandEncoder) {
        self.span.set(
            self.gpu
                .as_ref()
                .and_then(|g| g.start(encoder, queries::SPAN)),
        );
    }
    pub fn pass(&self, name: &'static str) -> Option<RenderPassTimestampWrites<'_>> {
        self.gpu.as_ref()?.pass(name)
    }
    pub fn main_pass(&self, ui: bool, lit: bool) -> Option<RenderPassTimestampWrites<'_>> {
        self.pass(if ui {
            "UI pass"
        } else if lit {
            "Lit pass"
        } else {
            "Scene pass"
        })
    }
    #[inline]
    pub fn stage<T: Timestamp>(
        &self,
        target: &mut T,
        name: &'static str,
        owner: Option<usize>,
        work: impl FnOnce(&mut T),
    ) {
        let Some(c) = &self.capture else {
            return work(target);
        };
        let key = Label::new(name, owner);
        CURRENT.set(c, || {
            timed(c, key, || {
                if let Some(rec) = &self.gpu {
                    RECORDING.set(rec, || record(rec, key, target, work))
                } else {
                    work(target)
                }
            })
        });
    }
    pub fn shadow(&self, id: usize, work: impl FnOnce()) {
        self.hook(id, "Shadow hook", Label::new("Shadows", None), work)
    }
    pub fn after_shadows(&self, id: usize, work: impl FnOnce()) {
        self.hook(id, "After shadows", queries::SPAN, work)
    }
    fn hook(&self, id: usize, name: &'static str, parent: Label, work: impl FnOnce()) {
        let Some(c) = &self.capture else {
            return work();
        };
        CURRENT.set(c, || {
            timed(c, Label::new(name, Some(id)), || {
                if let Some(rec) = &self.gpu {
                    RECORDING.set(rec, || GPU.set(&parent, work))
                } else {
                    work()
                }
            })
        });
    }
    pub fn batch(&self, pass: &mut RenderPass<'_>, name: &'static str, count: usize) -> Batch<'_> {
        let label = Label::new(name, None);
        let sample = self.capture.as_ref().filter(|_| count > 0).map(|capture| {
            let end = self
                .gpu
                .as_ref()
                .and_then(|g| g.start(pass, label).map(|i| (g, i)));
            BatchSample {
                capture,
                start: Instant::now(),
                end,
            }
        });
        Batch { label, sample }
    }
    pub fn finish<S, E: Send>(
        &mut self,
        flows: &[Box<dyn GraphicsFlow<S, E>>],
        encoder: &mut CommandEncoder,
        view: &TextureView,
    ) {
        if self.capture.is_none() {
            return;
        }
        self.stage(encoder, "Overlay", None, |encoder| {
            draw(flows, encoder, view)
        });
        if let Some(rec) = self.gpu.take() {
            rec.resolve(encoder, self.span.get())
        }
    }
    pub fn recorded(&self) {
        if let (Some(c), Some(start)) = (&self.capture, self.start) {
            c.cpu(Label::new("Record (inclusive)", None), start);
        }
    }
    pub fn present(self) {
        if let Some(c) = self.capture {
            c.present(self.id)
        }
    }
}

pub(crate) struct Batch<'a> {
    label: Label,
    sample: Option<BatchSample<'a>>,
}
struct BatchSample<'a> {
    capture: &'a Capture,
    start: Instant,
    end: Option<(&'a queries::Recording, u32)>,
}
impl Batch<'_> {
    pub fn finish(self, pass: &mut RenderPass<'_>) {
        if let Some(sample) = self.sample {
            sample.capture.cpu(self.label, sample.start);
            if let Some((rec, i)) = sample.end {
                rec.end(pass, i)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiling::metrics::Group;
    #[test]
    fn nested_scopes_keep_their_parent_and_component() {
        let c = Capture::default();
        let root = Label::new("Update", Some(2));
        let result = CURRENT.set(&c, || {
            timed(&c, root, || {
                measure("Left", || measure("Build", || 2))
                    + measure("Right", || measure("Build", || 3))
            })
        });
        assert_eq!(result, 5);
        let history = c.history.lock().unwrap();
        assert_eq!(history.pending.len(), 5);
        let left = c.child(root, "Left");
        let right = c.child(root, "Right");
        let group = Group::Game
            .children(&c, root)
            .unwrap()
            .children(&c, left)
            .unwrap();
        assert!(group.includes(c.child(left, "Build")));
        assert!(!group.includes(c.child(right, "Build")));
        assert_eq!(c.child(left, "Build").owner, Some(2));
        assert_eq!(
            history
                .pending
                .keys()
                .filter(|&&key| Group::Game.includes(key))
                .count(),
            1
        );
    }

    #[test]
    fn returning_empty_does_not_discard_real_work() {
        let c = Capture::default();
        let key = Label::new("Update", Some(1));
        let out = CURRENT.set(&c, || {
            timed(&c, key, || {
                measure("Simulate", || crate::flow::Out::<(), ()>::Empty)
            })
        });
        assert!(matches!(out, crate::flow::Out::Empty));
        let history = c.history.lock().unwrap();
        assert!(history.pending.contains_key(&key));
        assert_eq!(history.pending.len(), 2);
    }

    #[test]
    fn outside_callbacks_work_executes_once_and_does_not_connect_to_a_capture() {
        let mut calls = 0;
        measure("inactive", || worker().measure("inactive", || calls += 1));
        assert_eq!(calls, 1);
        assert!(worker().jobs.upgrade().is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_worker_can_cross_threads_but_cannot_resurrect_a_session() {
        let c = Capture::default();
        let handle = CURRENT.set(&c, || timed(&c, Label::new("Update", Some(3)), worker));
        let other = handle.clone();
        let n = std::thread::spawn(move || other.measure("Tile", || 42))
            .join()
            .unwrap();
        assert_eq!(n, 42);
        assert_eq!(
            c.jobs.lock().unwrap().recent[0].0,
            Label::application("Tile", Some(3))
        );
        drop(c);
        assert!(handle.jobs.upgrade().is_none());
        assert_eq!(handle.measure("stale", || 7), 7);
    }
}
