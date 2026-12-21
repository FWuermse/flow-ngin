//! Sound playback.
//!
//! Enabled with the `audio` feature. Like other side effects, sounds are
//! requested by returning an [`Out`](crate::flow::Out) from a flow hook; the
//! engine applies it with `&mut Context`:
//!
//! ```ignore
//! const MUSIC: SoundId = SoundId(1);
//!
//! // The file is loaded from `assets/` and cached on first use
//! Out::play("sfx/swing.ogg")
//!
//! // sounds to control later get an id chosen by the caller (like `PickId`)
//! Out::Audio(AudioCmd::Play {
//!     path: "music.ogg".into(),
//!     id: Some(MUSIC),
//!     settings: PlaySettings { volume: 0.5, looped: true, ..Default::default() },
//! })
//! Out::Audio(AudioCmd::FadeOut { id: MUSIC, duration: Duration::from_secs(1) })
//!
//! // reading is possible from every hook
//! if ctx.audio.is_finished(MUSIC) { … }
//! ```
//!
//! Sounds requested through `Out::Load`/`Out::LoadBatch` (wav, ogg, mp3,
//! flac) arrive as [`AssetSource::Sound`](crate::resources::AssetSource) and
//! are put into the same cache, so a later `Play` with that path starts
//! instantly. Custom loaders decode with the [`Decoder`] in
//! `InitContext::audio`.
//!
//! [`Audio`] keeps every sound in a table of at most [`MAX_VOICES`] slots.
//! Starting a sound with an id that is still in use stops the previous one.
//!
//! Spatial sounds get an [`Emitter`] in their settings: they get quieter with
//! distance and pan relative to the [`Listener`], which follows the camera
//! unless set with `AudioCmd::SetListener`:
//!
//! ```ignore
//! Out::Audio(AudioCmd::Play {
//!     path: "campfire.ogg".into(),
//!     id: Some(FIRE),
//!     settings: PlaySettings { looped: true, spatial: Some(Emitter::at((4.0, 0.0, -2.0))), ..Default::default() },
//! })
//! Out::Audio(AudioCmd::SetPosition { id: FIRE, position: (5.0, 0.0, -2.0).into() })
//! ```
//!
//! Backends: native playback uses rodio's mixer and decoder; the web backend
//! uses the browser's Web Audio nodes (`decodeAudioData`, `GainNode`, …), so
//! mixing and fades run on the browser's audio thread. Browsers keep audio
//! suspended until the first user gesture; the web backend resumes it on the
//! first click, key press or touch. Sounds started earlier begin playing then.

use std::collections::HashMap;
use std::time::Duration;

use cgmath::{Point3, Vector3};

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
use native as backend;

#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(target_arch = "wasm32")]
use web as backend;

mod spatial;

pub use backend::{Decoder, Sound};
use spatial::ListenerPose;
pub use spatial::{DistanceModel, Emitter, Listener, PanningModel};

/// Maximum number of sounds playing (or waiting for their file) at once.
/// Further sounds are dropped with a warning until one ends.
pub const MAX_VOICES: usize = 128;

/// Names a sound so later commands can control it. Chosen by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SoundId(pub u32);

/// How a sound starts playing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaySettings {
    /// Linear gain, `1.0` is the file's original loudness.
    pub volume: f32,
    /// Immutable playback speed (also shifts the pitch)
    pub speed: f32,
    pub looped: bool,
    pub fade_in: Option<Duration>,
    /// Plays the sound at a position in the world.
    pub spatial: Option<Emitter>,
}

impl Default for PlaySettings {
    fn default() -> Self {
        Self {
            volume: 1.0,
            speed: 1.0,
            looped: false,
            fade_in: None,
            spatial: None,
        }
    }
}

