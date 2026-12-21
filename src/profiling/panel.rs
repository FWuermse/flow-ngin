//! Screen layout in logical pixels. A control's painted bounds also define
//! its hit target, including after resizing or changing the display scale.
use super::{
    Capture, Frame, Label,
    hud::Drawing,
    inspector::{
        Action, INTERVALS, Inspector, Page, Pointer, Rect, SLIDER, TRACK_LEFT, TRACK_WIDTH, Work,
    },
    metrics::{Group, describe, stats},
};
use glyphon::Color;
use std::collections::VecDeque;

pub(super) const WIDTH: f32 = 440.;
pub(super) const HEIGHT: f32 = 518.;
pub(super) const TEXT: Color = Color::rgb(242, 246, 251);
pub(super) const MUTED: Color = Color::rgb(168, 185, 203);
pub(super) const BLUE: Color = Color::rgb(111, 201, 255);
pub(super) const GREEN: Color = Color::rgb(90, 225, 182);
pub(super) const GOLD: Color = Color::rgb(255, 191, 107);
pub(super) const PURPLE: Color = Color::rgb(193, 165, 255);
const TILE: Color = Color::rgb(31, 43, 59);
const HOVER: Color = Color::rgb(47, 67, 89);
pub(super) const RULE: Color = Color::rgb(56, 73, 93);
const SHOW: usize = 6;

pub(super) fn duration(ms: f64) -> String {
    if ms >= 1000. {
        format!("{:.2} s", ms / 1000.)
    } else if ms > 0. && ms < 0.01 {
        "<0.01 ms".into()
    } else {
        format!("{ms:.2} ms")
    }
}

fn button(d: &mut Drawing, p: &mut Pointer, r: Rect, label: &str, action: Action) {
    d.rect(r, 6, if p.over(r) { HOVER } else { TILE });
    d.line(Rect(r.0 + 10., r.1 + 5., r.2 - 12., 20.), label, 14., TEXT);
    p.hits.push((r, action));
}

fn title(page: Page) -> &'static str {
    match page {
        Page::Home => "Frame profiler",
        Page::FrameTime => "Frame timing",
        Page::Timeline => "Activity timeline",
        Page::List(g) => g.title(),
        Page::Detail(g, _) if g.gpu() => "GPU timing",
        Page::Detail(..) => "CPU timing",
        Page::Jobs => "Background jobs",
        Page::Job(_) => "Job details",
    }
}

