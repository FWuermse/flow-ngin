//! Native backend: rodio's device sink, mixer and decoder. Volume, fades,
//! looping and pause/stop live in our own [`VoiceSource`] so only a small part
//! of rodio's API is used.
//!
//! Voices run on the audio thread, so the only state shared with it is
//! [`Controls`]: one allocation holding the master volume and a block of
//! atomics per voice slot of [`Audio`](super::Audio). A slot's block is reused
//! once its source has been dropped.
//!
//! Spatial voices mix their sound down to mono and output stereo. The game
//! thread computes their left/right gains with the Web Audio formulas in
//! [`spatial`] whenever the listener or the emitter moves.

use std::io::Cursor;
use std::num::NonZero;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use rodio::mixer::Mixer;
use rodio::source::UniformSourceIterator;
use rodio::{ChannelCount, Sample, SampleRate, Source};

use cgmath::Point3;

use super::spatial::{self, Emitter, ListenerPose};
use super::{MAX_VOICES, PlaySettings};

/// How long a spatial voice takes to reach new pan gains.
const PAN_SMOOTHING_SECS: f32 = 0.01;

/// A decoded sound. Voices on the audio thread read the same
/// samples the cache holds.
#[derive(Clone)]
pub struct Sound {
    samples: Arc<[Sample]>,
    channels: ChannelCount,
    sample_rate: SampleRate,
}

/// Decodes sound files. Native decoding needs no audio device.
#[derive(Debug, Clone, Copy, Default)]
pub struct Decoder;

impl Decoder {
    /// Decodes wav, ogg (vorbis), mp3 or flac bytes.
    pub async fn decode(&self, bytes: Vec<u8>) -> anyhow::Result<Sound> {
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime
                    .spawn_blocking(move || Sound::decode_sync(bytes))
                    .await?
            }
            Err(_) => Sound::decode_sync(bytes),
        }
    }
}

pub(super) fn decoder(_output: Option<&Output>) -> Decoder {
    Decoder
}

impl Sound {
    fn decode_sync(bytes: Vec<u8>) -> anyhow::Result<Self> {
        let decoder = rodio::Decoder::try_from(Cursor::new(bytes))?;
        let channels = decoder.channels();
        let sample_rate = decoder.sample_rate();
        // Files whose format changes mid-stream are converted to the first span's format.
        let samples = UniformSourceIterator::new(decoder, channels, sample_rate).collect();
        Ok(Self {
            samples,
            channels,
            sample_rate,
        })
    }

    pub fn duration(&self) -> Duration {
        let frames = self.samples.len() / self.channels.get() as usize;
        Duration::from_secs_f64(frames as f64 / self.sample_rate.get() as f64)
    }
}

impl std::fmt::Debug for Sound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sound")
            .field("channels", &self.channels)
            .field("sample_rate", &self.sample_rate)
            .field("duration", &self.duration())
            .finish()
    }
}

pub(super) fn open() -> anyhow::Result<Output> {
    let mut sink = rodio::DeviceSinkBuilder::open_default_sink()?;
    sink.log_on_drop(false);
    Ok(Output {
        mixer: sink.mixer().clone(),
        _sink: Some(sink),
        controls: Arc::new(Controls::new()),
    })
}

pub(super) struct Output {
    /// Keeps the OS audio stream alive.
    _sink: Option<rodio::MixerDeviceSink>,
    mixer: Mixer,
    controls: Arc<Controls>,
}

/// A voice playing in the mixer, addressed by its slot in [`Controls`].
pub(super) struct Voice {
    slot: usize,
    // Kept on the game thread to recompute the gains when the listener moves.
    emitter: Option<Emitter>,
}

impl Output {
    /// A mono output feeding a mixer that is not attached to a device.
    #[cfg(test)]
    pub(super) fn detached() -> (Self, rodio::mixer::MixerSource) {
        Self::detached_with(1)
    }