/// An audio command, returned from a flow hook as `Out::Audio`.
///
/// Commands naming a [`SoundId`] that is not playing do nothing.
#[derive(Debug, Clone)]
pub enum AudioCmd {
    /// Plays the file at `path` (relative to `assets/`), loading and caching
    /// it on first use. Commands for `id` that arrive while the file loads
    /// are applied once it starts.
    Play {
        path: String,
        id: Option<SoundId>,
        settings: PlaySettings,
    },
    /// Plays an already loaded sound (e.g. from `AssetSource::Sound`).
    PlaySound {
        sound: Sound,
        id: Option<SoundId>,
        settings: PlaySettings,
    },
    /// Loads `path` into the cache without playing it.
    Preload(String),
    /// Ramps the volume linearly to `volume` over `duration` (zero: immediately).
    FadeTo {
        id: SoundId,
        volume: f32,
        duration: Duration,
    },
    /// Ramps down to silence over `duration`, then stops.
    FadeOut {
        id: SoundId,
        duration: Duration,
    },
    Stop(SoundId),
    Pause(SoundId),
    Resume(SoundId),
    StopAll,
    SetMasterVolume(f32),
    /// Moves a spatial sound
    SetPosition {
        id: SoundId,
        position: Point3<f32>,
    },
    /// Where spatial sounds are heard from (camera pos by default).
    SetListener(Listener),
}

impl AudioCmd {
    /// Plays `path` once at full volume.
    pub fn play(path: impl Into<String>) -> Self {
        Self::Play {
            path: path.into(),
            id: None,
            settings: PlaySettings::default(),
        }
    }
}

/// The engine's audio output, available as `ctx.audio` for queries.
/// Commands are sent as `Out::Audio`.
///
/// When no output device is available (e.g. headless CI) every command is a
/// no-op; see [`Audio::is_available`].
pub struct Audio {
    voices: Option<Voices>,
    cache: HashMap<String, CacheEntry>,
    master_volume: f32,
    listener: Listener,
    pose: ListenerPose,
}

enum CacheEntry {
    /// The slots waiting for this file.
    Loading(Vec<SlotRef>),
    Ready(Sound),
    Failed,
}

impl Audio {
    pub(crate) fn new() -> Self {
        let output = backend::open()
            .inspect_err(|err| log::warn!("Audio output unavailable, sounds are disabled: {err:#}"))
            .ok();
        Self::with_output(output)
    }

    fn with_output(output: Option<backend::Output>) -> Self {
        Self {
            voices: output.map(|output| Voices {
                output,
                slots: Vec::new(),
            }),
            cache: HashMap::new(),
            master_volume: 1.0,
            listener: Listener::default(),
            pose: ListenerPose::default(),
        }
    }

    /// `false` when no audio output could be opened
    pub fn is_available(&self) -> bool {
        self.voices.is_some()
    }

    /// `false` on the web until the first user gesture resumed the audio
    /// context. Sounds played before that start once it is unlocked.
    pub fn is_unlocked(&self) -> bool {
        self.voices
            .as_ref()
            .is_some_and(|voices| voices.output.is_unlocked())
    }

    /// `true` unless a sound with this id is playing, paused or loading.
    pub fn is_finished(&self, id: SoundId) -> bool {
        self.voices
            .as_ref()
            .is_none_or(|voices| voices.is_finished(id))
    }

    pub fn master_volume(&self) -> f32 {
        self.master_volume
    }

    pub fn listener(&self) -> Listener {
        self.listener
    }

    /// Decodes sound files for custom loaders.
    pub fn decoder(&self) -> Decoder {
        backend::decoder(self.voices.as_ref().map(|voices| &voices.output))
    }