pub(super) fn paint(
    d: &mut Drawing,
    p: &mut Pointer,
    inspector: &mut Inspector,
    capture: &Capture,
    live: &VecDeque<Frame>,
    jobs: &Work,
) {
    let (page, offset) = inspector.page();
    let selected = inspector.selected();
    let (frames, jobs) = inspector.data(live, jobs);
    d.rect(
        Rect(0., 0., WIDTH, HEIGHT),
        14,
        Color::rgba(12, 20, 32, 248),
    );
    if page == Page::Home {
        for (i, h) in [9., 18., 13.].into_iter().enumerate() {
            d.rect(Rect(20. + 6. * i as f32, 35. - h, 4., h), 2, BLUE);
        }
        d.line(Rect(48., 14., 210., 26.), title(page), 19., TEXT);
    } else {
        button(d, p, Rect(13., 12., 65., 28.), "‹  Back", Action::Back);
        d.line(Rect(89., 15., 167., 24.), title(page), 17., TEXT);
    }
    for row in 0..3 {
        for col in 0..2 {
            d.rect(
                Rect(260. + col as f32 * 5., 20. + row as f32 * 5., 2.5, 2.5),
                1,
                MUTED,
            );
        }
    }
    let paused = selected.is_some();
    let status = if paused { GOLD } else { GREEN };
    d.rect(Rect(282., 23., 7., 7.), 4, status);
    d.line(
        Rect(295., 17., 53., 20.),
        if paused { "Paused" } else { "Live" },
        14.,
        status,
    );
    // With sampling off, the last frame with GPU data can be several seconds old.
    let pause = match frames.back() {
        Some(frame) if !paused && p.gpu_off() => Action::Frame(frame.id),
        _ => Action::Pause,
    };
    button(
        d,
        p,
        Rect(354., 12., 73., 28.),
        if paused { "Resume" } else { "Freeze" },
        pause,
    );
    timeline(d, p, frames, selected, page);
    d.rect(Rect(20., 179., 400., 1.), 0, RULE);
    let mut max_offset = 0;
    match page {
        Page::Home => overview(d, p, capture, frames, jobs, selected),
        Page::Timeline => super::timeline::paint(d, p, frames, selected),
        Page::FrameTime => {
            d.line(Rect(20., 195., 390., 26.), "Time between frames", 19., TEXT);
            d.line(Rect(20.,231.,396.,75.),"Each bar measures the gap between two calls to present a frame. Amber bars exceed the 16.67 ms target for 60 FPS. Higher bars mean longer waits.",15.,TEXT);
            if let Some(s) = stats(frames.iter().filter_map(|f| f.interval).collect()) {
                cards(d, &s);
                d.line(
                    Rect(20., 390., 396., 48.),
                    format!(
                        "95% of the last {} frame intervals took {} or less.",
                        s.count,
                        duration(s.p95)
                    ),
                    14.,
                    MUTED,
                );
            }
            footer(d, "Freeze pauses this view only.");
        }
        Page::List(group) => {
            let mut rows = group.ranked(frames, selected);
            let tiny = matches!(group, Group::Game | Group::Commands | Group::ShadowCommands)
                && rows.iter().any(|r| r.1 < 0.01);
            if tiny && !inspector.show_tiny {
                rows.retain(|r| r.1 >= 0.01);
            }
            let shares = group.shares(frames, selected);
            let entries = rows
                .into_iter()
                .map(|(key, ms)| {
                    let name = key.description().0;
                    (
                        name.to_owned(),
                        key.owner.map(|id| capture.owner(Some(id))),
                        duration(ms),
                        shares.get(&key).copied(),
                        Page::Detail(group, key),
                    )
                })
                .collect::<Vec<_>>();
            let hint = if group.gpu() && capture.gpu.is_none() {
                "GPU timestamps unavailable"
            } else if group.gpu() && p.gpu_off() && !paused {
                "Turn up GPU sampling below to record timings."
            } else if group.gpu()
                && selected.is_some_and(|id| frames.iter().any(|f| f.id == id && f.gpu.is_none()))
            {
                "No GPU results for this frame"
            } else {
                "No recorded work in this view"
            };
            let heading = if group.gpu() {
                "GPU time"
            } else {
                "Main thread time"
            };
            let hint = if tiny && !inspector.show_tiny {
                "All activities took less than 0.01 ms."
            } else {
                hint
            };
            let heading = if tiny || (group == Group::Graphics && capture.gpu.is_some() && !paused)
            {
                ""
            } else {
                heading
            };
            max_offset = list(
                d,
                p,
                &entries,
                offset,
                heading,
                if paused {
                    "This frame   ·   Share"
                } else {
                    "When run   ·   Share"
                },
                hint,
            );
            if tiny {
                button(
                    d,
                    p,
                    Rect(20., 188., 194., 26.),
                    if inspector.show_tiny {
                        "Hide costs under 0.01 ms"
                    } else {
                        "Show costs under 0.01 ms"
                    },
                    Action::Tiny,
                );
            }
            if group == Group::Driver && !entries.is_empty() {
                d.line(
                    Rect(22., 346., 392., 20.),
                    "Why driver calls can take time",
                    15.,
                    PURPLE,
                );
                d.line(Rect(22.,373.,390.,63.),"The CPU can wait for the GPU or display here. This time can overlap GPU rendering, so adding the two would overstate the frame cost.",14.,MUTED);
            }
            if group == Group::Graphics && capture.gpu.is_some() && !paused {
                let count = frames.iter().filter(|f| f.gpu.is_some()).count();
                d.line(
                    Rect(20., 191., 233., 22.),
                    format!("GPU data for {count} of {} frames", frames.len()),
                    14.,
                    MUTED,
                );
            }
        }
        Page::Detail(group, key) => detail(d, p, capture, frames, selected, group, key),
        Page::Jobs => {
            let entries = jobs
                .rows
                .iter()
                .map(|&job| {
                    let (name, _, _) = job_description(job.label);
                    let state = if job.running { "Running" } else { "Done" };
                    (
                        name.to_string(),
                        job.label.owner.map(|id| capture.owner(Some(id))),
                        format!("{state}   {}", duration(job.elapsed)),
                        None,
                        Page::Job(job),
                    )
                })
                .collect::<Vec<_>>();
            max_offset = list(
                d,
                p,
                &entries,
                offset,
                if paused {
                    "Jobs at pause"
                } else {
                    "Recent jobs"
                },
                "Elapsed time",
                "No tracked jobs in this capture. Only work registered with the profiler appears here.",
            );
        }
        Page::Job(job) => {
            let (name, source, help) = job_description(job.label);
            d.line(Rect(20., 197., 390., 26.), name, 19., TEXT);
            d.line(
                Rect(20., 228., 390., 20.),
                format!("{}   /   {source}", capture.owner(job.label.owner)),
                14.,
                BLUE,
            );
            d.line(Rect(20., 263., 400., 62.), help, 15., TEXT);
            d.line(
                Rect(20., 330., 400., 24.),
                format!(
                    "{}    {}",
                    if job.running {
                        "Running when selected"
                    } else {
                        "Completed in"
                    },
                    duration(job.elapsed)
                ),
                17.,
                GOLD,
            );
            d.line(Rect(20.,375.,396.,58.),"Jobs can overlap each other and frame rendering. Their durations cannot be added to frame time.",14.,MUTED);
            footer(d, "Job snapshot at selection");
        }
    }
    for i in 0..3 {
        for j in 0..=i {
            d.rect(
                Rect(
                    WIDTH - 11. - j as f32 * 4.,
                    HEIGHT - 19. + i as f32 * 4.,
                    2.,
                    2.,
                ),
                1,
                MUTED,
            );
        }
    }
    sampling_slider(d, p);
    inspector.clamp_scroll(max_offset);
}

