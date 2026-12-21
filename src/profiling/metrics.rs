//! Present each measurement once in the hierarchy. In particular a command
//! recorded on the CPU and run on the GPU has two independent durations.
use super::{Capture, Frame, Label, Samples, gpu};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Group {
    Game,
    Driver,
    Graphics,
    Commands,
    ShadowCommands,
    Scene,
    Lighting,
    Interface,
    Nested { id: usize, parent: Label, gpu: bool },
}

impl Group {
    pub fn title(self) -> &'static str {
        match self {
            Self::Game => "Game & engine",
            Self::Driver => "Graphics driver",
            Self::Graphics => "GPU rendering",
            Self::Commands => "Drawing commands",
            Self::ShadowCommands => "Shadow commands",
            Self::Scene => "Main scene",
            Self::Lighting => "Lighting pass",
            Self::Interface => "Interface pass",
            Self::Nested { parent, .. } => parent.description().0,
        }
    }

    pub fn gpu(self) -> bool {
        matches!(
            self,
            Self::Graphics
                | Self::Scene
                | Self::Lighting
                | Self::Interface
                | Self::Nested { gpu: true, .. }
        )
    }

    pub(super) fn includes(self, key: Label) -> bool {
        use Group::*;
        if let Nested { id, .. } = self {
            return key.origin == super::Origin::Nested(id);
        }
        match key.origin {
            super::Origin::Engine => {}
            super::Origin::Application => return self == Graphics,
            super::Origin::Nested(_) => return false,
        }
        let name = key.name;
        let parent = if self.gpu() {
            match name {
                "Frame span" => return false,
                "Opaque" | "Terrain" | "Transparent" | "GUI" | "Custom" | "Custom opaque" => Scene,
                "Custom lit" => Lighting,
                "UI controls" | "Custom UI" => Interface,
                _ => Graphics,
            }
        } else {
            match name {
                "Acquire" | "Submit" | "Present" => Driver,
                "Record (inclusive)" | "Update" | "Device" | "Window" | "Tick" | "Click"
                | "Event" | "Load delivery" | "Configure" | "Blocking wait" | "Apply" => Game,
                "Shadow hook" => ShadowCommands,
                _ => Commands,
            }
        };
        self == parent
    }

    pub fn children(self, capture: &Capture, label: Label) -> Option<Group> {
        let builtin = label.origin == super::Origin::Engine;
        match (self, if builtin { label.name } else { "" }) {
            (Self::Game, "Record (inclusive)") => Some(Self::Commands),
            (Self::Commands, "Shadows") => Some(Self::ShadowCommands),
            (Self::Graphics, "Scene pass") => Some(Self::Scene),
            (Self::Graphics, "Lit pass") => Some(Self::Lighting),
            (Self::Graphics, "UI pass") => Some(Self::Interface),
            _ => capture
                .parents
                .lock()
                .unwrap()
                .get(&label)
                .map(|&id| Self::Nested {
                    id,
                    parent: label,
                    gpu: self.gpu(),
                }),
        }
    }

    fn samples(self, frame: &Frame) -> Option<&Samples> {
        if self.gpu() {
            frame.gpu.as_ref()
        } else {
            Some(&frame.cpu)
        }
    }

    pub fn average(self, frames: &VecDeque<Frame>, selected: Option<u64>) -> Option<f64> {
        let totals = frames
            .iter()
            .filter(|f| selected.is_none_or(|id| id == f.id))
            .filter_map(|f| self.samples(f))
            .filter_map(|samples| {
                if self == Self::Graphics {
                    // A sum of available passes would miss gaps and double count nested draws.
                    samples.get(&gpu::SPAN).copied()
                } else {
                    Some(
                        samples
                            .iter()
                            .filter(|(key, _)| self.includes(**key))
                            .map(|(_, v)| v)
                            .sum::<f64>(),
                    )
                }
            });
        let (sum, n) = totals.fold((0., 0), |(sum, n), x| (sum + x, n + 1));
        (n > 0).then(|| sum / n as f64)
    }

    // Compare sums over the same frames, so infrequent activities have
    // proportional shares even when the displayed cost is per invocation frame.
    fn parent(self) -> Option<Label> {
        Some(match self {
            Self::Game | Self::Driver => return None,
            Self::Graphics => gpu::SPAN,
            Self::Commands => Label::new("Record (inclusive)", None),
            Self::ShadowCommands => Label::new("Shadows", None),
            Self::Scene => Label::new("Scene pass", None),
            Self::Lighting => Label::new("Lit pass", None),
            Self::Interface => Label::new("UI pass", None),
            Self::Nested { parent, .. } => parent,
        })
    }

    pub fn shares(self, frames: &VecDeque<Frame>, selected: Option<u64>) -> HashMap<Label, f64> {
        let mut totals = HashMap::<Label, f64>::new();
        let mut total = 0.;
        for samples in frames
            .iter()
            .filter(|f| selected.is_none_or(|id| id == f.id))
            .filter_map(|f| self.samples(f))
        {
            if let Some(key) = self.parent() {
                let Some(&v) = samples.get(&key) else {
                    continue;
                };
                total += v;
            }
            for (&key, &value) in samples {
                if self.includes(key) {
                    *totals.entry(key).or_default() += value;
                    if self.parent().is_none() {
                        total += value
                    }
                }
            }
        }
        if total <= 0. {
            return HashMap::new();
        }
        for amount in totals.values_mut() {
            *amount /= total
        }
        totals
    }

    pub fn ranked(self, frames: &VecDeque<Frame>, selected: Option<u64>) -> Vec<(Label, f64)> {
        let mut groups = HashMap::<Label, (f64, u32)>::new();
        for f in frames
            .iter()
            .filter(|f| selected.is_none_or(|id| id == f.id))
        {
            let Some(samples) = self.samples(f) else {
                continue;
            };
            for (&key, &ms) in samples {
                if self.includes(key) {
                    let entry = groups.entry(key).or_default();
                    entry.0 += ms;
                    entry.1 += 1;
                }
            }
        }
        let mut rows: Vec<_> = groups
            .into_iter()
            .map(|(key, (sum, n))| (key, sum / f64::from(n)))
            .collect();
        rows.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        rows
    }

    pub fn value(self, frame: &Frame, label: Label) -> Option<f64> {
        self.samples(frame)?.get(&label).copied()
    }
}