    /// Applies `cmd`. Returns the path the engine has to load, if any.
    pub(crate) fn apply(&mut self, cmd: AudioCmd) -> Option<String> {
        let voices = self.voices.as_mut()?;
        let pose = self.pose;
        match cmd {
            AudioCmd::Play { path, id, settings } => {
                if let Some(id) = id {
                    voices.stop(id);
                }
                match self.cache.get_mut(&path) {
                    Some(CacheEntry::Ready(sound)) => voices.start(sound, id, settings, &pose),
                    Some(CacheEntry::Failed) => {}
                    Some(CacheEntry::Loading(waiting)) => {
                        waiting.extend(voices.reserve(id, settings))
                    }
                    None => {
                        let waiting = voices.reserve(id, settings).into_iter().collect();
                        self.cache
                            .insert(path.clone(), CacheEntry::Loading(waiting));
                        return Some(path);
                    }
                }
            }
            AudioCmd::PlaySound {
                sound,
                id,
                settings,
            } => {
                if let Some(id) = id {
                    voices.stop(id);
                }
                voices.start(&sound, id, settings, &pose);
            }
            AudioCmd::Preload(path) => {
                if !self.cache.contains_key(&path) {
                    self.cache
                        .insert(path.clone(), CacheEntry::Loading(Vec::new()));
                    return Some(path);
                }
            }
            AudioCmd::FadeTo {
                id,
                volume,
                duration,
            } => voices.command(id, |output, state| match state {
                SlotState::Pending { settings, .. } => settings.volume = volume,
                SlotState::Playing(voice) => output.fade_to(voice, volume, duration),
                SlotState::Free => {}
            }),
            AudioCmd::FadeOut { id, duration } => voices.command(id, |output, state| match state {
                SlotState::Pending { .. } => *state = SlotState::Free,
                SlotState::Playing(voice) => output.fade_out(voice, duration),
                SlotState::Free => {}
            }),
            AudioCmd::Stop(id) => voices.stop(id),
            AudioCmd::Pause(id) => voices.command(id, |output, state| match state {
                SlotState::Pending { paused, .. } => *paused = true,
                SlotState::Playing(voice) => output.pause(voice),
                SlotState::Free => {}
            }),
            AudioCmd::Resume(id) => voices.command(id, |output, state| match state {
                SlotState::Pending { paused, .. } => *paused = false,
                SlotState::Playing(voice) => output.resume(voice),
                SlotState::Free => {}
            }),
            AudioCmd::StopAll => voices.stop_all(),
            AudioCmd::SetMasterVolume(volume) => {
                self.master_volume = volume;
                voices.output.set_master_volume(volume);
            }
            AudioCmd::SetPosition { id, position } if spatial::is_finite(position) => voices
                .command(id, |output, state| match state {
                    SlotState::Pending { settings, .. } => {
                        if let Some(emitter) = &mut settings.spatial {
                            emitter.position = position;
                        }
                    }
                    SlotState::Playing(voice) => output.set_position(voice, position, &pose),
                    SlotState::Free => {}
                }),
            AudioCmd::SetPosition { .. } => {}
            AudioCmd::SetListener(listener) => {
                self.listener = listener;
                if let Listener::Fixed {
                    position,
                    forward,
                    up,
                } = listener
                {
                    self.pose = ListenerPose {
                        position,
                        forward,
                        up,
                    };
                    voices.set_listener(&self.pose);
                }
            }
        }
        None
    }

    /// Moves the listener with the camera, unless a fixed listener is set.
    /// Called by the engine every frame.
    pub(crate) fn follow_camera(
        &mut self,
        position: Point3<f32>,
        forward: Vector3<f32>,
        up: Vector3<f32>,
    ) {
        let pose = ListenerPose {
            position,
            forward,
            up,
        };
        if self.listener != Listener::Camera || pose == self.pose {
            return;
        }
        self.pose = pose;
        if let Some(voices) = &mut self.voices {
            voices.set_listener(&pose);
        }
    }

    /// Puts a sound loaded through the asset pipeline into the path cache and
    /// starts sounds that were waiting for it.
    pub(crate) fn insert_cached(&mut self, path: &str, sound: &Sound) {
        self.finish_load(path, Some(sound.clone()));
    }

    /// Delivers the result of a load returned by [`Audio::apply`] (`None` when it failed).
    pub(crate) fn finish_load(&mut self, path: &str, sound: Option<Sound>) {
        let entry = match &sound {
            Some(sound) => CacheEntry::Ready(sound.clone()),
            // A failed duplicate request must not evict a loaded sound.
            None if matches!(self.cache.get(path), Some(CacheEntry::Ready(_))) => return,
            None => CacheEntry::Failed,
        };
        let previous = self.cache.insert(path.to_owned(), entry);
        if let (Some(voices), Some(CacheEntry::Loading(waiting))) = (&mut self.voices, previous) {
            voices.start_waiting(waiting, sound.as_ref(), &self.pose);
        }
    }
}