fn sampling_slider(d: &mut Drawing, p: &Pointer) {
    d.rect(Rect(20., 476., 400., 1.), 0, RULE);
    let y = SLIDER.1 + SLIDER.3 / 2.;
    d.line(Rect(20., y - 10., 108., 21.), "GPU sampling", 14., TEXT);
    let Some(rate) = p.sampling else {
        d.right(
            Rect(132., y - 10., 275., 21.),
            "Timestamps unavailable",
            14.,
            MUTED,
        );
        return;
    };
    let (label, color) = match rate.interval() {
        0 => ("Off".to_owned(), MUTED),
        1 => ("Every frame".to_owned(), GOLD),
        n => (format!("Every {n} frames"), GREEN),
    };
    d.right(Rect(289., y - 10., 118., 21.), label, 14., color);
    let spacing = TRACK_WIDTH / (INTERVALS.len() - 1) as f32;
    let x = TRACK_LEFT + rate.step as f32 * spacing;
    d.rect(Rect(TRACK_LEFT, y - 2., TRACK_WIDTH, 4.), 2, RULE);
    if rate.step > 0 {
        d.rect(Rect(TRACK_LEFT, y - 2., x - TRACK_LEFT, 4.), 2, color);
    }
    for i in 0..INTERVALS.len() {
        let mark = TRACK_LEFT + i as f32 * spacing;
        d.rect(
            Rect(mark - 2., y - 2., 4., 4.),
            2,
            if i <= rate.step { TEXT } else { MUTED },
        );
    }
    d.rect(Rect(x - 7., y - 7., 14., 14.), 7, color);
    d.rect(Rect(x - 3., y - 3., 6., 6.), 3, TILE);
}

