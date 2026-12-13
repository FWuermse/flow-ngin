//! Web backend: the browser's Web Audio nodes. The browser decodes the files
//! (`decodeAudioData`) and mixes, ramps and plays them on its own audio
//! thread:
//!
//! `AudioBufferSourceNode → GainNode (per voice) → GainNode (master) → destination`
//!
//! Spatial voices get a `PannerNode` after their gain node, set to the same
//! normalized parameters native uses, with its input forced to mono so stereo
//! files are panned like on native. The listener is the context's
//! `AudioListener`.
//!
//! Whether a voice has finished is derived from the context clock, so no
//! `onended` callbacks (and no state shared with them) are needed.

use std::time::Duration;

use anyhow::anyhow;
use cgmath::Point3;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::Closure;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AudioBuffer, AudioBufferSourceNode, AudioContext, AudioContextState, AudioNode,
    AudioScheduledSourceNode, ChannelCountMode, DistanceModelType, GainNode, PannerNode,
    PanningModelType,
};

use super::PlaySettings;
use super::spatial::{DistanceModel, Emitter, ListenerPose, PanningModel};

/// Time constant of a spatial voice's movement to a new position, in seconds.
const MOVE_SMOOTHING: f64 = 0.01;

/// Events that count as a user gesture for the browser's autoplay policy.
const UNLOCK_EVENTS: [&str; 4] = ["pointerdown", "keydown", "touchend", "mousedown"];

fn js_err(err: wasm_bindgen::JsValue) -> anyhow::Error {
    anyhow!("{err:?}")
}

/// Decodes sound files with the output's `AudioContext`, so the buffers
/// match its sample rate. Browsers limit how many contexts a page may create,
/// so decoding does not get its own.
#[derive(Debug, Clone, Default)]
pub struct Decoder {
    context: Option<AudioContext>,
}

impl Decoder {
    /// Decodes any format the browser supports (wav, mp3, ogg except on older
    /// Safari, flac, …).
    pub async fn decode(&self, bytes: Vec<u8>) -> anyhow::Result<Sound> {
        let context = self
            .context
            .as_ref()
            .ok_or_else(|| anyhow!("Web Audio is not available"))?;
        let array = js_sys::Uint8Array::from(bytes.as_slice());
        let promise = context.decode_audio_data(&array.buffer()).map_err(js_err)?;
        let buffer = JsFuture::from(promise)
            .await
            .map_err(js_err)?
            .dyn_into::<AudioBuffer>()
            .map_err(js_err)?;
        Ok(Sound { buffer })
    }
}

pub(super) fn decoder(output: Option<&Output>) -> Decoder {
    Decoder {
        context: output.map(|output| output.context.clone()),
    }
}

/// A decoded sound. Cheap to clone, the browser-side buffer is shared.
#[derive(Clone)]
pub struct Sound {
    buffer: AudioBuffer,
}

impl Sound {
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.buffer.duration())
    }
}

impl std::fmt::Debug for Sound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sound")
            .field("channels", &self.buffer.number_of_channels())
            .field("sample_rate", &self.buffer.sample_rate())
            .field("duration", &self.duration())
            .finish()
    }
}

pub(super) fn open() -> anyhow::Result<Output> {
    let context = AudioContext::new().map_err(js_err)?;
    let master = context.create_gain().map_err(js_err)?;
    master
        .connect_with_audio_node(&context.destination())
        .map_err(js_err)?;

    let unlock = {
        let context = context.clone();
        Closure::<dyn FnMut()>::new(move || {
            if context.state() != AudioContextState::Running {
                let _ = context.resume();
            }
        })
    };
    let window = web_sys::window().ok_or_else(|| anyhow!("no window"))?;
    for event in UNLOCK_EVENTS {
        // Capture phase, so the gesture is seen even if the page stops propagation.
        window
            .add_event_listener_with_callback_and_bool(event, unlock.as_ref().unchecked_ref(), true)
            .map_err(js_err)?;
    }

    Ok(Output {
        context,
        master,
        unlock,
    })
}

pub(super) struct Output {
    context: AudioContext,
    master: GainNode,
    /// Resumes the suspended context on the first user gesture.
    unlock: Closure<dyn FnMut()>,
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Some(window) = web_sys::window() {
            for event in UNLOCK_EVENTS {
                let _ = window.remove_event_listener_with_callback_and_bool(
                    event,
                    self.unlock.as_ref().unchecked_ref(),
                    true,
                );
            }
        }
    }
}