    /// An output with `channels` channels at 10 Hz, not attached to a device.
    #[cfg(test)]
    pub(super) fn detached_with(channels: u16) -> (Self, rodio::mixer::MixerSource) {
        let (mixer, source) =
            rodio::mixer::mixer(NonZero::new(channels).unwrap(), NonZero::new(10).unwrap());
        let output = Self {
            _sink: None,
            mixer,
            controls: Arc::new(Controls::new()),
        };
        (output, source)
    }

    pub(super) fn is_unlocked(&self) -> bool {
        true
    }

    /// Starts `sound` in voice slot `slot`, which must not have a live source.
    pub(super) fn play(
        &self,
        slot: usize,
        sound: &Sound,
        settings: PlaySettings,
        pose: &ListenerPose,
    ) -> Option<Voice> {
        self.mixer.add(self.source(slot, sound, settings, pose));
        Some(Voice {
            slot,
            emitter: settings.spatial,
        })
    }

    fn source(
        &self,
        slot: usize,
        sound: &Sound,
        settings: PlaySettings,
        pose: &ListenerPose,
    ) -> VoiceSource {
        let pan = settings
            .spatial
            .map(|emitter| spatial::gains(&emitter, pose));
        self.controls.voices[slot].reset(settings, pan.unwrap_or((1.0, 1.0)));
        VoiceSource::new(sound.clone(), settings, self.controls.clone(), slot)
    }

    fn ctl(&self, voice: &Voice) -> &VoiceCtl {
        &self.controls.voices[voice.slot]
    }

    pub(super) fn fade_to(&self, voice: &mut Voice, volume: f32, duration: Duration) {
        self.ctl(voice).command(volume, duration, false);
    }

    pub(super) fn fade_out(&self, voice: &mut Voice, duration: Duration) {
        self.ctl(voice).command(0.0, duration, true);
    }

    pub(super) fn stop(&self, voice: &mut Voice) {
        self.ctl(voice).stopped.store(true, Ordering::Relaxed);
    }

    pub(super) fn pause(&self, voice: &mut Voice) {
        self.ctl(voice).paused.store(true, Ordering::Relaxed);
    }

    pub(super) fn resume(&self, voice: &mut Voice) {
        self.ctl(voice).paused.store(false, Ordering::Relaxed);
    }

    pub(super) fn is_finished(&self, voice: &Voice) -> bool {
        self.ctl(voice).finished.load(Ordering::Acquire)
    }

    /// Called when a finished voice's slot is reused; the source is already gone.
    pub(super) fn release(&self, _voice: Voice) {}

    /// Native has no listener state of its own (see [`Output::respatialize`]).
    pub(super) fn set_listener(&self, _pose: &ListenerPose) {}

    /// Moves a spatial voice.
    pub(super) fn set_position(
        &self,
        voice: &mut Voice,
        position: Point3<f32>,
        pose: &ListenerPose,
    ) {
        if let Some(emitter) = &mut voice.emitter {
            emitter.position = position;
        }
        self.respatialize(voice, pose);
    }

    /// Recomputes a spatial voice's gains for the current listener pose.
    pub(super) fn respatialize(&self, voice: &Voice, pose: &ListenerPose) {
        if let Some(emitter) = &voice.emitter {
            let (left, right) = spatial::gains(emitter, pose);
            let ctl = self.ctl(voice);
            ctl.pan_left.store(left);
            ctl.pan_right.store(right);
        }
    }

    pub(super) fn set_master_volume(&self, volume: f32) {
        self.controls.master.store(volume);
    }
}

struct AtomicF32(AtomicU32);