impl std::fmt::Debug for Audio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Audio")
            .field("available", &self.is_available())
            .field("master_volume", &self.master_volume)
            .finish_non_exhaustive()
    }
}

/// Refers to a slot as it was when the reference was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SlotRef {
    index: usize,
    generation: u32,
}

struct Slot {
    /// Bumped whenever the slot is freed, invalidating older `SlotRef`s.
    generation: u32,
    id: Option<SoundId>,
    state: SlotState,
}

enum SlotState {
    Free,
    /// Waiting for its file to load; commands are recorded in the settings.
    Pending {
        settings: PlaySettings,
        paused: bool,
    },
    Playing(backend::Voice),
}

impl Slot {
    fn free(&mut self) {
        self.state = SlotState::Free;
        self.id = None;
        self.generation = self.generation.wrapping_add(1);
    }
}

/// The output and the sounds playing on it.
struct Voices {
    output: backend::Output,
    slots: Vec<Slot>,
}

impl Voices {
    fn find(&self, id: SoundId) -> Option<usize> {
        self.slots.iter().position(|slot| slot.id == Some(id))
    }

    fn is_finished(&self, id: SoundId) -> bool {
        match self.find(id).map(|index| &self.slots[index].state) {
            None | Some(SlotState::Free) => true,
            Some(SlotState::Pending { .. }) => false,
            Some(SlotState::Playing(voice)) => self.output.is_finished(voice),
        }
    }

    /// Applies `command` to the sound with `id`; a slot it leaves `Free` is released.
    fn command(&mut self, id: SoundId, command: impl FnOnce(&backend::Output, &mut SlotState)) {
        let Some(index) = self.find(id) else { return };
        let slot = &mut self.slots[index];
        command(&self.output, &mut slot.state);
        if matches!(slot.state, SlotState::Free) {
            slot.free();
        }
    }

    /// Stops the sound with `id` and frees the id for a new sound.
    fn stop(&mut self, id: SoundId) {
        let Some(index) = self.find(id) else { return };
        let slot = &mut self.slots[index];
        match &mut slot.state {
            SlotState::Playing(voice) => {
                self.output.stop(voice);
                // The slot is reclaimed once the backend reports the voice finished.
                slot.id = None;
            }
            _ => slot.free(),
        }
    }

    fn stop_all(&mut self) {
        for slot in &mut self.slots {
            match &mut slot.state {
                SlotState::Playing(voice) => {
                    self.output.stop(voice);
                    slot.id = None;
                }
                SlotState::Pending { .. } => slot.free(),
                SlotState::Free => {}
            }
        }
    }

    fn start(
        &mut self,
        sound: &Sound,
        id: Option<SoundId>,
        settings: PlaySettings,
        pose: &ListenerPose,
    ) {
        let Some(index) = self.allocate() else { return };
        if let Some(voice) = self.output.play(index, sound, settings, pose) {
            let slot = &mut self.slots[index];
            slot.id = id;
            slot.state = SlotState::Playing(voice);
        }
    }

    fn reserve(&mut self, id: Option<SoundId>, settings: PlaySettings) -> Option<SlotRef> {
        let index = self.allocate()?;
        let slot = &mut self.slots[index];
        slot.id = id;
        slot.state = SlotState::Pending {
            settings,
            paused: false,
        };
        Some(SlotRef {
            index,
            generation: slot.generation,
        })
    }

    /// Starts the reserved slots once their file is loaded, or frees them when it failed.
    fn start_waiting(&mut self, waiting: Vec<SlotRef>, sound: Option<&Sound>, pose: &ListenerPose) {
        for SlotRef { index, generation } in waiting {
            let slot = &mut self.slots[index];
            let SlotState::Pending { settings, paused } = slot.state else {
                continue;
            };
            if slot.generation != generation {
                continue;
            }
            match sound.and_then(|sound| self.output.play(index, sound, settings, pose)) {
                Some(mut voice) => {
                    if paused {
                        self.output.pause(&mut voice);
                    }
                    slot.state = SlotState::Playing(voice);
                }
                None => slot.free(),
            }
        }
    }