fn timeline(
    d: &mut Drawing,
    p: &mut Pointer,
    frames: &VecDeque<Frame>,
    selected: Option<u64>,
    page: Page,
) {
    if page == Page::Home && selected.is_none() {
        let r = Rect(13., 50., 410., 46.);
        if p.over(r) {
            d.rect(r, 6, TILE);
        }
        p.hits.push((r, Action::Open(Page::FrameTime)));
    }
    let current = selected.and_then(|id| frames.iter().position(|f| f.id == id));
    let intervals: Vec<_> = frames.iter().filter_map(|f| f.interval).collect();
    let avg = stats(intervals);
    if let Some(i) = current {
        d.line(
            Rect(20., 57., 166., 34.),
            frames[i]
                .interval
                .map(duration)
                .unwrap_or_else(|| "First frame".into()),
            24.,
            TEXT,
        );
        d.line(
            Rect(185., 64., 150., 21.),
            format!("Frame {} of {}", i + 1, frames.len()),
            14.,
            MUTED,
        );
        if i > 0 {
            button(d, p, Rect(344., 56., 34., 28.), "‹", Action::Step(-1));
        }
        if i + 1 < frames.len() {
            button(d, p, Rect(386., 56., 34., 28.), "›", Action::Step(1));
        }
    } else if let Some(avg) = avg.filter(|s| s.mean > 0.) {
        let suffix = if page == Page::Home { "  ›" } else { "" };
        d.line(
            Rect(20., 54., 185., 34.),
            format!("{:.1} FPS{suffix}", 1000. / avg.mean),
            26.,
            TEXT,
        );
        d.right(
            Rect(187., 55., 233., 24.),
            format!("{} per frame", duration(avg.mean)),
            16.,
            TEXT,
        );
        d.right(
            Rect(187., 78., 233., 18.),
            format!("Last {} frames", frames.len()),
            12.,
            MUTED,
        );
    } else {
        d.line(
            Rect(20., 58., 315., 28.),
            "Measuring frame time…",
            18.,
            MUTED,
        );
    }

    // Center older selections in the graph and keep the latest frame on the right.
    let end = current.map_or(frames.len(), |i| (i + 51).max(100).min(frames.len()));
    let points = frames.iter().take(end).rev().take(100);
    let budget = 1000. / 60.;
    let peak = points
        .clone()
        .filter_map(|f| f.interval)
        .fold(2. * budget, f64::max);
    let target = 142. - (40. * budget / peak) as f32;
    d.rect(Rect(20., target, 400., 1.), 0, RULE);
    let mut hovered = None;
    for (i, f) in points.enumerate() {
        let Some(ms) = f.interval else { continue };
        let x = 416. - i as f32 * 4.;
        let r = Rect(x, 99., 4., 49.);
        p.hits.push((r, Action::Frame(f.id)));
        let bar = if p.over(r) {
            hovered = Some(if f.gpu.is_some() {
                format!("{}  ·  GPU sampled", duration(ms))
            } else {
                duration(ms)
            });
            TEXT
        } else if Some(f.id) == selected {
            TEXT
        } else if ms > budget {
            GOLD
        } else {
            BLUE
        };
        let h = (ms / peak * 40.).max(2.) as f32;
        if Some(f.id) == selected {
            d.rect(Rect(x, 97., 3., 5.), 1, TEXT);
        }
        d.rect(Rect(x, 142. - h, 3., h), 1, bar);
        if f.gpu.is_some() {
            d.rect(Rect(x, 144., 3., 3.), 1, GREEN);
        }
    }
    let prompt = if selected.is_some() {
        "Select another frame"
    } else {
        "Click a bar to inspect"
    };
    d.line(
        Rect(20., 150., 205., 20.),
        hovered.unwrap_or_else(|| prompt.into()),
        13.,
        MUTED,
    );
    d.right(
        Rect(220., 150., 200., 20.),
        "60 FPS target  ·  16.67 ms",
        13.,
        MUTED,
    );
}