impl AtomicF32 {
    fn new(value: f32) -> Self {
        Self(AtomicU32::new(value.to_bits()))
    }
    fn load(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    fn store(&self, value: f32) {
        self.0.store(value.to_bits(), Ordering::Relaxed);
    }
}

/// State shared between the game thread and the audio thread.
struct Controls {
    master: AtomicF32,
    voices: [VoiceCtl; MAX_VOICES],
}

impl Controls {
    fn new() -> Self {
        Self {
            master: AtomicF32::new(1.0),
            voices: std::array::from_fn(|_| VoiceCtl::default()),
        }
    }
}

/// Commands for one voice slot (written by the game thread) and whether its
/// source is done (written by the audio thread).
#[derive(Default)]
struct VoiceCtl {
    target_volume: AtomicF32,
    fade_secs: AtomicF32,
    stop_after_fade: AtomicBool,
    /// Incremented after each new fade command so the source picks it up.
    generation: AtomicU32,
    paused: AtomicBool,
    stopped: AtomicBool,
    finished: AtomicBool,
    /// Target gains of a spatial voice.
    pan_left: AtomicF32,
    pan_right: AtomicF32,
}

impl Default for AtomicF32 {
    fn default() -> Self {
        Self::new(0.0)
    }
}

impl VoiceCtl {
    /// Prepares the slot for a new source. Only called while no source uses it.
    fn reset(&self, settings: PlaySettings, (pan_left, pan_right): (f32, f32)) {
        self.pan_left.store(pan_left);
        self.pan_right.store(pan_right);
        self.target_volume.store(settings.volume);
        self.fade_secs
            .store(settings.fade_in.unwrap_or_default().as_secs_f32());
        self.stop_after_fade.store(false, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
        self.stopped.store(false, Ordering::Relaxed);
        self.finished.store(false, Ordering::Relaxed);
    }

    fn command(&self, volume: f32, duration: Duration, stop_after: bool) {
        self.target_volume.store(volume);
        self.fade_secs.store(duration.as_secs_f32());
        self.stop_after_fade.store(stop_after, Ordering::Relaxed);
        self.generation.fetch_add(1, Ordering::Release);
    }
}

/// Plays a [`Sound`] into the mixer, applying its slot's [`VoiceCtl`]
/// commands with per-sample volume ramps.
struct VoiceSource {
    sound: Sound,
    position: usize,
    looped: bool,
    sample_rate: SampleRate,
    controls: Arc<Controls>,
    slot: usize,
    generation: u32,
    gain: f32,
    target: f32,
    step: f32,
    ramp_left: u32,
    stop_after_fade: bool,
    /// Outputs stereo: mono mix × per-channel gains.
    spatial: bool,
    pan: [f32; 2],
    pan_target: [f32; 2],
    pan_step: [f32; 2],
    pan_ramp_left: u32,
    /// Right sample of the current spatial frame, returned by the next call.
    pending_right: Option<Sample>,
}

impl VoiceSource {
    fn new(sound: Sound, settings: PlaySettings, controls: Arc<Controls>, slot: usize) -> Self {
        let speed = if settings.speed.is_finite() && settings.speed > 0.0 {
            settings.speed
        } else {
            1.0
        };
        let rate = (sound.sample_rate.get() as f32 * speed).round() as u32;
        let generation = controls.voices[slot].generation.load(Ordering::Acquire);
        let pan = [
            controls.voices[slot].pan_left.load(),
            controls.voices[slot].pan_right.load(),
        ];
        let mut source = Self {
            sample_rate: NonZero::new(rate).unwrap_or(sound.sample_rate),
            sound,
            position: 0,
            looped: settings.looped,
            controls,
            slot,
            generation,
            gain: if settings.fade_in.is_some() {
                0.0
            } else {
                settings.volume
            },
            target: settings.volume,
            step: 0.0,
            ramp_left: 0,
            stop_after_fade: false,
            spatial: settings.spatial.is_some(),
            pan,
            pan_target: pan,
            pan_step: [0.0; 2],
            pan_ramp_left: 0,
            pending_right: None,
        };
        source.start_ramp();
        source
    }

    fn ctl(&self) -> &VoiceCtl {
        &self.controls.voices[self.slot]
    }

    /// Reads the current command from the control block and starts ramping to it.
    fn start_ramp(&mut self) {
        let ctl = &self.controls.voices[self.slot];
        self.target = ctl.target_volume.load();
        self.stop_after_fade = ctl.stop_after_fade.load(Ordering::Relaxed);
        // Volume advances once per sample, or once per frame for spatial voices.
        let steps_per_frame = if self.spatial {
            1
        } else {
            self.sound.channels.get()
        };
        let steps_per_sec = self.sample_rate.get() as f32 * steps_per_frame as f32;
        let ramp = (ctl.fade_secs.load() * steps_per_sec).max(0.0) as u32;
        if ramp == 0 {
            self.gain = self.target;
            self.ramp_left = 0;
        } else {
            self.step = (self.target - self.gain) / ramp as f32;
            self.ramp_left = ramp;
        }
    }

