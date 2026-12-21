//! Enable the `profiling` feature and press F3 to start a fresh capture.
//! The engine installs [PerformanceFlow] after the game's flows automatically.
mod gpu;
mod hud;
mod inspector;
mod metrics;
mod panel;
mod target;
mod timeline;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};

use instant::{Duration, Instant};
use winit::{
    event::WindowEvent,
    keyboard::{KeyCode, PhysicalKey},
};

use crate::{
    context::Context,
    flow::{GraphicsFlow, Out},
};

pub(crate) fn short_name(name: &'static str) -> &'static str {
    let base = name.split('<').next().unwrap_or(name);
    base.rsplit("::").next().unwrap_or(base)
}

mod hooks;
pub(crate) use hooks::{
    Recorder, callback, collect_work, configure, configure_flow, device, install, job, window,
};
pub use hooks::{Worker, gpu, measure, worker};
pub use target::Timestamp;
pub(crate) type Profile = Option<Arc<Capture>>;

// Names are static. A capture interns each distinct parent once so repeated
// scopes with the same name in different branches remain independent.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
enum Origin {
    Engine,
    Application,
    Nested(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
struct Label {
    name: &'static str,
    owner: Option<usize>,
    origin: Origin,
}

impl Label {
    fn application(name: &'static str, owner: Option<usize>) -> Self {
        Self {
            name,
            owner,
            origin: Origin::Application,
        }
    }

    const fn new(name: &'static str, owner: Option<usize>) -> Self {
        Self {
            name,
            owner,
            origin: Origin::Engine,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Span {
    start: Instant,
    end: Instant,
}

type Samples = HashMap<Label, f64>;
const WINDOW: usize = 240;

#[derive(Debug, Default, Clone)]
struct Frame {
    id: u64,
    interval: Option<f64>,
    cpu: Samples,
    gpu: Option<Samples>,
    // CPU, driver and jobs share the monotonic host clock.
    bounds: Option<Span>,
    activity: Vec<(Label, Span)>,
    jobs: Vec<Span>,
    completed: Option<Instant>,
    gpu_ranges: Vec<(Label, f64, f64)>,
}

#[derive(Default, Debug)]
struct History {
    last: Option<Instant>,
    pending: Samples,
    activity: Vec<(Label, Span)>,
    frames: VecDeque<Frame>,
}

impl History {
    fn present(&mut self, id: u64, now: Instant) {
        if self.frames.len() == WINDOW {
            self.frames.pop_front();
        }
        self.frames.push_back(Frame {
            id,
            bounds: self.last.map(|start| Span { start, end: now }),
            activity: std::mem::take(&mut self.activity),
            interval: self.last.replace(now).map(|t| ms(now - t)),
            cpu: std::mem::take(&mut self.pending),
            ..Default::default()
        });
    }

    fn attach(
        &mut self,
        id: u64,
        samples: Samples,
        ranges: Vec<(Label, f64, f64)>,
        completed: Instant,
    ) {
        if let Some(frame) = self.frames.iter_mut().rev().find(|f| f.id == id) {
            frame.gpu = Some(samples);
            frame.gpu_ranges = ranges;
            frame.completed = Some(completed);
        }
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.
}

#[derive(Debug, Default)]
struct Jobs {
    active: usize,
    next_id: u64,
    running: VecDeque<(u64, Label, Instant)>,
    recent: VecDeque<(Label, Span)>,
    completed: Vec<Span>,
}

/// Lifetime of a batch, including scheduling and suspension. A dropped capture
/// disconnects outstanding workers from subsequent sessions.
pub(crate) struct Job(Option<ActiveJob>);
impl Job {
    pub(crate) fn finish(self) {
        drop(self.0);
    }
}

struct ActiveJob {
    jobs: Weak<Mutex<Jobs>>,
    id: u64,
    start: Instant,
    label: Label,
}

impl Drop for ActiveJob {
    fn drop(&mut self) {
        if let Some(jobs) = self.jobs.upgrade() {
            let span = Span {
                start: self.start,
                end: Instant::now(),
            };
            let mut jobs = jobs.lock().unwrap();
            jobs.active -= 1;
            jobs.running.retain(|(id, ..)| *id != self.id);
            if jobs.recent.len() == 32 {
                jobs.recent.pop_front();
            }
            jobs.recent.push_back((self.label, span));
            if jobs.completed.len() < 1024 {
                jobs.completed.push(span);
            }
        }
    }
}

impl Jobs {
    fn start(jobs: &Arc<Mutex<Jobs>>, label: Label) -> Job {
        let weak = Arc::downgrade(jobs);
        let mut jobs = jobs.lock().unwrap();
        let id = jobs.next_id;
        jobs.next_id += 1;
        jobs.active += 1;
        let start = Instant::now();
        jobs.running.push_back((id, label, start));
        Job(Some(ActiveJob {
            jobs: weak,
            id,
            start,
            label,
        }))
    }
}

#[derive(Debug, Default)]
pub(crate) struct Capture {
    history: Mutex<History>,
    pub(crate) pointer: Mutex<inspector::Pointer>,
    jobs: Arc<Mutex<Jobs>>,
    gpu: Option<Arc<gpu::Timers>>,
    parents: Mutex<HashMap<Label, usize>>,
    names: Vec<&'static str>,
}

impl Capture {
    fn new(ctx: &Context, sampling: inspector::Sampling) -> Self {
        let gpu = gpu::Timers::new(&ctx.device).map(Arc::new);
        let pointer =
            inspector::Pointer::new(&ctx.mouse, gpu.is_some().then_some(sampling.restart()));
        Self {
            gpu,
            pointer: Mutex::new(pointer),
            ..Default::default()
        }
    }

    fn child(&self, parent: Label, name: &'static str) -> Label {
        let mut ids = self.parents.lock().unwrap();
        let next = ids.len();
        Label {
            name,
            owner: parent.owner,
            origin: Origin::Nested(*ids.entry(parent).or_insert(next)),
        }
    }

    fn cpu(&self, label: Label, start: Instant) {
        let end = Instant::now();
        let duration = ms(end - start);
        let mut history = self.history.lock().unwrap();
        if metrics::Group::Game.includes(label) || metrics::Group::Driver.includes(label) {
            history.activity.push((label, Span { start, end }));
        }
        *history.pending.entry(label).or_default() += duration;
    }

    fn job(&self, owner: usize, name: &'static str) -> Job {
        Jobs::start(&self.jobs, Label::new(name, Some(owner)))
    }

    fn prepare<S, E: Send>(&mut self, flows: &[Box<dyn GraphicsFlow<S, E>>]) {
        if self.names.is_empty() {
            self.names = flows.iter().map(|flow| flow.profile_name()).collect();
        }
    }

    fn begin(&self, ctx: &Context) -> Option<gpu::Recording> {
        let gpu = self.gpu.as_ref()?;
        gpu.collect(
            ctx.queue.get_timestamp_period(),
            |id, samples, ranges, completed| {
                self.history
                    .lock()
                    .unwrap()
                    .attach(id, samples, ranges, completed);
            },
        );
        // Drain pending readbacks above even when this frame won't issue queries.
        if !self.pointer.lock().unwrap().sampling.as_mut()?.due() {
            return None;
        }
        gpu.begin(ctx.frame.frame_index)
    }

    pub fn present(&self, id: u64) {
        let mut history = self.history.lock().unwrap();
        let mut jobs = self.jobs.lock().unwrap();
        let now = Instant::now();
        history.present(id, now);
        let frame = history.frames.back_mut().unwrap();
        frame.jobs = std::mem::take(&mut jobs.completed);
        frame.jobs.extend(
            jobs.running
                .iter()
                .map(|&(_, _, start)| Span { start, end: now }),
        );
    }
}

/// F3 switches both the display and measurement on or off. The HUD is drawn on
/// the final target, after temporal history, postprocessing and picking.
#[derive(Default)]
pub struct PerformanceFlow {
    hud: Option<Box<hud::Hud>>,
    sampling: inspector::Sampling,
}

impl<S, E: Send> GraphicsFlow<S, E> for PerformanceFlow {
    fn on_window_events(&mut self, ctx: &Context, _: &mut S, event: &WindowEvent) -> Out<S, E> {
        if let WindowEvent::KeyboardInput {
            event,
            is_synthetic: false,
            ..
        } = event
            && event.physical_key == PhysicalKey::Code(KeyCode::F3)
            && event.state.is_pressed()
            && !event.repeat
        {
            self.hud = ctx.profile.is_none().then(|| Box::new(hud::Hud::new(ctx)));
            if let Some(capture) = &ctx.profile {
                self.sampling = capture.pointer.lock().unwrap().sampling.unwrap_or_default();
            }
            let sampling = self.sampling;
            return Out::Configure(Box::new(move |ctx| {
                ctx.profile = ctx
                    .profile
                    .is_none()
                    .then(|| Arc::new(Capture::new(ctx, sampling)));
            }));
        }
        Out::Empty
    }

    fn on_update(&mut self, ctx: &Context, _: &mut S, _: Duration) -> Out<S, E> {
        if let (Some(hud), Some(capture)) = (&mut self.hud, &ctx.profile) {
            hud.update(ctx, capture);
        }
        Out::Empty
    }

    fn on_overlay(&self, pass: &mut wgpu::RenderPass<'_>) {
        if let Some(hud) = &self.hud {
            hud.draw(pass);
        }
    }
}

pub(crate) fn draw<S, E: Send>(
    flows: &[Box<dyn GraphicsFlow<S, E>>],
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("Performance overlay"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            depth_slice: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            },
        })],
        ..Default::default()
    });
    for flow in flows {
        flow.on_overlay(&mut pass);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overlapping_jobs_are_independent_and_do_not_leak_into_the_next_capture() {
        let session = Capture::default();
        let first = session.job(0, "Load");
        let second = session.job(1, "Events");
        assert_eq!(session.jobs.lock().unwrap().active, 2);
        drop(second);
        {
            let jobs = session.jobs.lock().unwrap();
            assert_eq!(jobs.active, 1);
            assert_eq!(jobs.running[0].1, Label::new("Load", Some(0)));
            assert_eq!(jobs.recent[0].0, Label::new("Events", Some(1)));
        }
        drop(session);
        assert!(first.0.as_ref().unwrap().jobs.upgrade().is_none());
        drop(first);
    }

    #[test]
    fn only_presented_frames_advance_history_and_late_results_keep_their_ids() {
        let mut history = History::default();
        let now = Instant::now();
        history.present(4, now);
        history.pending.insert(Label::new("Update", Some(0)), 4.0);
        history.present(7, now + Duration::from_millis(32));
        history.attach(7, Samples::new(), vec![], now);
        history.attach(4, Samples::from([(gpu::SPAN, 2.)]), vec![], now);
        assert_eq!(history.frames[0].interval, None);
        assert_eq!(history.frames[0].gpu.as_ref().unwrap()[&gpu::SPAN], 2.);
        assert_eq!(history.frames[1].interval, Some(32.));
        assert_eq!(history.frames[1].cpu[&Label::new("Update", Some(0))], 4.);
        for id in 8..500 {
            history.present(id, now + Duration::from_secs(id));
        }
        history.attach(4, Samples::new(), vec![], now);
        assert_eq!(history.frames.len(), WINDOW);
        assert!(history.frames.iter().all(|f| f.gpu.is_none()));
    }
}
