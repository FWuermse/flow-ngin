//! CPU and worker events use the same host clock. GPU timestamp queries have
//! their own origin. Keep their pass sequence on an explicitly separate axis.
use super::panel::{BLUE, GOLD, GREEN, MUTED, PURPLE, RULE, TEXT, duration, footer};
use super::{
    Frame, Span, gpu,
    hud::Drawing,
    inspector::{Action, Page, Pointer, Rect},
    metrics::Group,
    ms,
};
use std::collections::VecDeque;

fn clip(bounds: Span, span: Span) -> Option<(f64, f64)> {
    let start = span.start.max(bounds.start);
    let end = span.end.min(bounds.end);
    (end > start).then(|| (ms(start - bounds.start), ms(end - bounds.start)))
}

fn bar(y: f32, start: f64, end: f64, total: f64) -> Rect {
    let x = (start / total).clamp(0., 1.) as f32 * 280.;
    let right = (end / total).clamp(0., 1.) as f32 * 280.;
    Rect(137. + x.min(279.), y, (right - x).max(1.), 13.)
}

pub(super) fn paint(
    d: &mut Drawing,
    p: &mut Pointer,
    frames: &VecDeque<Frame>,
    selected: Option<u64>,
) {
    let frame = match selected {
        Some(id) => frames.iter().find(|f| f.id == id),
        None if p.gpu_off() => frames.back(),
        None => frames
            .iter()
            .rev()
            .find(|f| f.gpu.is_some() && f.bounds.is_some())
            .or(frames.back()),
    };
    let Some((frame, bounds)) = frame.and_then(|f| Some((f, f.bounds?))) else {
        d.line(
            Rect(20., 250., 390., 60.),
            "Select a frame with a previous present.",
            15.,
            MUTED,
        );
        return;
    };
    let total = ms(bounds.end - bounds.start).max(f64::EPSILON);
    let title = if selected.is_some() {
        "Selected frame"
    } else {
        "Recent frame"
    };
    d.line(
        Rect(20., 188., 392., 22.),
        format!("{title}   ·   {} on the CPU clock", duration(total)),
        15.,
        TEXT,
    );
    for (i, (name, page)) in [
        ("Game & engine", Page::List(Group::Game)),
        ("Driver calls", Page::List(Group::Driver)),
        ("Jobs", Page::Jobs),
        ("GPU in flight", Page::List(Group::Graphics)),
    ]
    .into_iter()
    .enumerate()
    {
        let y = 218. + 24. * i as f32;
        let r = Rect(16., y - 2., 405., 23.);
        p.hits.push((r, Action::Open(page)));
        d.line(
            Rect(20., y, 116., 20.),
            name,
            13.,
            if p.over(r) { TEXT } else { MUTED },
        );
        d.rect(Rect(137., y + 3., 280., 13.), 3, RULE);
    }
    for &(key, span) in &frame.activity {
        if let Some((l, r)) = clip(bounds, span) {
            let driver = Group::Driver.includes(key);
            d.rect(
                bar(if driver { 245. } else { 221. }, l, r, total),
                1,
                if driver { PURPLE } else { BLUE },
            );
        }
    }
    for &span in &frame.jobs {
        if let Some((l, r)) = clip(bounds, span) {
            d.rect(bar(269., l, r, total), 1, GOLD)
        }
    }
    // A previous frame can still be in the queue. Completion is observed
    // when wgpu dispatches the readback callback, possibly after execution.
    for f in frames.iter().filter(|f| f.id <= frame.id) {
        if let Some(end) = f.completed
            && let Some((_, submit)) = f.activity.iter().find(|(k, _)| k.name == "Submit")
            && let Some((l, r)) = clip(
                bounds,
                Span {
                    start: submit.start,
                    end,
                },
            )
        {
            d.rect(bar(293., l, r, total), 1, GREEN);
        }
    }
    d.line(Rect(20.,318.,400.,41.),"In flight spans submission to observed readback. It can include queueing and callback delays.",13.,MUTED);
    if let Some(&span) = frame
        .gpu
        .as_ref()
        .and_then(|s| s.get(&gpu::SPAN))
        .filter(|&&s| s > 0.)
    {
        d.line(
            Rect(20., 365., 400., 22.),
            format!("GPU clock   ·   {} from first timestamp", duration(span)),
            15.,
            TEXT,
        );
        d.line(Rect(20., 392., 112., 20.), "GPU passes", 13., MUTED);
        d.rect(Rect(137., 394., 280., 13.), 3, RULE);
        let mut hint = "Hover a pass for its duration. Click for details.".to_owned();
        for (i, &(key, l, r)) in frame.gpu_ranges.iter().enumerate() {
            let rect = bar(394., l, r, span);
            let color = if p.over(rect) {
                hint = format!("{}   ·   {}", key.description().0, duration(r - l));
                TEXT
            } else if i % 2 == 0 {
                GREEN
            } else {
                BLUE
            };
            d.rect(rect, 1, color);
            p.hits
                .push((rect, Action::Open(Page::Detail(Group::Graphics, key))));
        }
        d.line(Rect(20., 416., 400., 21.), hint, 13., MUTED);
    } else {
        d.line(
            Rect(20., 371., 400., 50.),
            if selected.is_none() && p.gpu_off() {
                "GPU sampling is off."
            } else {
                "No GPU frame timestamps for this frame."
            },
            14.,
            MUTED,
        )
    }
    footer(d, "Click a graph bar to inspect a frame.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use instant::{Duration, Instant};
    #[test]
    fn clip_work_crossing_present_boundaries() {
        let start = Instant::now();
        let span = |a, b| Span {
            start: start + Duration::from_millis(a),
            end: start + Duration::from_millis(b),
        };
        assert_eq!(clip(span(10, 30), span(0, 20)), Some((0., 10.)));
        assert_eq!(clip(span(10, 30), span(20, 40)), Some((10., 20.)));
        assert_eq!(clip(span(10, 30), span(30, 40)), None);
    }
}