    fn advance_volume(&mut self) {
        if self.ramp_left > 0 {
            self.ramp_left -= 1;
            self.gain = if self.ramp_left == 0 {
                self.target
            } else {
                self.gain + self.step
            };
        }
    }

    /// Moves the pan gains toward the slot's targets, restarting the ramp when they changed.
    fn advance_pan(&mut self) {
        let ctl = &self.controls.voices[self.slot];
        let target = [ctl.pan_left.load(), ctl.pan_right.load()];
        if target != self.pan_target {
            let frames = (self.sample_rate.get() as f32 * PAN_SMOOTHING_SECS).max(1.0) as u32;
            self.pan_target = target;
            self.pan_step = [
                (target[0] - self.pan[0]) / frames as f32,
                (target[1] - self.pan[1]) / frames as f32,
            ];
            self.pan_ramp_left = frames;
        }
        if self.pan_ramp_left > 0 {
            self.pan_ramp_left -= 1;
            self.pan = if self.pan_ramp_left == 0 {
                self.pan_target
            } else {
                [
                    self.pan[0] + self.pan_step[0],
                    self.pan[1] + self.pan_step[1],
                ]
            };
        }
    }

    /// The next stereo frame of a spatial voice: the sound mixed to mono, then panned.
    fn next_spatial_frame(&mut self) -> Option<Sample> {
        let channels = self.sound.channels.get() as usize;
        if self.position + channels > self.sound.samples.len() {
            if !self.looped || self.sound.samples.len() < channels {
                return None;
            }
            self.position = 0;
        }
        let frame = &self.sound.samples[self.position..self.position + channels];
        let mono = frame.iter().sum::<Sample>() / channels as Sample;
        self.position += channels;
        self.advance_volume();
        self.advance_pan();
        let gain = self.gain * self.controls.master.load();
        self.pending_right = Some(mono * (gain * self.pan[1]) as Sample);
        Some(mono * (gain * self.pan[0]) as Sample)
    }
}

impl Iterator for VoiceSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        if let Some(right) = self.pending_right.take() {
            return Some(right);
        }
        let ctl = self.ctl();
        if ctl.stopped.load(Ordering::Relaxed) {
            return None;
        }
        let generation = ctl.generation.load(Ordering::Acquire);
        let paused = ctl.paused.load(Ordering::Relaxed);
        if generation != self.generation {
            self.generation = generation;
            self.start_ramp();
        }
        if self.ramp_left == 0 && self.stop_after_fade {
            return None;
        }
        if paused {
            return Some(0.0);
        }
        if self.spatial {
            return self.next_spatial_frame();
        }
        if self.position >= self.sound.samples.len() {
            if !self.looped || self.sound.samples.is_empty() {
                return None;
            }
            self.position = 0;
        }
        let sample = self.sound.samples[self.position];
        self.position += 1;
        self.advance_volume();
        Some(sample * (self.gain * self.controls.master.load()) as Sample)
    }
}

impl Source for VoiceSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        if self.spatial {
            NonZero::new(2).unwrap()
        } else {
            self.sound.channels
        }
    }

    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