pub(super) struct Voice {
    buffer: AudioBuffer,
    gain: GainNode,
    /// Between `gain` and the master gain for spatial voices.
    panner: Option<PannerNode>,
    source: Option<AudioBufferSourceNode>,
    looped: bool,
    speed: f32,
    /// Context time at which the current source node started.
    started_at: f64,
    /// Buffer position (seconds) the current source node started from.
    offset: f64,
    /// Context time at which playback stops: the buffer's end, or the end of
    /// a fade-out. `None` while looping.
    ends_at: Option<f64>,
    paused: bool,
    stopped: bool,
}

impl Output {
    pub(super) fn is_unlocked(&self) -> bool {
        self.context.state() == AudioContextState::Running
    }

    /// The listener lives in the `AudioContext`, so `_pose` is only used by native.
    pub(super) fn play(
        &self,
        _slot: usize,
        sound: &Sound,
        settings: PlaySettings,
        _pose: &ListenerPose,
    ) -> Option<Voice> {
        self.voice(sound, settings)
            .inspect_err(|err| log::error!("Failed to start sound: {err:#}"))
            .ok()
    }

    fn panner(&self, emitter: &Emitter) -> anyhow::Result<PannerNode> {
        let e = emitter.normalized();
        let panner = self.context.create_panner().map_err(js_err)?;
        panner.set_panning_model(match e.panning {
            PanningModel::EqualPower => PanningModelType::Equalpower,
            PanningModel::Hrtf => PanningModelType::Hrtf,
        });
        panner.set_distance_model(match e.distance_model {
            DistanceModel::Linear => DistanceModelType::Linear,
            DistanceModel::Inverse => DistanceModelType::Inverse,
            DistanceModel::Exponential => DistanceModelType::Exponential,
        });
        panner.set_ref_distance(e.ref_distance as f64);
        panner.set_max_distance(e.max_distance as f64);
        panner.set_rolloff_factor(e.rolloff as f64);
        // Pan the mono mix, like native does.
        panner.set_channel_count(1);
        panner.set_channel_count_mode(ChannelCountMode::Explicit);
        panner.position_x().set_value(e.position.x);
        panner.position_y().set_value(e.position.y);
        panner.position_z().set_value(e.position.z);
        panner
            .connect_with_audio_node(&self.master)
            .map_err(js_err)?;
        Ok(panner)
    }

    fn voice(&self, sound: &Sound, settings: PlaySettings) -> anyhow::Result<Voice> {
        let gain = self.context.create_gain().map_err(js_err)?;
        let panner = settings
            .spatial
            .as_ref()
            .map(|e| self.panner(e))
            .transpose()?;
        let next: &AudioNode = match &panner {
            Some(panner) => panner,
            None => &self.master,
        };
        if let Err(err) = gain.connect_with_audio_node(next) {
            if let Some(panner) = &panner {
                let _ = panner.disconnect();
            }
            return Err(js_err(err));
        }
        let now = self.context.current_time();
        let param = gain.gain();
        match settings.fade_in {
            Some(fade) => {
                param.set_value_at_time(0.0, now).map_err(js_err)?;
                param
                    .linear_ramp_to_value_at_time(settings.volume, now + fade.as_secs_f64())
                    .map_err(js_err)?;
            }
            None => {
                param
                    .set_value_at_time(settings.volume, now)
                    .map_err(js_err)?;
            }
        }
        let mut voice = Voice {
            buffer: sound.buffer.clone(),
            gain,
            panner,
            source: None,
            looped: settings.looped,
            speed: if settings.speed.is_finite() && settings.speed > 0.0 {
                settings.speed
            } else {
                1.0
            },
            started_at: now,
            offset: 0.0,
            ends_at: None,
            paused: false,
            stopped: false,
        };
        if let Err(err) = self.start_source(&mut voice) {
            self.stop(&mut voice);
            return Err(err);
        }
        Ok(voice)
    }

    /// `AudioBufferSourceNode`s are single-use, so every start/resume creates one.
    fn start_source(&self, voice: &mut Voice) -> anyhow::Result<()> {
        let source = self.context.create_buffer_source().map_err(js_err)?;
        source.set_buffer(Some(&voice.buffer));
        source.set_loop(voice.looped);
        source.playback_rate().set_value(voice.speed);
        source
            .connect_with_audio_node(&voice.gain)
            .map_err(js_err)?;
        source
            .start_with_when_and_grain_offset(0.0, voice.offset)
            .map_err(js_err)?;
        let now = self.context.current_time();
        voice.started_at = now;
        voice.ends_at = (!voice.looped)
            .then(|| now + (voice.buffer.duration() - voice.offset).max(0.0) / voice.speed as f64);
        voice.source = Some(source);
        Ok(())
    }