fn overview(
    d: &mut Drawing,
    p: &mut Pointer,
    capture: &Capture,
    frames: &VecDeque<Frame>,
    jobs: &Work,
    selected: Option<u64>,
) {
    button(
        d,
        p,
        Rect(20., 186., 128., 28.),
        "Timeline   ›",
        Action::Open(Page::Timeline),
    );
    d.right(
        Rect(221., 192., 199., 20.),
        if selected.is_some() {
            "Selected frame"
        } else {
            "Average per frame"
        },
        13.,
        MUTED,
    );
    let cost = |group: Group| {
        if group.gpu() && p.gpu_off() && selected.is_none() {
            return "Off".to_owned();
        }
        group
            .average(frames, selected)
            .map(duration)
            .unwrap_or_else(|| {
                match &capture.gpu {
                    None => "Unavailable",
                    Some(g) if !g.encoder => "Passes only",
                    _ if selected.is_some() => "No sample",
                    _ => "Waiting…",
                }
                .into()
            })
    };
    let items = [
        (
            BLUE,
            "Game & engine",
            "CPU updates and drawing commands",
            cost(Group::Game),
            Page::List(Group::Game),
        ),
        (
            PURPLE,
            "Graphics driver",
            "CPU time sending and showing frames",
            cost(Group::Driver),
            Page::List(Group::Driver),
        ),
        (
            GREEN,
            "GPU rendering",
            if p.gpu_off() && selected.is_none() {
                "Sampling off · View history"
            } else {
                "Scene, shadows and effects"
            },
            cost(Group::Graphics),
            Page::List(Group::Graphics),
        ),
        (
            GOLD,
            "Background jobs",
            if selected.is_some() {
                "Tasks at pause"
            } else {
                "Loading and async tasks"
            },
            format!("{} active", jobs.active),
            Page::Jobs,
        ),
    ];
    for (i, (color, name, hint, value, page)) in items.into_iter().enumerate() {
        let y = 218. + i as f32 * 55.;
        let r = Rect(13., y, 414., 50.);
        d.rect(r, 8, if p.over(r) { HOVER } else { TILE });
        d.rect(Rect(23., y + 11., 3., 28.), 2, color);
        d.line(Rect(37., y + 5., 232., 21.), name, 16., TEXT);
        d.line(Rect(37., y + 27., 255., 20.), hint, 13., MUTED);
        d.right(Rect(284., y + 14., 109., 24.), value, 16., color);
        d.line(Rect(404., y + 10., 18., 27.), "›", 21., MUTED);
        p.hits.push((r, Action::Open(page)));
    }
    footer(
        d,
        if frames.iter().any(|f| f.gpu.is_some()) {
            "Green dots mark frames with GPU data."
        } else {
            "CPU and GPU times can overlap."
        },
    );
}

fn job_description(key: Label) -> (&'static str, &'static str, &'static str) {
    match key.origin {
        super::Origin::Engine => describe(key.name),
        _ => (
            key.name,
            "Worker::measure",
            "Elapsed time inside this worker task. Time spent waiting in the job queue is excluded.",
        ),
    }
}

type Entry = (String, Option<String>, String, Option<f64>, Page);