impl Drop for VoiceSource {
    fn drop(&mut self) {
        // Hands the slot back: the game thread may reuse it from now on.
        self.ctl().finished.store(true, Ordering::Release);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use cgmath::Vector3;

    pub(in crate::audio) fn sound(samples: Vec<Sample>, channels: u16, rate: u32) -> Sound {
        Sound {
            samples: samples.into(),
            channels: NonZero::new(channels).unwrap(),
            sample_rate: NonZero::new(rate).unwrap(),
        }
    }

    /// A source for slot 0 that is not added to the mixer, so tests pull its samples.
    fn source(sound: Sound, settings: PlaySettings) -> (VoiceSource, Output, Voice) {
        let (output, _mix) = Output::detached();
        let source = output.source(0, &sound, settings, &ListenerPose::default());
        (
            source,
            output,
            Voice {
                slot: 0,
                emitter: settings.spatial,
            },
        )
    }

    /// 16-bit PCM mono wav with the given samples.
    fn wav(samples: &[i16], rate: u32) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn decodes_wav() {
        let sound = Sound::decode_sync(wav(&[0, 16384, -16384, 0], 8000)).unwrap();
        assert_eq!(sound.channels.get(), 1);
        assert_eq!(sound.sample_rate.get(), 8000);
        assert_eq!(sound.samples.len(), 4);
        assert!((sound.samples[1] - 0.5).abs() < 0.01);
        assert!((sound.duration().as_secs_f64() - 0.0005).abs() < 1e-9);
    }

    #[test]
    fn decoder_works_without_runtime_or_device() {
        let sound = futures::executor::block_on(Decoder.decode(wav(&[0, 16384], 8000))).unwrap();
        assert_eq!(sound.samples.len(), 2);
    }

    #[test]
    fn rejects_garbage() {
        assert!(Sound::decode_sync(vec![1, 2, 3, 4]).is_err());
    }

    #[test]
    fn plays_once_with_volume() {
        let settings = PlaySettings {
            volume: 0.5,
            ..Default::default()
        };
        let (source, output, voice) = source(sound(vec![1.0; 4], 1, 10), settings);
        assert!(!output.is_finished(&voice));
        let out: Vec<_> = source.collect();
        assert_eq!(out, vec![0.5; 4]);
        assert!(output.is_finished(&voice));
    }

    #[test]
    fn loops() {
        let settings = PlaySettings {
            looped: true,
            ..Default::default()
        };
        let (source, output, voice) = source(sound(vec![1.0, 2.0], 1, 10), settings);
        let out: Vec<_> = source.take(5).collect();
        assert_eq!(out, vec![1.0, 2.0, 1.0, 2.0, 1.0]);
        assert!(
            output.is_finished(&voice),
            "dropping the source frees the slot"
        );
    }

    #[test]
    fn fades_in() {
        let settings = PlaySettings {
            fade_in: Some(Duration::from_millis(400)),
            ..Default::default()
        };
        let (source, _output, _voice) = source(sound(vec![1.0; 6], 1, 10), settings);
        let out: Vec<_> = source.collect();
        assert_eq!(out, vec![0.25, 0.5, 0.75, 1.0, 1.0, 1.0]);
    }

    #[test]
    fn fade_out_stops() {
        let settings = PlaySettings {
            looped: true,
            ..Default::default()
        };
        let (mut source, output, mut voice) = source(sound(vec![1.0], 1, 10), settings);
        assert_eq!(source.next(), Some(1.0));
        output.fade_out(&mut voice, Duration::from_millis(200));
        let out: Vec<_> = source.collect();
        assert_eq!(out, vec![0.5, 0.0]);
    }

    #[test]
    fn pause_resume_and_stop() {
        let (mut source, output, mut voice) =
            source(sound(vec![1.0, 2.0, 3.0], 1, 10), PlaySettings::default());
        assert_eq!(source.next(), Some(1.0));
        output.pause(&mut voice);
        assert_eq!(source.next(), Some(0.0));
        output.resume(&mut voice);
        assert_eq!(source.next(), Some(2.0));
        output.stop(&mut voice);
        assert_eq!(source.next(), None);
    }

    #[test]
    fn reused_slot_starts_clean() {
        let (mut source, output, mut voice) =
            source(sound(vec![1.0], 1, 10), PlaySettings::default());
        output.fade_to(&mut voice, 0.1, Duration::ZERO);
        output.pause(&mut voice);
        assert_eq!(source.next(), Some(0.0));
        drop(source);
        assert!(output.is_finished(&voice));

        let mut source = output.source(
            0,
            &sound(vec![1.0], 1, 10),
            PlaySettings::default(),
            &ListenerPose::default(),
        );
        assert!(!output.is_finished(&voice));
        assert_eq!(
            source.next(),
            Some(1.0),
            "no pause or volume left over from the old voice"
        );
    }

    #[test]
    fn speed_changes_reported_rate() {
        let settings = PlaySettings {
            speed: 2.0,
            ..Default::default()
        };
        let (source, _output, _voice) = source(sound(vec![0.0], 1, 22050), settings);
        assert_eq!(source.sample_rate().get(), 44100);
    }

    fn spatial_at(x: f32) -> PlaySettings {
        PlaySettings {
            spatial: Some(Emitter::at((x, 0.0, 0.0))),
            ..Default::default()
        }
    }

    fn close(a: Sample, b: Sample) {
        assert!((a - b).abs() < 1e-4, "{a} != {b}");
    }

    #[test]
    fn spatial_voice_pans_a_mono_sound_into_stereo() {
        // The default listener looks down -Z, so +X is to the right.
        let (mut source, _output, _voice) = source(sound(vec![1.0, 1.0], 1, 10), spatial_at(1.0));
        assert_eq!(source.channels().get(), 2);
        let frames: Vec<_> = source.by_ref().take(4).collect();
        close(frames[0], 0.0);
        close(frames[1], 1.0);
        close(frames[2], 0.0);
        close(frames[3], 1.0);
        assert_eq!(source.next(), None);
    }

    #[test]
    fn spatial_voice_mixes_stereo_down_to_mono() {
        let (source, _output, _voice) =
            source(sound(vec![1.0, 0.0, 0.5, 0.5], 2, 10), spatial_at(1.0));
        let out: Vec<_> = source.collect();
        assert_eq!(out.len(), 4, "two stereo frames stay two frames");
        close(out[1], 0.5);
        close(out[3], 0.5);
    }

    #[test]
    fn moving_the_emitter_ramps_the_pan_instead_of_jumping() {
        let settings = PlaySettings {
            looped: true,
            ..spatial_at(1.0)
        };
        let (mut source, output, mut voice) = source(sound(vec![1.0], 1, 1000), settings);
        close(source.next().unwrap(), 0.0);
        close(source.next().unwrap(), 1.0);
        output.set_position(
            &mut voice,
            Point3::new(-1.0, 0.0, 0.0),
            &ListenerPose::default(),
        );
        let first_left = source.next().unwrap();
        let _ = source.next();
        assert!(
            first_left > 0.0 && first_left < 0.5,
            "starts moving: {first_left}"
        );
        // 10 ms at 1000 Hz: settled after 10 frames.
        let frames: Vec<_> = source.by_ref().take(20).collect();
        close(frames[18], 1.0);
        close(frames[19], 0.0);
    }

    #[test]
    fn listener_changes_reach_spatial_voices_only() {
        let (output, _mix) = Output::detached_with(2);
        let pose = ListenerPose::default();
        let spatial = output
            .play(0, &sound(vec![1.0], 1, 10), spatial_at(1.0), &pose)
            .unwrap();
        let flat = output
            .play(1, &sound(vec![1.0], 1, 10), PlaySettings::default(), &pose)
            .unwrap();
        let behind = ListenerPose {
            forward: Vector3::unit_z(),
            ..pose
        };
        output.respatialize(&spatial, &behind);
        output.respatialize(&flat, &behind);
        // Facing +Z, the emitter at +X is on the left.
        close(output.controls.voices[0].pan_left.load(), 1.0);
        close(output.controls.voices[0].pan_right.load(), 0.0);
        assert_eq!(
            output.controls.voices[1].pan_left.load(),
            1.0,
            "flat voices are untouched"
        );
    }

    #[test]
    fn pausing_a_spatial_voice_keeps_left_and_right_aligned() {
        let settings = PlaySettings {
            looped: true,
            ..spatial_at(1.0)
        };
        let (mut source, output, mut voice) = source(sound(vec![1.0], 1, 10), settings);
        close(source.next().unwrap(), 0.0);
        output.pause(&mut voice);
        close(source.next().unwrap(), 1.0); // the frame's right sample still comes out
        assert_eq!(source.next(), Some(0.0));
        assert_eq!(source.next(), Some(0.0));
        output.resume(&mut voice);
        close(source.next().unwrap(), 0.0);
        close(source.next().unwrap(), 1.0);
    }
}