pub(super) struct Stats {
    pub mean: f64,
    pub p95: f64,
    pub max: f64,
    pub count: usize,
}

pub(super) fn stats(mut values: Vec<f64>) -> Option<Stats> {
    let count = values.len();
    if count == 0 {
        return None;
    }
    values.sort_unstable_by(f64::total_cmp);
    Some(Stats {
        mean: values.iter().sum::<f64>() / count as f64,
        p95: values[(95 * count).div_ceil(100) - 1],
        max: values[count - 1],
        count,
    })
}

impl Capture {
    // IDs stay internal. Only identical flow types need a visible distinction.
    pub(super) fn owner(&self, id: Option<usize>) -> String {
        let Some(id) = id else { return "Engine".into() };
        let Some(&name) = self.names.get(id) else {
            return "Game".into();
        };
        if self.names.iter().filter(|&&other| other == name).count() > 1 {
            let n = self.names[..=id]
                .iter()
                .filter(|&&other| other == name)
                .count();
            format!("{name} ({n})")
        } else {
            name.into()
        }
    }
}

impl Label {
    pub fn description(self) -> (&'static str, &'static str, &'static str) {
        if self.origin != super::Origin::Engine {
            (
                self.name,
                "Application scope",
                "Named by the application. This timing includes any work listed inside it.",
            )
        } else {
            describe(self.name)
        }
    }
}

