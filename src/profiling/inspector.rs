//! Input belongs to the displayed panel. A click uses the displayed frame ID,
//! even if more frames arrive between painting the graph and handling the click.
use super::{Frame, Jobs, Label, metrics::Group, ms};
use crate::context::{MouseButtonState, MouseState};
use std::collections::VecDeque;
use winit::event::{DeviceEvent, MouseButton, MouseScrollDelta, WindowEvent};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Page {
    Home,
    FrameTime,
    Timeline,
    List(Group),
    Detail(Group, Label),
    Jobs,
    Job(JobRow),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Action {
    Open(Page),
    Back,
    Pause,
    Tiny,
    Frame(u64),
    Step(i32),
    Scroll(i32),
}

#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub(super) struct Rect(pub f32, pub f32, pub f32, pub f32);

impl Rect {
    pub fn contains(self, point: [f32; 2]) -> bool {
        let Self(x, y, w, h) = self;
        (x..x + w).contains(&point[0]) && (y..y + h).contains(&point[1])
    }
}

// Left to right, the slider increases the frequency of GPU timestamps.
pub(super) const INTERVALS: [u8; 9] = [0, 60, 30, 20, 10, 5, 3, 2, 1];

#[derive(Debug, Clone, Copy)]
pub(super) struct Sampling {
    pub step: usize,
    remaining: u8,
}

impl Default for Sampling {
    fn default() -> Self {
        Self {
            step: 4,
            remaining: 0,
        }
    }
}

impl Sampling {
    pub fn interval(self) -> u8 {
        INTERVALS[self.step]
    }

    pub fn restart(self) -> Self {
        Self {
            remaining: 0,
            ..self
        }
    }

    pub fn due(&mut self) -> bool {
        if self.interval() == 0 {
            return false;
        }
        if self.remaining > 0 {
            self.remaining -= 1;
            return false;
        }
        self.remaining = self.interval() - 1;
        true
    }
}

#[derive(Default, Debug)]
pub(crate) struct Pointer {
    pub(super) sampling: Option<Sampling>,
    pub(super) scale: f32,
    pub(super) bounds: Rect,
    pub(super) hits: Vec<(Rect, Action)>,
    pub(super) dirty: bool,
    pub(super) action: Option<Action>,
    position: Option<[f32; 2]>,
    pressed: Option<MouseButton>,
    pub(super) origin: [f32; 2],
    preferred: Option<f32>,
    drag: Option<Drag>,
}

const MARGIN: f32 = 12.;
#[derive(Debug)]
enum Drag {
    Sampling,
    Move([f32; 2]),
    Resize { start: [f32; 2], scale: f32 },
}
pub(super) const GRIP: Rect = Rect(
    super::panel::WIDTH - 25.,
    super::panel::HEIGHT - 25.,
    25.,
    25.,
);
pub(super) const HEADER: Rect = Rect(0., 0., super::panel::WIDTH, 48.);

// Include the thumb at either end of the track in the hit target.
pub(super) const SLIDER: Rect = Rect(125., 478., 164., 34.);
pub(super) const TRACK_LEFT: f32 = SLIDER.0 + 10.;
pub(super) const TRACK_WIDTH: f32 = SLIDER.2 - 20.;

impl Pointer {
    pub(super) fn new(mouse: &MouseState, sampling: Option<Sampling>) -> Self {
        Self {
            sampling,
            origin: [MARGIN; 2],
            position: Some([mouse.coords.x as f32, mouse.coords.y as f32]),
            ..Default::default()
        }
    }

    pub fn fit(&mut self, width: f32, height: f32, dpi: f32) {
        use super::panel::{HEIGHT, WIDTH};
        let max = ((width - 2. * MARGIN) / WIDTH)
            .min((height - 2. * MARGIN) / HEIGHT)
            .max(0.01);
        self.scale = self.preferred.unwrap_or(dpi.clamp(1., 2.)).min(max);
        self.origin[0] = self.origin[0].clamp(0., (width - WIDTH * self.scale).max(0.));
        self.origin[1] = self.origin[1].clamp(0., (height - HEIGHT * self.scale).max(0.));
        self.bounds = Rect(0., 0., WIDTH, HEIGHT);
    }

    fn slide(&mut self, x: f32) {
        let local = (x - self.origin[0]) / self.scale;
        let fraction = ((local - TRACK_LEFT) / TRACK_WIDTH).clamp(0., 1.);
        let step = (fraction * (INTERVALS.len() - 1) as f32).round() as usize;
        if let Some(rate) = &mut self.sampling
            && rate.step != step
        {
            rate.step = step;
            rate.remaining = 0;
            self.dirty = true;
        }
    }

    pub fn gpu_off(&self) -> bool {
        self.sampling.is_some_and(|s| s.interval() == 0)
    }

    fn motion(&mut self, point: [f32; 2]) {
        let old = self.hit();
        self.position = Some(point);
        self.dirty |= old != self.hit() || self.drag.is_some();
        let [x, y] = point;
        match self.drag {
            Some(Drag::Sampling) => self.slide(x),
            Some(Drag::Move([dx, dy])) => self.origin = [x - dx, y - dy],
            Some(Drag::Resize { start, scale }) => {
                let delta = ((x - start[0]) / super::panel::WIDTH
                    + (y - start[1]) / super::panel::HEIGHT)
                    / 2.;
                self.preferred = Some((scale + delta).clamp(0.65, 3.));
            }
            None => {}
        }
    }

    pub(super) fn over(&self, rect: Rect) -> bool {
        self.position.is_some_and(|[x, y]| {
            self.scale > 0.
                && rect.contains([
                    (x - self.origin[0]) / self.scale,
                    (y - self.origin[1]) / self.scale,
                ])
        })
    }

    fn hit(&self) -> Option<Action> {
        self.hits
            .iter()
            .find(|(rect, _)| self.over(*rect))
            .map(|(_, a)| *a)
    }

    pub fn blocks_device(&self, event: &DeviceEvent, mouse: &MouseState) -> bool {
        if !matches!(mouse.pressed, MouseButtonState::None) {
            return false;
        }
        (self.pressed.is_some() || self.over(self.bounds))
            && matches!(
                event,
                DeviceEvent::MouseMotion { .. }
                    | DeviceEvent::MouseWheel { .. }
                    | DeviceEvent::Button { .. }
            )
    }

    fn button(&mut self, button: MouseButton, down: bool) -> bool {
        if !down {
            if self.pressed == Some(button) {
                self.pressed = None;
                self.drag = None;
                return true;
            }
            return false;
        }
        if !self.over(self.bounds) {
            return false;
        }
        self.pressed = Some(button);
        if button == MouseButton::Left {
            if let Some(action) = self.hit() {
                self.action = Some(action);
            } else if let Some([x, y]) = self.position {
                if self.sampling.is_some() && self.over(SLIDER) {
                    self.drag = Some(Drag::Sampling);
                    self.slide(x);
                } else if self.over(GRIP) {
                    self.drag = Some(Drag::Resize {
                        start: [x, y],
                        scale: self.scale,
                    });
                } else if self.over(HEADER) {
                    self.drag = Some(Drag::Move([x - self.origin[0], y - self.origin[1]]));
                }
            }
        }
        true
    }

    pub fn handle(&mut self, event: &WindowEvent, mouse: &mut MouseState) -> bool {
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                self.motion([position.x as f32, position.y as f32]);
                // Let a drag that began in the game continue across the panel.
                if (self.over(self.bounds) && matches!(mouse.pressed, MouseButtonState::None))
                    || self.pressed.is_some()
                {
                    mouse.coords = *position;
                    mouse.prev_coords = *position;
                    return true;
                }
            }
            WindowEvent::CursorLeft { .. } | WindowEvent::Focused(false) => {
                self.position = None;
                self.dirty = true;
                if matches!(event, WindowEvent::Focused(false)) {
                    self.pressed = None;
                    self.drag = None;
                }
            }
            WindowEvent::MouseInput { button, state, .. } => {
                return self.button(*button, state.is_pressed());
            }
            WindowEvent::MouseWheel { delta, .. } if self.over(self.bounds) => {
                let y = match delta {
                    MouseScrollDelta::LineDelta(_, y) => *y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32,
                };
                if y != 0. {
                    self.action = Some(Action::Scroll(if y > 0. { -1 } else { 1 }));
                }
                return true;
            }
            _ => {}
        }
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct JobRow {
    pub label: Label,
    pub elapsed: f64,
    pub running: bool,
}

#[derive(Default, Clone)]
pub(super) struct Work {
    pub active: usize,
    pub rows: Vec<JobRow>,
}

impl From<&Jobs> for Work {
    fn from(jobs: &Jobs) -> Self {
        let running = jobs.running.iter().map(|&(_, label, start)| JobRow {
            label,
            elapsed: ms(start.elapsed()),
            running: true,
        });
        let recent = jobs.recent.iter().rev().map(|&(label, span)| JobRow {
            label,
            elapsed: ms(span.end - span.start),
            running: false,
        });
        Self {
            active: jobs.active,
            rows: running.chain(recent).collect(),
        }
    }
}

struct Frozen {
    frames: VecDeque<Frame>,
    jobs: Work,
    index: usize,
}

#[derive(Default)]
pub(super) struct Inspector {
    stack: Vec<(Page, usize)>,
    frozen: Option<Frozen>,
    pub show_tiny: bool,
}

impl Inspector {
    pub fn page(&self) -> (Page, usize) {
        self.stack.last().copied().unwrap_or((Page::Home, 0))
    }

    pub fn clamp_scroll(&mut self, max: usize) -> usize {
        if let Some((_, offset)) = self.stack.last_mut() {
            *offset = (*offset).min(max);
            *offset
        } else {
            0
        }
    }

    pub fn selected(&self) -> Option<u64> {
        let paused = self.frozen.as_ref()?;
        Some(paused.frames[paused.index].id)
    }

    pub fn data<'a>(
        &'a self,
        live: &'a VecDeque<Frame>,
        jobs: &'a Work,
    ) -> (&'a VecDeque<Frame>, &'a Work) {
        match &self.frozen {
            Some(f) => (&f.frames, &f.jobs),
            None => (live, jobs),
        }
    }

    pub fn update(&mut self, live: &VecDeque<Frame>, jobs: &Work, action: Option<Action>) {
        if let Some(frozen) = &mut self.frozen {
            // Complete pending readbacks without moving the selected frame.
            if let Some(first) = live.front() {
                for f in frozen
                    .frames
                    .iter_mut()
                    .rev()
                    .take_while(|f| f.id >= first.id)
                {
                    if f.gpu.is_none()
                        && let Some(frame) = live.get((f.id - first.id) as usize)
                        && frame.id == f.id
                    {
                        f.gpu.clone_from(&frame.gpu);
                        f.gpu_ranges.clone_from(&frame.gpu_ranges);
                        f.completed = frame.completed;
                    }
                }
            }
        }
        match action {
            Some(Action::Open(page)) => self.stack.push((page, 0)),
            Some(Action::Back) => {
                self.stack.pop();
            }
            Some(Action::Tiny) => {
                self.show_tiny = !self.show_tiny;
                if let Some((_, offset)) = self.stack.last_mut() {
                    *offset = 0;
                }
            }
            Some(Action::Scroll(by)) => {
                if let Some((_, offset)) = self.stack.last_mut() {
                    *offset = offset.saturating_add_signed(by as isize);
                }
            }
            Some(Action::Pause) if self.frozen.is_some() => self.frozen = None,
            Some(Action::Pause | Action::Frame(_)) if !live.is_empty() => {
                let f = self.frozen.get_or_insert_with(|| Frozen {
                    index: live
                        .iter()
                        .rposition(|f| f.gpu.is_some())
                        .unwrap_or(live.len() - 1),
                    frames: live.clone(),
                    jobs: jobs.clone(),
                });
                if let Some(Action::Frame(id)) = action
                    && let Some(index) = f.frames.iter().position(|f| f.id == id)
                {
                    f.index = index;
                }
            }
            Some(Action::Step(by)) => {
                if let Some(f) = &mut self.frozen {
                    f.index = f
                        .index
                        .saturating_add_signed(by as isize)
                        .min(f.frames.len() - 1);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sampling_starts_immediately_and_repeats_at_the_selected_interval() {
        let mut rate = Sampling::default();
        assert_eq!(rate.interval(), 10);
        let samples: Vec<_> = (0..22).filter(|_| rate.due()).collect();
        assert_eq!(samples, [0, 10, 20]);
        assert!(rate.restart().due());
    }

    #[test]
    fn slider_tracks_drag_outside_a_scaled_panel_and_stops_at_release() {
        let mut p = Pointer {
            origin: [160., 48.],
            sampling: Some(Sampling::default()),
            ..Default::default()
        };
        p.fit(1200., 960., 1.5);
        let y = p.origin[1] + p.scale * (SLIDER.1 + 12.);
        let middle = p.origin[0] + p.scale * (TRACK_LEFT + TRACK_WIDTH / 2.);
        p.motion([middle, y]);
        assert!(p.button(MouseButton::Left, true));
        assert_eq!(p.sampling.unwrap().interval(), 10);
        p.motion([0., y]);
        assert!(p.gpu_off());
        assert!(!p.sampling.as_mut().unwrap().due());
        p.motion([1100., y]);
        assert_eq!(p.sampling.unwrap().interval(), 1);
        assert!(p.sampling.as_mut().unwrap().due());
        assert!(p.sampling.as_mut().unwrap().due());
        assert!(p.button(MouseButton::Left, false));
        p.motion([middle, y]);
        assert_eq!(p.sampling.unwrap().interval(), 1);
        assert!(p.button(MouseButton::Left, true));
        assert_eq!(p.sampling.unwrap().interval(), 10);
        assert!(p.dirty);
        assert!(p.action.is_none());
    }

    #[test]
    fn drag_resize_and_window_shrink_keep_hits_inside_the_panel() {
        let mut p = Pointer {
            origin: [12.; 2],
            ..Default::default()
        };
        p.fit(1200., 900., 1.);
        p.motion([122., 34.]);
        assert!(p.button(MouseButton::Left, true));
        p.motion([322., 84.]);
        assert!(p.button(MouseButton::Left, false));
        assert_eq!(p.origin, [212., 62.]);
        let grip_y = p.origin[1] + GRIP.1 + 12.;
        p.motion([642., grip_y]);
        assert!(p.button(MouseButton::Left, true));
        p.motion([752., grip_y + super::super::panel::HEIGHT / 4.]);
        p.button(MouseButton::Left, false);
        p.fit(1200., 900., 1.);
        assert_eq!(p.scale, 1.25);
        p.motion([262., 112.]);
        assert!(p.over(Rect(35., 35., 10., 10.)));
        p.fit(360., 280., 1.);
        assert!(p.origin[0] + p.scale * p.bounds.2 <= 360.);
        assert!(p.origin[1] + p.scale * p.bounds.3 <= 280.);
    }

    #[test]
    fn captured_click_keeps_its_target_and_does_not_swallow_game_releases() {
        let mut p = Pointer {
            scale: 0.5,
            bounds: Rect(0., 0., 400., 500.),
            origin: [MARGIN; 2],
            position: Some([32., 32.]),
            ..Default::default()
        };
        p.hits.push((Rect(10., 10., 60., 60.), Action::Frame(12)));
        assert!(!p.button(MouseButton::Left, false));
        assert!(p.button(MouseButton::Left, true));
        assert_eq!(p.action, Some(Action::Frame(12)));
        p.position = Some([500., 500.]);
        assert!(p.button(MouseButton::Left, false));
        assert!(!p.button(MouseButton::Left, true));
    }
    #[test]
    fn late_gpu_sample_and_history_eviction_keep_selection() {
        let mut frames = VecDeque::from([
            Frame {
                id: 5,
                ..Default::default()
            },
            Frame {
                id: 6,
                ..Default::default()
            },
        ]);
        let mut view = Inspector::default();
        view.update(&frames, &Work::default(), Some(Action::Frame(5)));
        frames[0].gpu = Some(Default::default());
        view.update(&frames, &Work::default(), None);
        frames.pop_front();
        assert_eq!(view.selected(), Some(5));
        assert!(view.frozen.as_ref().unwrap().frames[0].gpu.is_some());
        view.update(&frames, &Work::default(), Some(Action::Step(1)));
        assert_eq!(view.selected(), Some(6));
        view.update(&frames, &Work::default(), Some(Action::Pause));
        assert_eq!(view.selected(), None);
    }
}