    /// Buffer position (seconds) the voice is currently playing.
    fn position(&self, voice: &Voice) -> f64 {
        let elapsed = (self.context.current_time() - voice.started_at).max(0.0);
        let position = voice.offset + elapsed * voice.speed as f64;
        let duration = voice.buffer.duration();
        if voice.looped && duration > 0.0 {
            position % duration
        } else {
            position.min(duration)
        }
    }

    pub(super) fn fade_to(&self, voice: &mut Voice, volume: f32, duration: Duration) {
        let now = self.context.current_time();
        let param = voice.gain.gain();
        let current = param.value();
        let _ = param.cancel_scheduled_values(now);
        if duration.is_zero() {
            let _ = param.set_value_at_time(volume, now);
        } else {
            let _ = param.set_value_at_time(current, now);
            let _ = param.linear_ramp_to_value_at_time(volume, now + duration.as_secs_f64());
        }
    }

    pub(super) fn fade_out(&self, voice: &mut Voice, duration: Duration) {
        if voice.paused || duration.is_zero() {
            self.stop(voice);
            return;
        }
        self.fade_to(voice, 0.0, duration);
        let end = self.context.current_time() + duration.as_secs_f64();
        voice.ends_at = Some(voice.ends_at.map_or(end, |ends_at| ends_at.min(end)));
        if let Some(source) = &voice.source {
            let _ = AudioScheduledSourceNode::stop_with_when(source, end);
        }
    }

    pub(super) fn stop(&self, voice: &mut Voice) {
        voice.stopped = true;
        if let Some(source) = voice.source.take() {
            let _ = AudioScheduledSourceNode::stop(&source);
        }
        let _ = voice.gain.disconnect();
        if let Some(panner) = &voice.panner {
            let _ = panner.disconnect();
        }
    }

    pub(super) fn pause(&self, voice: &mut Voice) {
        if voice.paused || self.is_finished(voice) {
            return;
        }
        voice.offset = self.position(voice);
        if let Some(source) = voice.source.take() {
            let _ = AudioScheduledSourceNode::stop(&source);
        }
        voice.paused = true;
    }

    pub(super) fn resume(&self, voice: &mut Voice) {
        if !voice.paused || voice.stopped {
            return;
        }
        voice.paused = false;
        if let Err(err) = self.start_source(voice) {
            log::error!("Failed to resume sound: {err:#}");
            self.stop(voice);
        }
    }

    pub(super) fn is_finished(&self, voice: &Voice) -> bool {
        voice.stopped
            || (!voice.paused
                && voice
                    .ends_at
                    .is_some_and(|ends_at| self.context.current_time() >= ends_at))
    }

    /// Detaches a finished voice from the graph when its slot is reused.
    pub(super) fn release(&self, mut voice: Voice) {
        self.stop(&mut voice);
    }

    pub(super) fn set_listener(&self, pose: &ListenerPose) {
        let listener = self.context.listener();
        let (p, f, u) = (pose.position, pose.forward, pose.up);
        listener.set_position(p.x as f64, p.y as f64, p.z as f64);
        listener.set_orientation(
            f.x as f64, f.y as f64, f.z as f64, u.x as f64, u.y as f64, u.z as f64,
        );
    }

    /// Moves a spatial voice smoothly.
    pub(super) fn set_position(
        &self,
        voice: &mut Voice,
        position: Point3<f32>,
        _pose: &ListenerPose,
    ) {
        let Some(panner) = &voice.panner else { return };
        let now = self.context.current_time();
        let _ = panner
            .position_x()
            .set_target_at_time(position.x, now, MOVE_SMOOTHING);
        let _ = panner
            .position_y()
            .set_target_at_time(position.y, now, MOVE_SMOOTHING);
        let _ = panner
            .position_z()
            .set_target_at_time(position.z, now, MOVE_SMOOTHING);
    }

    /// The browser recomputes panning itself when the listener moves.
    pub(super) fn respatialize(&self, _voice: &Voice, _pose: &ListenerPose) {}

    pub(super) fn set_master_volume(&self, volume: f32) {
        let now = self.context.current_time();
        let gain = self.master.gain();
        let _ = gain.cancel_scheduled_values(now);
        let _ = gain.set_value_at_time(volume, now);
    }
}
