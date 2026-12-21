//! One query set per device capture. The queue resolves it before the next submission
//! can reuse it. Only the staging buffers need to be ring-buffered.
use super::{Label, Samples, Timestamp};
use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use wgpu::{Buffer, BufferUsages as Usage, CommandEncoder, Device, Features, QuerySet};

pub(crate) const FEATURES: Features = Features::TIMESTAMP_QUERY
    .union(Features::TIMESTAMP_QUERY_INSIDE_ENCODERS)
    .union(Features::TIMESTAMP_QUERY_INSIDE_PASSES);

const PAIRS: usize = 128;
const BYTES: u64 = PAIRS as u64 * 16;
pub(super) const SPAN: Label = Label::new("Frame span", None);

#[derive(Debug)]
pub(crate) struct Timers {
    queries: QuerySet,
    resolved: Buffer,
    free: Mutex<Vec<Buffer>>,
    ready: Arc<Mutex<Vec<Readback>>>,
    pub encoder: bool,
    pub inside: bool,
}

#[derive(Debug)]
struct Readback {
    id: u64,
    labels: Vec<Label>,
    buffer: Buffer,
    valid: bool,
    completed: instant::Instant,
}

impl Timers {
    pub fn new(device: &Device) -> Option<Self> {
        let features = device.features();
        if !features.contains(Features::TIMESTAMP_QUERY) {
            return None;
        }
        let buffer = |usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("PerformanceFlow timestamps"),
                size: BYTES,
                usage,
                mapped_at_creation: false,
            })
        };
        Some(Self {
            queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("PerformanceFlow"),
                ty: wgpu::QueryType::Timestamp,
                count: PAIRS as u32 * 2,
            }),
            resolved: buffer(Usage::QUERY_RESOLVE | Usage::COPY_SRC),
            free: Mutex::new(
                (0..4)
                    .map(|_| buffer(Usage::COPY_DST | Usage::MAP_READ))
                    .collect(),
            ),
            ready: Default::default(),
            encoder: features.contains(Features::TIMESTAMP_QUERY_INSIDE_ENCODERS),
            inside: features.contains(Features::TIMESTAMP_QUERY_INSIDE_PASSES),
        })
    }

    pub fn collect(
        &self,
        period: f32,
        mut accept: impl FnMut(u64, Samples, Vec<(Label, f64, f64)>, instant::Instant),
    ) {
        // Queue submission drives mapping callbacks. Never block waiting for the GPU.
        let ready = std::mem::take(&mut *self.ready.lock().unwrap());
        for item in ready {
            if item.valid {
                if let Ok(bytes) = item.buffer.slice(..).get_mapped_range() {
                    let ticks = bytemuck::cast_slice(&bytes);
                    if let Some(samples) = decode(&item.labels, ticks, period) {
                        let ranges = ranges(&item.labels, ticks, period);
                        accept(item.id, samples, ranges, item.completed);
                    }
                }
                item.buffer.unmap();
            }
            self.free.lock().unwrap().push(item.buffer);
        }
    }

    pub fn begin(self: &Arc<Self>, id: u64) -> Option<Recording> {
        Some(Recording {
            timers: self.clone(),
            id,
            buffer: self.free.lock().unwrap().pop()?,
            labels: RefCell::default(),
        })
    }
}

// Keep repeated passes as separate segments on the timeline, while the
// ranked list aggregates durations with the same label.
fn ranges(labels: &[Label], ticks: &[u64], period: f32) -> Vec<(Label, f64, f64)> {
    if labels.first() != Some(&SPAN) || ticks.is_empty() {
        return Vec::new();
    }
    let origin = ticks[0];
    let millis = |tick: u64| (tick - origin) as f64 * f64::from(period) / 1e6;
    labels
        .iter()
        .zip(ticks.chunks_exact(2))
        .filter(|(key, pair)| super::metrics::Group::Graphics.includes(**key) && pair[0] >= origin)
        .map(|(&key, pair)| (key, millis(pair[0]), millis(pair[1])))
        .collect()
}