fn list(
    d: &mut Drawing,
    p: &mut Pointer,
    items: &[Entry],
    offset: usize,
    heading: &str,
    value: &str,
    empty: &str,
) -> usize {
    d.line(Rect(20., 192., 240., 21.), heading, 15., TEXT);
    d.right(Rect(245., 192., 175., 20.), value, 13., MUTED);
    if items.is_empty() {
        d.line(Rect(20., 260., 395., 50.), empty, 16., MUTED);
    }
    let max = items.len().saturating_sub(SHOW);
    let first = offset.min(max);
    for (i, (label, owner, time, ratio, page)) in items.iter().skip(first).take(SHOW).enumerate() {
        let y = 217. + i as f32 * 37.;
        let r = Rect(13., y, 414., 34.);
        let hovered = p.over(r);
        d.rect(r, 6, if hovered { HOVER } else { TILE });
        let color = match page {
            Page::Detail(g, _) if g.gpu() => GREEN,
            Page::Job(_) => GOLD,
            Page::Detail(Group::Driver, _) => PURPLE,
            _ => BLUE,
        };
        let w = if matches!(page, Page::Job(_)) {
            224.
        } else {
            239.
        };
        if let Some(owner) = owner {
            d.line(Rect(24., y, w, 18.), label, 14., TEXT);
            d.line(Rect(24., y + 16., w, 15.), owner, 11., MUTED);
        } else {
            d.line(Rect(24., y + 6., w, 21.), label, 15., TEXT);
        }
        let end = if let Some(ratio) = ratio {
            let percent = if *ratio > 0. && *ratio < 0.005 {
                "<1%".into()
            } else {
                format!("{:.0}%", 100. * ratio)
            };
            d.right(Rect(346., y + 6., 49., 21.), percent, 13., MUTED);
            if *ratio > 0. {
                d.rect(
                    Rect(23., y + 31., (ratio.min(1.) as f32 * 370.).max(1.), 2.),
                    1,
                    color,
                );
            }
            342.
        } else {
            395.
        };
        d.right(Rect(25. + w, y + 6., end - 25. - w, 21.), time, 14., color);
        d.line(Rect(404., y + 2., 18., 27.), "›", 21., MUTED);
        p.hits.push((r, Action::Open(*page)));
    }
    if items.is_empty() {
        footer(d, "Back returns to the previous view.");
    } else if max == 0 {
        let shown = items.iter().filter_map(|row| row.3).sum::<f64>();
        if matches!(items[0].4, Page::Job(_)) {
            footer(d, "Click a job for details.");
        } else if items.iter().all(|row| row.3.is_none()) {
            footer(d, "Parent timing unavailable.");
        } else if shown < 0.99 {
            footer(
                d,
                &format!(
                    "{:.0}% of parent time outside listed rows.",
                    100. * (1. - shown)
                ),
            );
        } else if shown > 1.01 {
            footer(d, "Timings overlap within this activity.");
        } else {
            footer(d, "Bars show each share of parent time.");
        }
    } else {
        d.line(
            Rect(20., 450., 210., 20.),
            format!(
                "{}–{} of {} activities",
                first + 1,
                first + SHOW,
                items.len()
            ),
            13.,
            MUTED,
        );
        if first > 0 {
            button(
                d,
                p,
                Rect(260., 445., 82., 28.),
                "Previous",
                Action::Scroll(-(SHOW as i32)),
            );
        }
        if first < max {
            button(
                d,
                p,
                Rect(352., 445., 68., 28.),
                "Next  ›",
                Action::Scroll(SHOW as i32),
            );
        }
    }
    max
}

fn detail(
    d: &mut Drawing,
    p: &mut Pointer,
    capture: &Capture,
    frames: &VecDeque<Frame>,
    selected: Option<u64>,
    group: Group,
    key: Label,
) {
    let (name, source, help) = key.description();
    let color = if group.gpu() {
        GREEN
    } else if group == Group::Driver {
        PURPLE
    } else {
        BLUE
    };
    d.line(Rect(20., 194., 270., 26.), name, 19., TEXT);
    let stats = stats(frames.iter().filter_map(|f| group.value(f, key)).collect());
    let current = match selected {
        Some(id) => frames
            .iter()
            .find(|f| f.id == id)
            .and_then(|f| group.value(f, key)),
        None => stats.as_ref().map(|s| s.mean),
    };
    d.right(
        Rect(290., 194., 130., 26.),
        current.map(duration).unwrap_or_else(|| "No sample".into()),
        18.,
        color,
    );
    d.line(
        Rect(20., 223., 400., 21.),
        format!("{}   /   {source}", capture.owner(key.owner)),
        14.,
        color,
    );
    d.line(Rect(20., 253., 400., 61.), help, 15., TEXT);
    if let Some(s) = stats {
        cards(d, &s);
        d.line(
            Rect(20., 381., 400., 20.),
            format!(
                "Capture statistics   ·   {} of {} frames",
                s.count,
                frames.len()
            ),
            13.,
            MUTED,
        );
    }
    if let Some(children) = group.children(capture, key) {
        if !children.ranked(frames, selected).is_empty() {
            let r = Rect(15., 405., 410., 34.);
            d.rect(r, 7, if p.over(r) { HOVER } else { TILE });
            d.line(
                Rect(26., 412., 375., 23.),
                if matches!(children, Group::Nested { .. }) {
                    "Explore nested timings"
                } else if group.gpu() {
                    "Explore draws in this pass"
                } else if children == Group::ShadowCommands {
                    "Explore custom shadow draws"
                } else {
                    "Explore recorded commands"
                },
                15.,
                color,
            );
            d.line(Rect(400., 407., 20., 26.), "›", 20., color);
            p.hits.push((r, Action::Open(Page::List(children))));
        } else if group.gpu() && capture.gpu.as_ref().is_some_and(|g| !g.inside) {
            d.line(
                Rect(20., 408., 400., 22.),
                "This device cannot time draws inside a pass.",
                14.,
                MUTED,
            );
        }
    }
    footer(
        d,
        if group.gpu() {
            "Measured with GPU timestamps."
        } else {
            "CPU time includes waits."
        },
    );
}

