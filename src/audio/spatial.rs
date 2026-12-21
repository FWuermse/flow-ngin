//! Spatial audio: emitters, the listener, and the Web Audio panner math.
//!
//! Native computes per-channel gains with the functions here. The web backend
//! configures a `PannerNode` with the same (normalized) parameters, so both
//! platforms sound alike. The formulas follow the Web Audio specification:
//! distance models `linear`, `inverse` and `exponential`, and equal-power
//! panning of a mono signal. The engine's coordinate system matches Web Audio's:
//! right-handed, y up.

use cgmath::{Point3, Vector3};
#[cfg(not(target_arch = "wasm32"))]
use {cgmath::InnerSpace, std::f32::consts::FRAC_PI_2};

/// Where a spatial sound comes from and how it fades with distance.
/// Defaults match Web Audio's `PannerNode`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Emitter {
    pub position: Point3<f32>,
    pub distance_model: DistanceModel,
    /// Distance up to which the sound plays at full volume.
    pub ref_distance: f32,
    /// Distance at which the `Linear` model reaches its minimum. Unused by the others.
    pub max_distance: f32,
    /// How quickly the volume drops beyond `ref_distance`.
    pub rolloff: f32,
    pub panning: PanningModel,
}

impl Emitter {
    /// An emitter at `position` with Web Audio's default distance settings.
    pub fn at(position: impl Into<Point3<f32>>) -> Self {
        Self {
            position: position.into(),
            ..Self::default()
        }
    }

    /// Clamps the parameters to values both backends accept (Web Audio rejects
    /// negative distances and rolloff factors).
    pub(crate) fn normalized(&self) -> Self {
        let ref_distance = if self.ref_distance.is_finite() {
            self.ref_distance.max(1e-4)
        } else {
            1.0
        };
        Self {
            ref_distance,
            max_distance: if self.max_distance.is_finite() {
                self.max_distance.max(ref_distance)
            } else {
                10_000.0_f32.max(ref_distance)
            },
            rolloff: if self.rolloff.is_finite() {
                self.rolloff.max(0.0)
            } else {
                1.0
            },
            ..*self
        }
    }
}

impl Default for Emitter {
    fn default() -> Self {
        Self {
            position: Point3::new(0.0, 0.0, 0.0),
            distance_model: DistanceModel::default(),
            ref_distance: 1.0,
            max_distance: 10_000.0,
            rolloff: 1.0,
            panning: PanningModel::default(),
        }
    }
}

/// How the volume falls off beyond `Emitter::ref_distance`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DistanceModel {
    /// Falls linearly until `max_distance`.
    Linear,
    // `ref / (ref + rolloff * (d - ref))`, Web Audio's default.
    #[default]
    Inverse,
    // `(d / ref) ^ -rolloff`.
    Exponential,
}

/// How a spatial sound is placed between the speakers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanningModel {
    /// Equal-power panning between left and right, the same on all platforms.
    #[default]
    EqualPower,
    /// Head-related transfer function: more convincing on headphones. Web only because
    /// native uses `EqualPower`.
    Hrtf,
}

/// Where spatial sounds are heard from.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Listener {
    /// Follows the camera every frame.
    #[default]
    Camera,
    /// A fixed pose, e.g. at the player character in a third-person game.
    Fixed {
        position: Point3<f32>,
        forward: Vector3<f32>,
        up: Vector3<f32>,
    },
}

/// The listener's resolved pose.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ListenerPose {
    pub position: Point3<f32>,
    pub forward: Vector3<f32>,
    pub up: Vector3<f32>,
}

impl Default for ListenerPose {
    /// Web Audio's default listener: at the origin, looking down -Z, +Y up.
    fn default() -> Self {
        Self {
            position: Point3::new(0.0, 0.0, 0.0),
            forward: -Vector3::unit_z(),
            up: Vector3::unit_y(),
        }
    }
}

/// Volume factor at distance `d` from the listener.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn distance_gain(emitter: &Emitter, d: f32) -> f32 {
    let e = emitter.normalized();
    let (r, max, f) = (e.ref_distance, e.max_distance, e.rolloff);
    match e.distance_model {
        DistanceModel::Linear => {
            let f = f.min(1.0);
            if max == r {
                1.0 - f
            } else {
                1.0 - f * (d.clamp(r, max) - r) / (max - r)
            }
        }
        DistanceModel::Inverse => r / (r + f * (d.max(r) - r)),
        DistanceModel::Exponential => (d.max(r) / r).powf(-f),
    }
}

/// Angle of `source` around the listener in degrees: 0 ahead, +90 right,
/// -90 left, ±180 behind. Degenerate input (source at the listener, forward
/// parallel to up) counts as straight ahead.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn azimuth(listener: &ListenerPose, source: Point3<f32>) -> f32 {
    const EPSILON: f32 = 1e-12;
    let to_source = source - listener.position;
    let right = listener.forward.cross(listener.up);
    if to_source.magnitude2() < EPSILON || right.magnitude2() < EPSILON {
        return 0.0;
    }
    let to_source = to_source.normalize();
    let right = right.normalize();
    let forward = listener.forward.normalize();
    let up = right.cross(forward);
    let projected = to_source - up * to_source.dot(up);
    if projected.magnitude2() < EPSILON {
        return 0.0;
    }
    let projected = projected.normalize();
    let mut azimuth = projected.dot(right).clamp(-1.0, 1.0).acos().to_degrees();
    if projected.dot(forward) < 0.0 {
        azimuth = 360.0 - azimuth;
    }
    if azimuth <= 270.0 {
        90.0 - azimuth
    } else {
        450.0 - azimuth
    }
}