    /// Moves the listener and updates every playing spatial sound.
    fn set_listener(&mut self, pose: &ListenerPose) {
        self.output.set_listener(pose);
        for slot in &self.slots {
            if let SlotState::Playing(voice) = &slot.state {
                self.output.respatialize(voice, pose);
            }
        }
    }

    /// Finds a free slot, reclaiming one whose sound has finished.
    fn allocate(&mut self) -> Option<usize> {
        let output = &self.output;
        let reusable = self.slots.iter().position(|slot| match &slot.state {
            SlotState::Free => true,
            SlotState::Pending { .. } => false,
            SlotState::Playing(voice) => output.is_finished(voice),
        });
        if let Some(index) = reusable {
            let slot = &mut self.slots[index];
            if let SlotState::Playing(voice) = std::mem::replace(&mut slot.state, SlotState::Free) {
                output.release(voice);
                slot.free();
            }
            return Some(index);
        }
        if self.slots.len() < MAX_VOICES {
            self.slots.push(Slot {
                generation: 0,
                id: None,
                state: SlotState::Free,
            });
            return Some(self.slots.len() - 1);
        }
        log::warn!("All {MAX_VOICES} voices are in use, sound dropped");
        None
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use native::tests::sound;

    const A: SoundId = SoundId(1);
    const B: SoundId = SoundId(2);

    fn audio() -> (Audio, rodio::mixer::MixerSource) {
        let (output, mix) = native::Output::detached();
        (Audio::with_output(Some(output)), mix)
    }

    fn play(path: &str, id: SoundId) -> AudioCmd {
        AudioCmd::Play {
            path: path.into(),
            id: Some(id),
            settings: PlaySettings::default(),
        }
    }

    fn play_sound(id: SoundId, looped: bool) -> AudioCmd {
        let settings = PlaySettings {
            looped,
            ..Default::default()
        };
        AudioCmd::PlaySound {
            sound: sound(vec![1.0], 1, 10),
            id: Some(id),
            settings,
        }
    }

    #[test]
    fn without_device_everything_is_a_noop() {
        let mut audio = Audio::with_output(None);
        assert!(!audio.is_available());
        assert_eq!(audio.apply(AudioCmd::play("missing.ogg")), None);
        assert_eq!(audio.apply(AudioCmd::Preload("missing.ogg".into())), None);
        audio.apply(play_sound(A, true));
        assert!(audio.is_finished(A));
        audio.apply(AudioCmd::FadeOut {
            id: A,
            duration: Duration::from_secs(1),
        });
        audio.apply(AudioCmd::StopAll);
    }

    #[test]
    fn cached_sounds_play_immediately() {
        let (mut audio, mut mix) = audio();
        audio.insert_cached("beep.wav", &sound(vec![1.0, 1.0], 1, 10));
        let settings = PlaySettings {
            volume: 0.5,
            ..Default::default()
        };
        let load = audio.apply(AudioCmd::Play {
            path: "beep.wav".into(),
            id: Some(A),
            settings,
        });
        assert_eq!(load, None);
        assert!(!audio.is_finished(A));
        assert_eq!(mix.next(), Some(0.5));
        assert_eq!(mix.next(), Some(0.5));
        mix.next();
        assert!(audio.is_finished(A));
    }

    #[test]
    fn uncached_paths_are_loaded_once() {
        let (mut audio, _mix) = audio();
        assert_eq!(
            audio.apply(AudioCmd::play("a.wav")).as_deref(),
            Some("a.wav")
        );
        assert_eq!(audio.apply(AudioCmd::play("a.wav")), None);
        assert_eq!(audio.apply(AudioCmd::Preload("a.wav".into())), None);
        assert_eq!(
            audio.apply(AudioCmd::Preload("b.wav".into())).as_deref(),
            Some("b.wav")
        );
    }

    #[test]
    fn commands_for_loading_sounds_apply_once_loaded() {
        let (mut audio, mut mix) = audio();
        audio.apply(play("late.wav", A));
        audio.apply(play("late.wav", B));
        audio.apply(AudioCmd::FadeTo {
            id: A,
            volume: 0.25,
            duration: Duration::ZERO,
        });
        audio.apply(AudioCmd::Stop(B));
        assert!(!audio.is_finished(A));
        assert!(audio.is_finished(B));

        audio.finish_load("late.wav", Some(sound(vec![1.0], 1, 10)));
        assert!(!audio.is_finished(A));
        assert_eq!(mix.next(), Some(0.25));
    }

    #[test]
    fn failed_loads_finish_waiting_sounds() {
        let (mut audio, _mix) = audio();
        audio.apply(play("missing.wav", A));
        audio.finish_load("missing.wav", None);
        assert!(audio.is_finished(A));
        assert_eq!(
            audio.apply(play("missing.wav", A)),
            None,
            "failures are not retried"
        );
        assert!(audio.is_finished(A));

        audio.insert_cached("ok.wav", &sound(vec![1.0], 1, 10));
        audio.finish_load("ok.wav", None);
        audio.apply(play("ok.wav", B));
        assert!(
            !audio.is_finished(B),
            "a failed duplicate load keeps the cached sound"
        );
    }

    #[test]
    fn reusing_an_id_replaces_the_sound() {
        let (mut audio, mut mix) = audio();
        audio.apply(play_sound(A, true));
        assert_eq!(mix.next(), Some(1.0));
        let settings = PlaySettings {
            volume: 0.5,
            looped: true,
            ..Default::default()
        };
        audio.apply(AudioCmd::PlaySound {
            sound: sound(vec![1.0], 1, 10),
            id: Some(A),
            settings,
        });
        assert_eq!(mix.next(), Some(0.5), "only the new sound plays");
        audio.apply(AudioCmd::Stop(A));
        mix.next();
        assert!(audio.is_finished(A));
    }

    #[test]
    fn stop_all_stops_loading_and_playing() {
        let (mut audio, mut mix) = audio();
        audio.apply(play("late.wav", A));
        audio.apply(play_sound(B, true));
        audio.apply(AudioCmd::StopAll);
        mix.next();
        assert!(audio.is_finished(A));
        assert!(audio.is_finished(B));
        audio.finish_load("late.wav", Some(sound(vec![1.0], 1, 10)));
        assert_ne!(
            mix.next(),
            Some(1.0),
            "the stopped loading sound must not start"
        );
    }

    #[test]
    fn finished_slots_are_reused() {
        let (mut audio, mut mix) = audio();
        audio.apply(play_sound(A, false));
        mix.next();
        mix.next();
        assert!(audio.is_finished(A));
        audio.apply(play_sound(B, true));
        assert_eq!(audio.voices.as_ref().unwrap().slots.len(), 1);
        assert!(!audio.is_finished(B));
        audio.apply(AudioCmd::Stop(A));
        assert!(
            !audio.is_finished(B),
            "stopping a finished id leaves the new sound alone"
        );
    }

    #[test]
    fn voice_limit_drops_extra_sounds() {
        let (mut audio, _mix) = audio();
        for i in 0..MAX_VOICES as u32 {
            audio.apply(play("late.wav", SoundId(i)));
        }
        let extra = SoundId(MAX_VOICES as u32);
        audio.apply(play("late.wav", extra));
        assert!(audio.is_finished(extra));
        audio.apply(AudioCmd::Stop(SoundId(0)));
        audio.apply(play("late.wav", extra));
        assert!(!audio.is_finished(extra));
    }

    #[test]
    fn master_volume_scales_everything() {
        let (mut audio, mut mix) = audio();
        audio.apply(AudioCmd::SetMasterVolume(0.5));
        audio.apply(play_sound(A, false));
        assert_eq!(mix.next(), Some(0.5));
        assert_eq!(audio.master_volume(), 0.5);
    }

    fn stereo_audio() -> (Audio, rodio::mixer::MixerSource) {
        let (output, mix) = native::Output::detached_with(2);
        (Audio::with_output(Some(output)), mix)
    }

    fn spatial(x: f32) -> PlaySettings {
        PlaySettings {
            looped: true,
            spatial: Some(Emitter::at((x, 0.0, 0.0))),
            ..Default::default()
        }
    }

    fn frame(mix: &mut rodio::mixer::MixerSource) -> (f32, f32) {
        (mix.next().unwrap(), mix.next().unwrap())
    }

    fn close((l, r): (f32, f32), (el, er): (f32, f32)) {
        assert!(
            (l - el).abs() < 1e-4 && (r - er).abs() < 1e-4,
            "({l}, {r}) != ({el}, {er})"
        );
    }

    fn facing(forward: Vector3<f32>) -> AudioCmd {
        AudioCmd::SetListener(Listener::Fixed {
            position: Point3::new(0.0, 0.0, 0.0),
            forward,
            up: Vector3::unit_y(),
        })
    }

    #[test]
    fn spatial_sounds_pan_relative_to_the_listener() {
        let (mut audio, mut mix) = stereo_audio();
        // The default listener looks down -Z: +X is on the right.
        audio.apply(AudioCmd::PlaySound {
            sound: sound(vec![1.0], 1, 10),
            id: Some(A),
            settings: spatial(1.0),
        });
        close(frame(&mut mix), (0.0, 1.0));
        audio.apply(facing(Vector3::unit_z()));
        close(frame(&mut mix), (1.0, 0.0));
        assert!(matches!(audio.listener(), Listener::Fixed { .. }));
    }

    #[test]
    fn follow_camera_is_ignored_while_the_listener_is_fixed() {
        let (mut audio, mut mix) = stereo_audio();
        audio.apply(AudioCmd::PlaySound {
            sound: sound(vec![1.0], 1, 10),
            id: Some(A),
            settings: spatial(1.0),
        });
        audio.apply(facing(Vector3::unit_z()));
        audio.follow_camera(
            Point3::new(0.0, 0.0, 0.0),
            -Vector3::unit_z(),
            Vector3::unit_y(),
        );
        close(frame(&mut mix), (1.0, 0.0));
        audio.apply(AudioCmd::SetListener(Listener::Camera));
        audio.follow_camera(
            Point3::new(0.0, 0.0, 0.0),
            -Vector3::unit_z(),
            Vector3::unit_y(),
        );
        close(frame(&mut mix), (0.0, 1.0));
    }

    #[test]
    fn positions_set_while_loading_apply_when_the_sound_starts() {
        let (mut audio, mut mix) = stereo_audio();
        audio.apply(AudioCmd::Play {
            path: "late.wav".into(),
            id: Some(A),
            settings: spatial(1.0),
        });
        audio.apply(AudioCmd::SetPosition {
            id: A,
            position: Point3::new(-1.0, 0.0, 0.0),
        });
        audio.finish_load("late.wav", Some(sound(vec![1.0], 1, 10)));
        close(frame(&mut mix), (1.0, 0.0));
    }

    #[test]
    fn set_position_ignores_unpositioned_unknown_and_invalid_targets() {
        let (mut audio, mut mix) = stereo_audio();
        let flat = PlaySettings {
            looped: true,
            ..Default::default()
        };
        audio.apply(AudioCmd::PlaySound {
            sound: sound(vec![1.0], 1, 10),
            id: Some(A),
            settings: flat,
        });
        audio.apply(AudioCmd::PlaySound {
            sound: sound(vec![1.0], 1, 10),
            id: Some(B),
            settings: spatial(1.0),
        });
        let before = frame(&mut mix);
        audio.apply(AudioCmd::SetPosition {
            id: A,
            position: Point3::new(-5.0, 0.0, 0.0),
        });
        audio.apply(AudioCmd::SetPosition {
            id: SoundId(99),
            position: Point3::new(-5.0, 0.0, 0.0),
        });
        audio.apply(AudioCmd::SetPosition {
            id: B,
            position: Point3::new(f32::NAN, 0.0, 0.0),
        });
        assert_eq!(frame(&mut mix), before);
    }
}