fn cards(d: &mut Drawing, s: &super::metrics::Stats) {
    for (i, (label, ms)) in [
        ("Average", s.mean),
        ("95% at or below", s.p95),
        ("Slowest", s.max),
    ]
    .into_iter()
    .enumerate()
    {
        let x = 20. + i as f32 * 135.;
        d.rect(Rect(x, 319., 129., 57.), 7, TILE);
        d.line(Rect(x + 10., 325., 116., 20.), label, 13., MUTED);
        d.line(Rect(x + 10., 346., 116., 24.), duration(ms), 16., TEXT);
    }
}

pub(super) fn footer(d: &mut Drawing, caption: &str) {
    d.line(Rect(20., 450., 310., 20.), caption, 13., MUTED);
    d.right(Rect(329., 450., 80., 20.), "F3   Close", 13., MUTED);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiling::Samples;

    #[test]
    fn drill_down_by_activity_then_return_to_the_same_frame() {
        let frames = VecDeque::from([Frame {
            id: 8,
            interval: Some(20.),
            gpu: Some(Samples::from([
                (Label::new("Lit pass", None), 8.),
                (Label::new("Custom lit", Some(0)), 6.),
            ])),
            ..Default::default()
        }]);
        let capture = Capture {
            names: vec!["World"],
            ..Default::default()
        };
        let mut inspector = Inspector::default();
        let jobs = Work::default();
        let mut pointer = Pointer::default();
        let mut click = |action| {
            pointer.hits.clear();
            paint(
                &mut Drawing::default(),
                &mut pointer,
                &mut inspector,
                &capture,
                &frames,
                &jobs,
            );
            assert!(
                pointer.hits.iter().any(|(_, a)| *a == action),
                "unreachable {action:?}"
            );
            inspector.update(&frames, &jobs, Some(action));
            inspector.page().0
        };
        click(Action::Frame(8));
        click(Action::Open(Page::List(Group::Graphics)));
        let pass = Page::Detail(Group::Graphics, Label::new("Lit pass", None));
        click(Action::Open(pass));
        click(Action::Open(Page::List(Group::Lighting)));
        click(Action::Open(Page::Detail(
            Group::Lighting,
            Label::new("Custom lit", Some(0)),
        )));
        assert_eq!(click(Action::Back), Page::List(Group::Lighting));
        assert_eq!(click(Action::Back), pass);
        assert_eq!(inspector.selected(), Some(8));
    }

    #[test]
    fn cpu_only_capture_still_has_readable_component_names_and_driver_details() {
        let capture = Capture {
            names: vec!["World", "Camera", "Camera"],
            ..Default::default()
        };
        assert_eq!(capture.owner(Some(0)), "World");
        assert_eq!(capture.owner(Some(2)), "Camera (2)");
        assert_eq!(describe("Submit").0, "Send commands to GPU");
        let frames = VecDeque::from([Frame {
            cpu: Samples::from([(Label::new("Submit", None), 3.)]),
            ..Default::default()
        }]);
        assert_eq!(Group::Driver.average(&frames, None), Some(3.));
        assert!(Group::Graphics.average(&frames, None).is_none());
    }
}