/// Left and right gains for a mono signal at `azimuth` degrees.
/// Sounds behind are mirrored to the front, as in Web Audio.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn equal_power(azimuth: f32) -> (f32, f32) {
    let mut azimuth = azimuth.clamp(-180.0, 180.0);
    if azimuth < -90.0 {
        azimuth = -180.0 - azimuth;
    } else if azimuth > 90.0 {
        azimuth = 180.0 - azimuth;
    }
    let x = (azimuth + 90.0) / 180.0;
    let angle = x * FRAC_PI_2;
    (angle.cos(), angle.sin())
}

/// Left and right gains of `emitter` as heard by `listener`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn gains(emitter: &Emitter, listener: &ListenerPose) -> (f32, f32) {
    let distance = (emitter.position - listener.position).magnitude();
    if !distance.is_finite() {
        return (0.0, 0.0);
    }
    let gain = distance_gain(emitter, distance);
    let (left, right) = equal_power(azimuth(listener, emitter.position));
    (gain * left, gain * right)
}

pub(crate) fn is_finite(p: Point3<f32>) -> bool {
    p.x.is_finite() && p.y.is_finite() && p.z.is_finite()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) {
        assert!((a - b).abs() < 1e-4, "{a} != {b}");
    }

    fn model(distance_model: DistanceModel) -> Emitter {
        Emitter {
            distance_model,
            ref_distance: 2.0,
            max_distance: 10.0,
            rolloff: 1.0,
            ..Emitter::default()
        }
    }

    #[test]
    fn inverse_distance_matches_web_audio() {
        let e = model(DistanceModel::Inverse);
        close(distance_gain(&e, 0.5), 1.0);
        close(distance_gain(&e, 2.0), 1.0);
        close(distance_gain(&e, 4.0), 2.0 / (2.0 + 2.0));
        close(distance_gain(&e, 20.0), 2.0 / (2.0 + 18.0));
    }

    #[test]
    fn linear_distance_matches_web_audio() {
        let e = model(DistanceModel::Linear);
        close(distance_gain(&e, 1.0), 1.0);
        close(distance_gain(&e, 6.0), 0.5);
        close(distance_gain(&e, 10.0), 0.0);
        close(distance_gain(&e, 50.0), 0.0);
        let half = Emitter { rolloff: 0.5, ..e };
        close(distance_gain(&half, 50.0), 0.5);
        let same = Emitter {
            max_distance: 2.0,
            rolloff: 0.25,
            ..e
        };
        close(distance_gain(&same, 5.0), 0.75);
    }

    #[test]
    fn exponential_distance_matches_web_audio() {
        let e = Emitter {
            rolloff: 2.0,
            ..model(DistanceModel::Exponential)
        };
        close(distance_gain(&e, 1.0), 1.0);
        close(distance_gain(&e, 4.0), 0.25);
        close(distance_gain(&e, 8.0), 1.0 / 16.0);
    }

    #[test]
    fn invalid_parameters_are_clamped() {
        let e = Emitter {
            ref_distance: -1.0,
            max_distance: -5.0,
            rolloff: -3.0,
            ..Emitter::default()
        };
        let n = e.normalized();
        assert!(n.ref_distance > 0.0 && n.max_distance >= n.ref_distance && n.rolloff == 0.0);
        assert!(distance_gain(&e, 100.0).is_finite());
    }

    #[test]
    fn azimuth_of_the_cardinal_directions() {
        let listener = ListenerPose::default();
        close(azimuth(&listener, Point3::new(0.0, 0.0, -1.0)), 0.0);
        close(azimuth(&listener, Point3::new(1.0, 0.0, 0.0)), 90.0);
        close(azimuth(&listener, Point3::new(-1.0, 0.0, 0.0)), -90.0);
        close(azimuth(&listener, Point3::new(0.0, 0.0, 1.0)).abs(), 180.0);
        close(azimuth(&listener, Point3::new(0.0, 5.0, 0.0)), 0.0);
        close(azimuth(&listener, listener.position), 0.0);
    }

    #[test]
    fn azimuth_follows_the_listener() {
        // Looking along +X with +Y up, +Z is to the right.
        let listener = ListenerPose {
            position: Point3::new(1.0, 0.0, 1.0),
            forward: Vector3::unit_x(),
            up: Vector3::unit_y(),
        };
        close(azimuth(&listener, Point3::new(1.0, 0.0, 3.0)), 90.0);
        let degenerate = ListenerPose {
            forward: Vector3::unit_y(),
            ..listener
        };
        close(azimuth(&degenerate, Point3::new(5.0, 0.0, 0.0)), 0.0);
    }

    #[test]
    fn equal_power_pan_law() {
        let (l, r) = equal_power(0.0);
        close(l, std::f32::consts::FRAC_1_SQRT_2);
        close(r, std::f32::consts::FRAC_1_SQRT_2);
        let (l, r) = equal_power(90.0);
        close(l, 0.0);
        close(r, 1.0);
        let (l, r) = equal_power(-90.0);
        close(l, 1.0);
        close(r, 0.0);
        let (l, r) = equal_power(180.0);
        close(l, r);
        let behind_right = equal_power(135.0);
        let front_right = equal_power(45.0);
        close(behind_right.0, front_right.0);
        close(behind_right.1, front_right.1);
    }

    #[test]
    fn gains_combine_distance_and_panning() {
        let listener = ListenerPose::default();
        let (l, r) = gains(&Emitter::at((4.0, 0.0, 0.0)), &listener);
        close(l, 0.0);
        close(r, 0.25); // inverse, ref 1, rolloff 1: 1 / (1 + 3)
        let nan = Emitter::at((f32::NAN, 0.0, 0.0));
        assert_eq!(gains(&nan, &listener), (0.0, 0.0));
    }
}