fn decode(labels: &[Label], ticks: &[u64], period: f32) -> Option<Samples> {
    let mut samples = Samples::new();
    for (&label, pair) in labels
        .iter()
        .zip(ticks.get(..2 * labels.len())?.chunks_exact(2))
    {
        // Nested pass intervals need only be monotonic within each pair.
        let delta = pair[1].checked_sub(pair[0])?;
        *samples.entry(label).or_default() += delta as f64 * f64::from(period) / 1e6;
    }
    Some(samples)
}

pub(crate) struct Recording {
    timers: Arc<Timers>,
    id: u64,
    buffer: Buffer,
    labels: RefCell<Vec<Label>>,
}

impl Recording {
    fn pair(&self, label: Label) -> Option<u32> {
        let mut labels = self.labels.borrow_mut();
        if labels.len() == PAIRS {
            return None;
        }
        let start = 2 * labels.len() as u32;
        labels.push(label);
        Some(start)
    }

    pub fn pass(&self, label: &'static str) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        let start = self.pair(Label::new(label, None))?;
        Some(wgpu::RenderPassTimestampWrites {
            query_set: &self.timers.queries,
            beginning_of_pass_write_index: Some(start),
            end_of_pass_write_index: Some(start + 1),
        })
    }

    pub fn start<T: Timestamp>(&self, target: &mut T, label: Label) -> Option<u32> {
        let supported = if T::IN_PASS {
            self.timers.inside
        } else {
            self.timers.encoder
        };
        if !supported {
            return None;
        }
        let start = self.pair(label)?;
        target.write(&self.timers.queries, start);
        Some(start + 1)
    }

    pub fn end(&self, target: &mut impl Timestamp, index: u32) {
        target.write(&self.timers.queries, index);
    }

    pub fn resolve(self, encoder: &mut CommandEncoder, span: Option<u32>) {
        if let Some(end) = span {
            self.end(encoder, end);
        }
        let labels = self.labels.into_inner();
        let count = labels.len() as u32 * 2;
        let size = u64::from(count) * 8;
        let ready = self.timers.ready.clone();
        let buffer = self.buffer;
        let id = self.id;
        encoder.resolve_query_set(&self.timers.queries, 0..count, &self.timers.resolved, 0);
        encoder.copy_buffer_to_buffer(&self.timers.resolved, 0, &buffer, 0, size);
        encoder.map_buffer_on_submit(&buffer.clone(), wgpu::MapMode::Read, .., move |result| {
            ready.lock().unwrap().push(Readback {
                id,
                labels,
                buffer,
                valid: result.is_ok(),
                completed: instant::Instant::now(),
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn only_use_enabled_query_features_and_never_reuse_busy_buffers() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = instance.request_adapter(&Default::default()).await.unwrap();
        let (plain, _plain_queue) = adapter.request_device(&Default::default()).await.unwrap();
        assert!(Timers::new(&plain).is_none());
        let adapter = instance.request_adapter(&Default::default()).await.unwrap();
        if !adapter.features().contains(Features::TIMESTAMP_QUERY) {
            return;
        }

        let (device, _queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                required_features: Features::TIMESTAMP_QUERY,
                ..Default::default()
            })
            .await
            .unwrap();
        let timers = Arc::new(Timers::new(&device).unwrap());
        let mut encoder = device.create_command_encoder(&Default::default());
        let first = timers.begin(1).unwrap();
        assert!(first.start(&mut encoder, SPAN).is_none());
        assert!(!timers.inside);
        assert!(first.pass("Scene").is_some());
        let _busy: Vec<_> = (2..=4).map(|id| timers.begin(id).unwrap()).collect();
        assert!(timers.begin(5).is_none());
    }

    #[test]
    fn nested_and_repeated_pairs_preserve_tick_precision() {
        let base = 1u64 << 58;
        let draw = Label::new("Draw", Some(0));
        let ticks = [0, 20, 1, 3, 5, 9].map(|v| base + v);
        let samples = decode(&[SPAN, draw, draw], &ticks, 2.).unwrap();
        assert_eq!(samples[&SPAN], 0.00004);
        assert_eq!(samples[&draw], 0.000012);
        assert!(decode(&[SPAN], &[100, 99], 1.).is_none());
    }
}