/// Display name, code location and a short interpretation for the inspector.
pub(super) fn describe(name: &'static str) -> (&'static str, &'static str, &'static str) {
    match name {
        "Acquire" => (
            "Get next frame",
            "Surface::get_current_texture",
            "Time waiting for a drawable image. Display pacing or earlier frames can delay it.",
        ),
        "Submit" => (
            "Send commands to GPU",
            "Queue::submit",
            "The CPU hands work to the graphics driver. This call can wait for earlier GPU work to finish.",
        ),
        "Present" => (
            "Present frame",
            "Queue::present",
            "The CPU asks the window system to display the finished image. Display pacing can delay this call.",
        ),
        "Record (inclusive)" => (
            "Prepare drawing commands",
            "AppState::render",
            "Includes preparing the scene and recording the commands that the GPU will run.",
        ),
        "Update" => (
            "Frame update",
            "on_update",
            "Game logic and preparation for the next frame, including any waits inside this callback.",
        ),
        "Tick" => (
            "Periodic update",
            "on_tick",
            "Work on the game's slower update timer. It may run only once every few frames.",
        ),
        "Device" => (
            "Device input",
            "on_device_events",
            "Processing raw input from devices such as a mouse or keyboard.",
        ),
        "Window" => (
            "Window events",
            "on_window_events",
            "Handling window changes, input and redraw requests.",
        ),
        "Event" => (
            "Game events",
            "on_custom_events",
            "Handling custom events delivered to this component.",
        ),
        "Click" => (
            "Click response",
            "on_click",
            "Responding to a click on a picked object.",
        ),
        "Configure" => (
            "Engine settings",
            "Out::Configure",
            "Changes to the engine requested by a component.",
        ),
        "Load delivery" => (
            "Integrate loaded assets",
            "on_load",
            "Work on the main thread after a load finishes. A slow callback here can stall a frame.",
        ),
        "Blocking wait" => (
            "Wait for game tasks",
            "Out::FutFn",
            "The main thread waits for this batch of tasks before applying their results.",
        ),
        "Apply" => (
            "Apply task results",
            "Out::FutFn",
            "Changing game state on the main thread after tasks finish.",
        ),
        "Collect" => (
            "Collect objects",
            "on_render",
            "Collecting the objects and custom draws for this scene.",
        ),
        "Build GPU work" => (
            "Plan rendering",
            "on_gpu_work",
            "Building the list of rendering and compute tasks for each frame stage.",
        ),
        "Shadow hook" => (
            "Shadow draws",
            "on_shadow_render",
            "Recording this component's shadow casters. Included in the shadow pass.",
        ),
        "After shadows" => (
            "Process shadow map",
            "after_shadows",
            "Additional commands recorded after drawing shadow casters.",
        ),
        "Shadows" => (
            "Shadow map",
            "ShadowMap::record_pass",
            "Draws the scene from the sun's viewpoint to determine which surfaces receive direct light.",
        ),
        "Before scene" => (
            "Before scene",
            "FrameStage::BeforeScene",
            "Component work before the main scene, such as visibility tests or lighting calculations.",
        ),
        "After opaque" => (
            "After solid geometry",
            "FrameStage::AfterOpaque",
            "Extra work after solid objects have written depth, before transparent objects and the interface.",
        ),
        "After scene" => (
            "After scene",
            "FrameStage::AfterScene",
            "Component work after the scene has been drawn, before the final image is displayed.",
        ),
        "Scene pass" => (
            "Main scene",
            "AppState::render",
            "Main scene passes using a single color target. Includes their draws, clears and attachment costs.",
        ),
        "Lit pass" => (
            "Lighting pass",
            "AppState::render",
            "Draws that write both the visible image and lighting information for later frames.",
        ),
        "UI pass" => (
            "Interface pass",
            "AppState::render",
            "Interface and custom draws after temporal anti-aliasing.",
        ),
        "Opaque" => (
            "Solid models",
            "Render::Default",
            "Solid models batched across components.",
        ),
        "Transparent" => (
            "Transparent models",
            "Render::Transparent",
            "Blending translucent objects over the scene.",
        ),
        "Terrain" => (
            "Terrain",
            "Render::Terrain",
            "Terrain geometry batched across components.",
        ),
        "GUI" | "UI controls" => (
            "Interface controls",
            "Render::GUI",
            "Flat interface elements batched across components.",
        ),
        "Custom" | "Custom UI" => (
            "Custom overlay",
            "Render::Custom",
            "Component draws after the built-in scene and interface draws.",
        ),
        "Custom lit" => (
            "Lit geometry",
            "Render::CustomLit",
            "Custom geometry that also writes lighting data. Multiple draws by this component share one timing.",
        ),
        "Custom opaque" => (
            "Solid geometry",
            "Render::CustomOpaque",
            "Custom geometry drawn before transparency. Multiple draws by this component share one timing.",
        ),
        "Resolve depth" => (
            "Combine depth samples",
            "frame::fullscreen_pass",
            "Makes a readable depth image from multiple samples per pixel.",
        ),
        "TAA" => (
            "Temporal anti-aliasing",
            "Temporal::resolve",
            "Combines this frame with earlier images to smooth edges and reduce flicker.",
        ),
        "Blit" => (
            "Copy final image",
            "frame::fullscreen_pass",
            "Copies the finished scene texture to the display surface.",
        ),
        "Overlay" => (
            "Profiler display",
            "profiling::draw",
            "Drawing the profiler on top of the finished frame.",
        ),
        "Load" => (
            "Load assets",
            "Out::Load / LoadBatch",
            "Elapsed time for a batch of assets, including scheduling, reads and decoding.",
        ),
        "Events" => (
            "Event tasks",
            "Out::FutEvent",
            "Elapsed time until the entire batch of event tasks finishes. Tasks can run concurrently.",
        ),
        "Mutations" => (
            "State changes",
            "Out::FutFn",
            "Elapsed time until the tasks that produce game state changes finish. On native builds the main thread waits.",
        ),
        "Sound" => (
            "Load sound",
            "Out::Audio",
            "Reading and decoding an uncached sound.",
        ),
        _ => (name, "AppState::render", "Work recorded by the renderer."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shares_use_the_parent_and_include_frames_without_the_child() {
        let c = Capture::default();
        let root = Label::new("Shadows", None);
        let child = c.child(root, "Tree meshes");
        let group = Group::Graphics.children(&c, root).unwrap();
        let frames = VecDeque::from([
            Frame {
                id: 1,
                gpu: Some(Samples::from([(gpu::SPAN, 20.), (root, 10.), (child, 6.)])),
                ..Default::default()
            },
            Frame {
                id: 2,
                gpu: Some(Samples::from([(gpu::SPAN, 20.), (root, 5.)])),
                ..Default::default()
            },
        ]);
        assert_eq!(group.shares(&frames, None)[&child], 0.4);
        assert_eq!(group.shares(&frames, Some(1))[&child], 0.6);
        assert_eq!(Group::Graphics.shares(&frames, None)[&root], 0.375);
        assert!(!Group::Graphics.shares(&frames, None).contains_key(&child));
        assert_eq!(group.ranked(&frames, None), [(child, 6.)]);
    }

    #[test]
    fn totals_exclude_children_and_missing_spans_are_unknown() {
        let frames = VecDeque::from([Frame {
            cpu: Samples::from([
                (Label::new("Record (inclusive)", None), 5.),
                (Label::new("Shadows", None), 3.),
                (Label::new("Shadow hook", Some(0)), 2.),
                (Label::new("Update", Some(0)), 1.),
                (Label::new("Submit", None), 7.),
            ]),
            gpu: Some(Samples::from([
                (Label::new("Lit pass", None), 5.),
                (Label::new("Custom lit", Some(0)), 4.),
            ])),
            ..Default::default()
        }]);
        assert_eq!(Group::Game.average(&frames, None), Some(6.));
        assert_eq!(
            Group::Commands.ranked(&frames, None),
            [(Label::new("Shadows", None), 3.)]
        );
        assert_eq!(
            Group::ShadowCommands.ranked(&frames, None),
            [(Label::new("Shadow hook", Some(0)), 2.)]
        );
        assert_eq!(Group::Driver.average(&frames, None), Some(7.));
        assert_eq!(Group::Graphics.average(&frames, None), None);
        assert_eq!(
            Group::Graphics.ranked(&frames, None),
            [(Label::new("Lit pass", None), 5.)]
        );
        assert_eq!(
            Group::Lighting.ranked(&frames, None),
            [(Label::new("Custom lit", Some(0)), 4.)]
        );
        assert_eq!(stats((1..=20).map(f64::from).collect()).unwrap().p95, 19.);
    }
}
