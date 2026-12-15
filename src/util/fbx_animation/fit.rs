//! Fits Roblox keys to each joint's samples, against how Roblox plays a
//! KeyframeSequence, as measured in Studio:
//!
//! - A joint's keys are the poses of it with a weight above 0. It is at rest
//!   before its first key and holds after its last.
//! - The first key's easing shapes each segment. Pose `In` is TweenService's
//!   `Out` (it starts fast), and Pose `Out` is TweenService's `In`.
//! - The translation is lerped. The rotation is blended as a rotation vector,
//!   the axis times the angle. A key's vector is read from its CFrame's
//!   float32 matrix as G3D's `Matrix3::toAxisAngle` reads one, the angle from
//!   the trace, so it turns half a turn at most. Of two keys, the one that
//!   turns further is taken the other way round its axis, its angle less a
//!   whole turn, when that brings the two vectors nearer. The vectors are
//!   then lerped and turned back.
//! - A sequence that is all Linear, keys every joint in every keyframe or in
//!   none, and has every gap between keyframes within 5% of the mean gap
//!   takes a fast path: it reads each key as its matrix's quaternion, blends
//!   the quaternions by nlerp, and plays its keyframes evenly spaced, whatever
//!   their times. A gap 6% off the mean keeps it off that path.

use super::{
    Pose,
    math::{self, Mat3, Quat, Vec3},
};
use std::{cmp::Ordering, collections::BTreeMap, num::NonZero, sync::LazyLock, thread};

/// A played pose may be this far from the sample it stands for, in the units
/// of the bones' translation (studs).
pub const TRANSLATION_TOLERANCE: f64 = 0.00005;
/// The same for rotation, in radians (0.0057 degrees).
pub const ROTATION_TOLERANCE: f64 = 0.0001;

/// The longest segment looked for, in samples. Each key's search stops there,
/// so the fit's time grows with the clip's length and not with its square. A
/// joint that holds or moves straight for longer gets a key that changes
/// nothing. A longer eased segment isn't found.
const MAX_SPAN: usize = 4096;
const _: () = assert!(MAX_SPAN <= u16::MAX as usize);

#[derive(Debug, Clone, Copy)]
struct Tolerance {
    translation: f64,
    rotation: f64,
    /// Whether the segment must also be near between samples.
    is_between_checked: bool,
    /// Whether a played rotation may be further from a sample by what a key
    /// at that sample is read off it (`Samples::tolerance_at`).
    is_read_allowed: bool,
}

/// A segment only near the samples, not the one they were baked from, must
/// be near between them too.
const TOLERANCE: Tolerance = Tolerance {
    translation: TRANSLATION_TOLERANCE,
    rotation: ROTATION_TOLERANCE,
    is_between_checked: true,
    is_read_allowed: false,
};

/// `TOLERANCE` from a key that no segment leaves within it. Roblox reads a
/// key's angle coarsely near no turn and near half a turn (`written`), up to
/// 0.02 degrees off, so a joint easing out of rest passes samples that no
/// key plays within the tolerance. A segment may then be further from a
/// sample by what a key at that sample would be read off it, as a key at
/// every frame would play it.
const READ_TOLERANCE: Tolerance = Tolerance {
    is_read_allowed: true,
    ..TOLERANCE
};

/// How far a pose moves in float32, baked to an FBX's Euler angles and read
/// back, about 4e-7 radians in the clips measured. A segment this near every
/// sample is the one the samples were baked from, so it's preferred to one
/// only within the tolerance: a clip baked from a KeyframeSequence comes back
/// with its keys.
const NOISE: Tolerance = Tolerance {
    translation: 0.000002,
    rotation: 0.000005,
    is_between_checked: false,
    is_read_allowed: false,
};

/// A matrix that Roblox reads this near its rotation, in radians, is written
/// as it is: its diagonal isn't stepped, and it isn't put on the grid.
const FINE_READ: f64 = NOISE.rotation / 10.0;

/// A joint within this of its rest at every sample, 0.000005 radians and
/// 0.000002 studs, is at rest: its curves are the float noise a bake gives a
/// bone under one that moves, and it is keyed only where the file holds it.
const AT_REST: Tolerance = NOISE;

/// Every way to step the three entries of a matrix's diagonal by up to two
/// float32 values each, the fewest steps first.
static NUDGES: LazyLock<Vec<[i8; 3]>> = LazyLock::new(|| {
    const STEPS: [i8; 5] = [0, -1, 1, -2, 2];
    let mut nudges: Vec<[i8; 3]> = STEPS
        .iter()
        .flat_map(|&x| STEPS.iter().flat_map(move |&y| STEPS.map(|z| [x, y, z])))
        .filter(|nudge| *nudge != [0; 3])
        .collect();
    nudges.sort_by_key(|nudge| nudge.iter().map(|steps| steps.unsigned_abs()).sum::<u8>());
    nudges
});

/// `matrix`, of float32 entries, with each entry of its diagonal stepped by
/// as many float32 values, or `None` when one would pass 1.
fn nudged(matrix: &Mat3, nudge: &[i8; 3]) -> Option<Mat3> {
    let mut nudged = *matrix;
    for (index, &steps) in nudge.iter().enumerate() {
        let mut entry = matrix[index][index] as f32;
        for _ in 0..steps.unsigned_abs() {
            entry = if steps > 0 {
                entry.next_up()
            } else {
                entry.next_down()
            };
        }
        if entry.abs() > 1.0 {
            return None;
        }
        nudged[index][index] = f64::from(entry);
    }
    Some(nudged)
}

/// How far Roblox's normal path reads `matrix` from `rotation`, in radians.
fn read_error(matrix: &Mat3, rotation: &Quat) -> f64 {
    let read = math::from_rotation_vector(&math::axis_angle(matrix));
    math::angle_between(&read, rotation)
}

/// `rotation` in float32 with its diagonal stepped to the trace that Roblox's
/// normal path reads nearest it, and how far that is read from it.
fn with_diagonal_stepped(rotation: &Mat3) -> (f64, Mat3) {
    let rounded = rotation.map(|row| row.map(|value| f64::from(value as f32)));
    let exact = math::quat_from_mat(rotation);
    let mut best = (read_error(&rounded, &exact), rounded);
    if best.0 <= FINE_READ {
        return best;
    }
    // The angle read depends on the trace alone, so one matrix of each trace
    // is tried.
    let mut cosines = vec![math::trace_cosine(&rounded)];
    for nudge in NUDGES.iter() {
        let Some(candidate) = nudged(&rounded, nudge) else {
            continue;
        };
        let cosine = math::trace_cosine(&candidate);
        if cosines.contains(&cosine) {
            continue;
        }
        cosines.push(cosine);
        let error = read_error(&candidate, &exact);
        if error < best.0 {
            best = (error, candidate);
        }
    }
    best
}

/// The float32 values just under 1 are this far apart, and every multiple of
/// it up to 1 is a float32.
const GRID: f64 = 1.0 / 16_777_216.0;

/// How far the three differences across a gridded matrix's diagonal may be,
/// together, from those of the rotation Roblox's normal path reads from it.
/// A quaternion taken from the matrix, as the fast path reads a key, then
/// turns within float noise of the angle the normal path reads.
const AXIS_WINDOW: f64 = 2.0 * NOISE.rotation;

/// Each difference across the diagonal that the axis is read from, as the
/// entry it's taken from: the one mirrored across the diagonal is taken away.
const ACROSS: [(usize, usize); 3] = [(2, 1), (0, 2), (1, 0)];

/// The three differences across the diagonal, each a whole number of `GRID`,
/// that are most nearly along `axis`, of the ones within `AXIS_WINDOW` of
/// `length` together.
fn across_on_grid(axis: &Vec3, length: f64) -> Option<Vec3> {
    let largest = axis.map(f64::abs).into_iter().fold(0.0, f64::max);
    // The steps of the largest difference, one more each way than the window
    // can hold.
    let steps = |length: f64| length * largest / GRID;
    let first = (steps(length - AXIS_WINDOW).floor() - 1.0).max(1.0);
    let last = steps(length + AXIS_WINDOW).ceil() + 1.0;
    let mut best: Option<(f64, Vec3)> = None;
    for step in 0..=(last - first).max(-1.0) as i64 {
        let scale = (first + step as f64) / largest;
        let across = axis.map(|part| (part * scale).round() * GRID);
        let across_length = math::length(&across);
        if (across_length - length).abs() > AXIS_WINDOW {
            continue;
        }
        let along: f64 = (0..3).map(|part| across[part] * axis[part]).sum();
        let beside = [0, 1, 2].map(|part| across[part] - along * axis[part]);
        let off = math::length(&beside) / across_length;
        if best.is_none_or(|(least, _)| off < least) {
            best = Some((off, across));
        }
    }
    best.map(|(_, across)| across)
}

/// Matrices for a rotation about `axis`, short of half a turn, with every
/// entry on a grid: one for each of the three cosines Roblox's normal path
/// can read nearest the rotation's. Each is the rotation that path reads from
/// it, to float32.
///
/// The angle is read from the trace. The diagonal's entries are multiples of
/// twice `GRID`, which float32 adds without rounding, and the one nearest 0
/// is moved to give the trace of the cosine.
///
/// The axis is read along the three differences across the diagonal. The
/// entries off the diagonal are multiples of `GRID`, so each difference is a
/// whole number of steps (`across_on_grid`), as long together as the angle
/// read has them. Each pair of entries keeps its mean.
fn on_grid(rotation: &Mat3, axis: &Vec3) -> Vec<Mat3> {
    let coarse = 2.0 * GRID;
    let diagonal = [0, 1, 2].map(|index| (rotation[index][index] / coarse).round() * coarse);
    let moved = (0..3)
        .min_by(|&a, &b| diagonal[a].abs().total_cmp(&diagonal[b].abs()))
        .unwrap();
    let others: f64 = (0..3)
        .filter(|&index| index != moved)
        .map(|index| diagonal[index])
        .sum();
    let cosine = 0.5 * (rotation[0][0] + rotation[1][1] + rotation[2][2] - 1.0);
    let nearest = ((1.0 + cosine) / GRID).round();
    [nearest - 1.0, nearest, nearest + 1.0]
        .into_iter()
        .filter(|&steps| steps >= 1.0)
        .filter_map(|steps| {
            let cosine = steps * GRID - 1.0;
            let across = across_on_grid(axis, 2.0 * (1.0 - cosine * cosine).sqrt())?;
            let mut gridded = *rotation;
            for ((row, column), difference) in ACROSS.into_iter().zip(across) {
                let mean = (rotation[row][column] + rotation[column][row]) / 2.0;
                let entry = ((mean + difference / 2.0) / GRID).round() * GRID;
                let mirrored = entry - difference;
                // Both are kept from passing 1, the same steps apart.
                let past =
                    (entry.max(mirrored) - 1.0).max(0.0) + (entry.min(mirrored) + 1.0).min(0.0);
                gridded[row][column] = entry - past;
                gridded[column][row] = mirrored - past;
            }
            for index in 0..3 {
                gridded[index][index] = diagonal[index];
            }
            gridded[moved][moved] = 2.0 * cosine + 1.0 - others;
            (gridded[moved][moved].abs() <= 1.0).then_some(gridded)
        })
        .collect()
}

/// The float32 matrix a key's rotation is written as, for Roblox's normal
/// path to read it as near the rotation as it can. That path reads the angle
/// from the trace, which float32 keeps coarsely near no turn and near half a
/// turn: the angles it can read are 0, 0.028 and 0.04 degrees, then 0.004
/// apart at 0.1 degrees and 0.0004 apart at 1 degree. The rotation's own
/// entries in float32 can read as the angle a step along from the nearest,
/// so their diagonal is stepped to the trace that reads nearest. A key that
/// Roblox read from one sequence is then read the same from the next.
///
/// Short of half a turn the axis is read coarsely too, from differences
/// across the diagonal that shrink with the angle's sine, and differently
/// for another rotation float noise away: a key would be read somewhere else
/// each time it was written again, and a hold's two keys apart. A rotation
/// past a quarter turn that isn't read within `FINE_READ` is written as the
/// nearest of the ones Roblox reads the same when written again: a few on a
/// grid (`on_grid`), and the half turn about its axis. One that is read that
/// finely keeps its stepped diagonal. What Roblox reads of either is read
/// within float noise of it when it's written again, but for one key kept
/// off the grid in five million rotations measured, which moved 0.0004
/// degrees, once.
///
/// A sequence for the fast path (`Blend::Nlerp`) keeps the entries off the
/// diagonal as they are. That path reads the matrix's quaternion, which
/// float32 keeps finely, and would read the angle off a grid as coarsely as
/// the normal path does.
pub fn written(rotation: &Mat3, blend: Blend) -> Mat3 {
    let (error, stepped) = with_diagonal_stepped(rotation);
    let is_past_a_quarter_turn = rotation[0][0] + rotation[1][1] + rotation[2][2] < 1.0;
    if blend == Blend::Nlerp || error <= FINE_READ || !is_past_a_quarter_turn {
        return stepped;
    }
    let exact = math::quat_from_mat(rotation);
    let [_, x, y, z] = math::same_side(&math::NO_TURN, &exact);
    let length = math::length(&[x, y, z]);
    let axis = [x, y, z].map(|part| part / length);
    let half_turn = [0, 1, 2].map(|row| {
        [0, 1, 2]
            .map(|column| 2.0 * axis[row] * axis[column] - if row == column { 1.0 } else { 0.0 })
    });
    on_grid(rotation, &axis)
        .into_iter()
        .chain([with_diagonal_stepped(&half_turn).1])
        .map(|candidate| (read_error(&candidate, &exact), candidate))
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map_or(stepped, |(_, candidate)| candidate)
}

/// A Pose's `EasingStyle` and `EasingDirection`. Linear's direction shapes
/// nothing, but a clip baked from a KeyframeSequence keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Easing {
    Linear,
    LinearOut,
    LinearInOut,
    CubicIn,
    CubicOut,
    CubicInOut,
}

/// Every easing, in the order one is picked when nothing else decides.
const EASINGS: [Easing; 6] = [
    Easing::Linear,
    Easing::LinearOut,
    Easing::LinearInOut,
    Easing::CubicIn,
    Easing::CubicOut,
    Easing::CubicInOut,
];

/// One easing of each shape, the shapes tried on a segment.
const SHAPES: [Easing; 4] = [
    Easing::Linear,
    Easing::CubicIn,
    Easing::CubicOut,
    Easing::CubicInOut,
];

impl Easing {
    pub fn ease(self, alpha: f64) -> f64 {
        match self {
            Easing::Linear | Easing::LinearOut | Easing::LinearInOut => alpha,
            Easing::CubicIn => 1.0 - (1.0 - alpha).powi(3),
            Easing::CubicOut => alpha.powi(3),
            Easing::CubicInOut if alpha < 0.5 => 4.0 * alpha.powi(3),
            Easing::CubicInOut => 1.0 - (2.0 - 2.0 * alpha).powi(3) / 2.0,
        }
    }

    /// Its `PoseEasingStyle` and `PoseEasingDirection` values.
    pub fn style_and_direction(self) -> (u32, u32) {
        match self {
            Easing::Linear => (0, 0),
            Easing::LinearOut => (0, 1),
            Easing::LinearInOut => (0, 2),
            Easing::CubicIn => (3, 0),
            Easing::CubicOut => (3, 1),
            Easing::CubicInOut => (3, 2),
        }
    }

    pub fn is_linear(self) -> bool {
        self.style_and_direction().0 == 0
    }

    fn index(self) -> usize {
        EASINGS.iter().position(|&easing| easing == self).unwrap()
    }
}

/// A set of easings: the ones a segment can take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Easings(u8);

impl Easings {
    pub const ALL: Easings = Easings(0b11_1111);
    const NONE: Easings = Easings(0);

    pub fn of(easing: Easing) -> Self {
        Self(1 << easing.index())
    }

    /// The easings that play like `shape`.
    fn like(shape: Easing) -> Self {
        if shape.is_linear() {
            Self(0b111)
        } else {
            Self::of(shape)
        }
    }

    fn union(self, other: Easings) -> Self {
        Self(self.0 | other.0)
    }

    fn contains(self, easing: Easing) -> bool {
        self.0 & Self::of(easing).0 != 0
    }
}

/// How far one pose is from another, as the tolerances measure it. Every pose
/// fitted is finite, so neither part is NaN.
#[derive(Debug, Clone, Copy)]
struct Distance {
    translation: f64,
    rotation: f64,
}

impl Distance {
    const NONE: Distance = Distance {
        translation: 0.0,
        rotation: 0.0,
    };

    fn max(self, other: Distance) -> Self {
        Self {
            translation: self.translation.max(other.translation),
            rotation: self.rotation.max(other.rotation),
        }
    }

    fn plus(self, other: Distance) -> Self {
        Self {
            translation: self.translation + other.translation,
            rotation: self.rotation + other.rotation,
        }
    }

    /// Whether it's within `share` of `tolerance`.
    fn is_within(self, tolerance: Tolerance, share: f64) -> bool {
        self.translation <= share * tolerance.translation
            && self.rotation <= share * tolerance.rotation
    }
}

/// A pose with its rotation as a quaternion, to blend and measure.
#[derive(Debug, Clone, Copy)]
pub struct Turn {
    pub translation: Vec3,
    pub rotation: Quat,
}

impl Turn {
    pub fn exact(pose: &Pose) -> Self {
        Self {
            translation: pose.translation,
            rotation: math::quat_from_mat(&pose.rotation),
        }
    }

    fn is_near(&self, other: &Turn, tolerance: Tolerance) -> bool {
        math::length(&math::sub(&self.translation, &other.translation)) <= tolerance.translation
            && math::angle_between(&self.rotation, &other.rotation) <= tolerance.rotation
    }

    fn distance(&self, other: &Turn) -> Distance {
        Distance {
            translation: math::length(&math::sub(&self.translation, &other.translation)),
            rotation: math::angle_between(&self.rotation, &other.rotation),
        }
    }
}

/// One joint's samples, exact and as Roblox reads them back once written.
pub struct Samples {
    exact: Vec<Turn>,
    /// Each as the normal path reads it back from the float32 CFrame written.
    played: Vec<Turn>,
    /// Each played rotation as a rotation vector, both ways round its axis: a
    /// segment blends between the ways Roblox takes its two keys.
    vectors: Vec<[Vec3; 2]>,
    /// Each rotation as the fast path reads it back from the CFrame written
    /// for that path.
    nlerped: Vec<Quat>,
    /// Whether every rotation is written the same for both paths.
    is_written_alike: bool,
    /// How far each played rotation is from the exact one, in radians.
    read_errors: Vec<f64>,
    /// How far each played pose is from the exact sample before it.
    behind: Vec<Distance>,
    /// How far each `BLOCK` of exact samples strays from its first, at most.
    spreads: Vec<Distance>,
}

/// Where between two samples `Samples::between` is.
const BETWEEN: [f64; 3] = [0.25, 0.5, 0.75];

/// How many samples `Samples::spreads` measures together.
const BLOCK: usize = 64;

/// A joint is still from a key while its samples stay within this share of
/// the tolerance of the key as it's read, or within this share of float
/// noise of the key's own sample: a hold, which no key plays nearer than
/// that one is read. To a key read within `CHORD_SHARE` of float noise of the
/// first, every easing then plays the first key, and they play alike, with a
/// tenth of the tolerance to spare for rounding.
const STILL_SHARE: f64 = 0.5;
const CHORD_SHARE: f64 = 0.4;

/// What rounding can add to the distances `Samples::can_reach` compares. An
/// angle near 0 comes out of an arc cosine a few 1e-8 radians off.
const SLACK: Distance = Distance {
    translation: 1e-9,
    rotation: 1e-6,
};

impl Samples {
    pub fn new(poses: impl Iterator<Item = Pose>) -> Self {
        let (mut exact, mut played) = (Vec::new(), Vec::new());
        let (mut vectors, mut nlerped) = (Vec::new(), Vec::new());
        let mut is_written_alike = true;
        for pose in poses {
            let normal = written(&pose.rotation, Blend::RotationVector);
            let fast = written(&pose.rotation, Blend::Nlerp);
            let vector = math::axis_angle(&normal);
            exact.push(Turn::exact(&pose));
            played.push(Turn {
                translation: pose.translation.map(|value| f64::from(value as f32)),
                rotation: math::from_rotation_vector(&vector),
            });
            vectors.push(math::both_ways(&vector));
            nlerped.push(math::quat_from_mat(&fast));
            is_written_alike &= normal == fast;
        }
        let read_errors = played
            .iter()
            .zip(&exact)
            .map(|(played, exact)| math::angle_between(&played.rotation, &exact.rotation))
            .collect();
        let behind = played
            .iter()
            .enumerate()
            .map(|(sample, turn)| turn.distance(&exact[sample.saturating_sub(1)]))
            .collect();
        let spreads = exact
            .chunks(BLOCK)
            .map(|block| {
                block
                    .iter()
                    .map(|turn| block[0].distance(turn))
                    .fold(Distance::NONE, Distance::max)
            })
            .collect();
        Self {
            exact,
            played,
            vectors,
            nlerped,
            is_written_alike,
            read_errors,
            behind,
            spreads,
        }
    }

    /// Whether the joint is at its rest at every sample, within `AT_REST`.
    pub fn is_at_rest(&self) -> bool {
        const REST: Turn = Turn {
            translation: [0.0; 3],
            rotation: math::NO_TURN,
        };
        self.exact.iter().all(|turn| turn.is_near(&REST, AT_REST))
    }

    /// Whether every pose can be written: one too far for a float32 can't.
    pub fn is_finite(&self) -> bool {
        self.played
            .iter()
            .all(|turn| turn.translation.iter().all(|value| value.is_finite()))
    }

    /// The exact pose a quarter, half and three quarters of the way from a
    /// sample to the next, as one of Roblox's paths plays two keys a sample
    /// apart. The two paths are within float noise of each other where the
    /// joint turns slowly, and further apart than the tolerance where it
    /// turns 17 degrees in the sample, or less about an axis that tilts.
    fn between(&self, sample: usize, blend: Blend) -> [Turn; 3] {
        let segment = Segment::new(&self.exact[sample], &self.exact[sample + 1], blend);
        BETWEEN.map(|alpha| segment.at(alpha))
    }

    /// `tolerance` for a pose the normal path plays at `time`, in samples.
    /// Where the read is allowed for, the rotation may be further off by what
    /// a key there is read off its sample, and between two samples by that
    /// share of each one's.
    fn tolerance_at(&self, tolerance: Tolerance, time: f64) -> Tolerance {
        if !tolerance.is_read_allowed {
            return tolerance;
        }
        let sample = time as usize;
        let next = (sample + 1).min(self.exact.len() - 1);
        let share = time - sample as f64;
        let read_error = self.read_errors[sample] * (1.0 - share) + self.read_errors[next] * share;
        Tolerance {
            rotation: tolerance.rotation + read_error,
            ..tolerance
        }
    }

    /// The rotation vectors the normal path lerps between keys at two samples.
    fn ways(&self, first: usize, last: usize) -> (Vec3, Vec3) {
        math::nearer_ways(&self.vectors[first], &self.vectors[last])
    }

    /// What Roblox plays between keys at two samples.
    fn segment(&self, first: usize, last: usize, blend: Blend) -> Segment {
        Segment {
            translations: (
                self.played[first].translation,
                self.played[last].translation,
            ),
            rotations: match blend {
                Blend::RotationVector => {
                    let (from, to) = self.ways(first, last);
                    Rotations::Vectors(from, to)
                }
                Blend::Nlerp => {
                    let from = self.nlerped[first];
                    Rotations::Quaternions(from, math::same_side(&from, &self.nlerped[last]))
                }
            },
        }
    }

    /// How far the blend between keys at two samples goes: between their
    /// translations, and between the rotation vectors it lerps. A pose it
    /// plays at a share of the way is no farther than that share of this
    /// from the first key, in studs and in radians.
    fn chord(&self, first: usize, last: usize) -> Distance {
        let (from, to) = self.ways(first, last);
        Distance {
            translation: math::length(&math::sub(
                &self.played[last].translation,
                &self.played[first].translation,
            )),
            rotation: math::length(&math::sub(&to, &from)),
        }
    }

    /// The last sample a segment from a key at `first` is looked for to.
    fn limit(&self, first: usize) -> usize {
        (self.exact.len() - 1).min(first + MAX_SPAN)
    }

    /// Whether a segment between keys at `first` and `last` could play the
    /// sample after `first`, which is `ahead` of that key, and the one before
    /// `last` within `tolerance`. No easing plays more of its blend by its
    /// first sample, or leaves more for its last, than Cubic's fast end, so
    /// a segment whose chord is too short for those two samples is never
    /// near them. It costs a square root or two, where a blend costs a sine.
    fn can_reach(&self, first: usize, last: usize, ahead: Distance, tolerance: Tolerance) -> bool {
        let share = Easing::CubicIn.ease(1.0 / (last - first) as f64);
        let chord = self.chord(first, last);
        let behind = self.behind[last];
        let allowed = |sample: usize| self.tolerance_at(tolerance, sample as f64).rotation;
        let translation = ahead.translation.max(behind.translation) - tolerance.translation;
        let rotation =
            (ahead.rotation - allowed(first + 1)).max(behind.rotation - allowed(last - 1));
        translation <= share * chord.translation + SLACK.translation
            && rotation <= share * chord.rotation + SLACK.rotation
    }

    /// The last sample up to which the joint is still from a key at `first`:
    /// every exact sample is near the key as it's read, or the exact one at
    /// `first` within float noise.
    fn still_until(&self, first: usize, tolerance: Tolerance) -> usize {
        let held = self.near_until(first, &self.exact[first], NOISE);
        held.max(self.near_until(first, &self.played[first], tolerance))
    }

    /// The last sample up to which every exact one from `first` on is within
    /// `STILL_SHARE` of `tolerance` of `start`, and `first` when its own
    /// isn't. A block that is near by its spread is passed whole.
    fn near_until(&self, first: usize, start: &Turn, tolerance: Tolerance) -> usize {
        let is_near = |distance: Distance| distance.is_within(tolerance, STILL_SHARE);
        if !is_near(start.distance(&self.exact[first])) {
            return first;
        }
        let limit = self.limit(first);
        let mut sample = first;
        while sample < limit {
            let next = sample + 1;
            let to_next = start.distance(&self.exact[next]);
            let is_block_near = next.is_multiple_of(BLOCK)
                && next + BLOCK - 1 <= limit
                && is_near(to_next.plus(self.spreads[next / BLOCK]));
            if is_block_near {
                sample = next + BLOCK - 1;
            } else if is_near(to_next) {
                sample = next;
            } else {
                break;
            }
        }
        sample
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blend {
    RotationVector,
    Nlerp,
}

/// What Roblox plays between two keys.
pub struct Segment {
    translations: (Vec3, Vec3),
    rotations: Rotations,
}

/// A segment's two rotations, as its path blends them.
enum Rotations {
    /// Rotation vectors, lerped.
    Vectors(Vec3, Vec3),
    /// Quaternions, the second on the first's side, lerped and normalised.
    Quaternions(Quat, Quat),
}

impl Segment {
    /// What Roblox plays between two keys it reads as these poses.
    pub fn new(from: &Turn, to: &Turn, blend: Blend) -> Self {
        let rotations = match blend {
            Blend::RotationVector => {
                // The normal path reads a key as half a turn at most.
                let ways = |turn: &Turn| {
                    let short = math::same_side(&math::NO_TURN, &turn.rotation);
                    math::both_ways(&math::rotation_vector(&short))
                };
                let (from, to) = math::nearer_ways(&ways(from), &ways(to));
                Rotations::Vectors(from, to)
            }
            Blend::Nlerp => {
                Rotations::Quaternions(from.rotation, math::same_side(&from.rotation, &to.rotation))
            }
        };
        Self {
            translations: (from.translation, to.translation),
            rotations,
        }
    }

    /// The pose at `alpha`, already eased.
    pub fn at(&self, alpha: f64) -> Turn {
        let (from, to) = &self.translations;
        Turn {
            translation: math::lerp(from, to, alpha),
            rotation: match &self.rotations {
                Rotations::Vectors(from, to) => {
                    math::from_rotation_vector(&math::lerp(from, to, alpha))
                }
                Rotations::Quaternions(from, to) => math::nlerp(from, to, alpha),
            },
        }
    }
}

/// A segment to try: its keys' samples, the first key's easing, the blend
/// and how near it must play.
struct Try {
    first: usize,
    last: usize,
    easing: Easing,
    blend: Blend,
    tolerance: Tolerance,
}

/// Whether the segment plays near every sample between its keys.
fn is_near(samples: &Samples, span: &Try) -> bool {
    let segment = samples.segment(span.first, span.last, span.blend);
    plays_near(samples, &segment, span)
}

/// Whether `segment`, the one between the keys of `span`, plays near every
/// sample between them. The middle one is tried first, as it's the one most
/// likely off.
///
/// An FBX holds only its frames, so what the clip does between two is taken
/// as either of the blends Roblox plays between keys at them, and the segment
/// has to be near one of the two all the way between that pair.
fn plays_near(samples: &Samples, segment: &Segment, span: &Try) -> bool {
    let Try {
        first,
        last,
        easing,
        blend,
        tolerance,
    } = *span;
    let span = (last - first) as f64;
    // The fast path reads a key's quaternion, which float32 keeps finely.
    let tolerance_at = |time: f64| match blend {
        Blend::RotationVector => samples.tolerance_at(tolerance, time),
        Blend::Nlerp => tolerance,
    };
    let is_near_at = |middle: usize| {
        let alpha = easing.ease((middle - first) as f64 / span);
        let tolerance = tolerance_at(middle as f64);
        segment.at(alpha).is_near(&samples.exact[middle], tolerance)
    };
    let is_near_between = |middle: usize| {
        let played = BETWEEN.map(|offset| {
            let alpha = easing.ease((middle - first) as f64 / span + offset / span);
            (segment.at(alpha), tolerance_at(middle as f64 + offset))
        });
        let is_near = |blend: Blend| {
            let targets = samples.between(middle, blend);
            played
                .iter()
                .zip(&targets)
                .all(|((played, tolerance), target)| played.is_near(target, *tolerance))
        };
        is_near(Blend::Nlerp) || is_near(Blend::RotationVector)
    };
    let center = (first + last) / 2;
    (center == first || is_near_at(center))
        && (first + 1..last).all(is_near_at)
        && (!tolerance.is_between_checked || (first..last).all(is_near_between))
}

/// Whether two easings of `segment`, from `first` to `last`, play alike,
/// within float noise, halfway between each two samples.
fn is_alike_between(segment: &Segment, first: usize, last: usize, a: Easing, b: Easing) -> bool {
    let span = (last - first) as f64;
    (first..last).all(|middle| {
        let alpha = (middle - first) as f64 / span + 0.5 / span;
        segment
            .at(a.ease(alpha))
            .is_near(&segment.at(b.ease(alpha)), NOISE)
    })
}

/// The easings that take keys at `first` and `last` within `tolerance` of
/// every sample between them, on Roblox's normal path. Of several, only the
/// ones that play like the first between samples are kept: a still joint can
/// take any, but over two samples Cubic InOut meets Linear at the middle one
/// and only Linear is taken.
///
/// `still_until` is the sample the joint is still until from `first`
/// (`Samples::still_until`). Up to there, keys read the same within float
/// noise take every easing, and no sample between them needs a look: they
/// all play the first key. A hold is taken so however far off its sample
/// that key is read, as no other key plays it nearer.
fn fitting(
    samples: &Samples,
    first: usize,
    last: usize,
    tolerance: Tolerance,
    still_until: usize,
) -> Easings {
    if last <= still_until && samples.chord(first, last).is_within(NOISE, CHORD_SHARE) {
        return Easings::ALL;
    }
    let segment = samples.segment(first, last, Blend::RotationVector);
    let mut shapes = SHAPES.into_iter().filter(|&easing| {
        let span = Try {
            first,
            last,
            easing,
            blend: Blend::RotationVector,
            tolerance,
        };
        plays_near(samples, &segment, &span)
    });
    let Some(preferred) = shapes.next() else {
        return Easings::NONE;
    };
    shapes
        .filter(|&shape| is_alike_between(&segment, first, last, preferred, shape))
        .fold(Easings::like(preferred), |easings, shape| {
            easings.union(Easings::like(shape))
        })
}

/// The samples after `first`, farthest first and `MAX_SPAN` on at most, that
/// some easing reaches within `tolerance`, and the easings that do.
fn ends(samples: &Samples, first: usize, tolerance: Tolerance) -> impl Iterator<Item = Key> + '_ {
    let limit = samples.limit(first);
    let still_until = samples.still_until(first, tolerance);
    let ahead = samples.played[first].distance(&samples.exact[limit.min(first + 1)]);
    (first + 2..=limit)
        .rev()
        // A hold's first key can be read too far off its sample to reach the
        // next one.
        .filter(move |&last| {
            last <= still_until || samples.can_reach(first, last, ahead, tolerance)
        })
        .map(move |last| {
            let easings = fitting(samples, first, last, tolerance, still_until);
            (last, easings)
        })
        .filter(|(_, easings)| *easings != Easings::NONE)
}

/// How many of the farthest exact ends are weighed against each other.
const LOOKAHEAD: usize = 64;

/// A joint's key: the sample it's at, and the easings it can take.
pub type Key = (usize, Easings);

/// What a search from a sample found: nothing yet, no end, or the end `span`
/// samples on.
#[derive(Clone, Copy)]
enum Found {
    Unsearched,
    Nothing,
    End { span: u16, easings: Easings },
}

impl Found {
    /// What the slot holds of a search from `first`, run now if it never was.
    fn get(&mut self, first: usize, search: impl FnOnce() -> Option<Key>) -> Option<Key> {
        if let Found::Unsearched = self {
            *self = match search() {
                Some((last, easings)) => Found::End {
                    span: (last - first) as u16,
                    easings,
                },
                None => Found::Nothing,
            };
        }
        match *self {
            Found::End { span, easings } => Some((first + usize::from(span), easings)),
            Found::Unsearched | Found::Nothing => None,
        }
    }
}

/// One joint's samples and what the searches from them found, kept from one
/// fit of the joint to the next: a search depends on the samples alone.
struct Search<'a> {
    samples: &'a Samples,
    /// From each sample a key was put at, its farthest ends within float
    /// noise, `LOOKAHEAD` at most, each as its span and easings.
    exact: BTreeMap<usize, Box<[(u16, Easings)]>>,
    /// Each sample's farthest end within float noise.
    farthest: Vec<Found>,
    /// Each sample's farthest end within the tolerance, or with the read
    /// allowed for when there is none.
    approximate: Vec<Found>,
}

/// An end weighed against the others from the same key.
struct Candidate {
    end: Key,
    /// How far the segment after it reaches, whether it's that far itself,
    /// and how many other joints are keyed at it.
    rank: (usize, bool, usize),
    /// The farthest end from it within float noise, when it isn't the last
    /// sample.
    after: Option<Key>,
    /// How near its segment and the one after play, once it's been needed.
    nearness: Option<f64>,
}

impl<'a> Search<'a> {
    fn new(samples: &'a Samples) -> Self {
        let count = samples.exact.len();
        Self {
            samples,
            exact: BTreeMap::new(),
            farthest: vec![Found::Unsearched; count],
            approximate: vec![Found::Unsearched; count],
        }
    }

    /// The farthest ends from `first` within float noise, `LOOKAHEAD` at
    /// most, farthest first.
    fn exact_ends(&mut self, first: usize) -> Vec<Key> {
        let samples = self.samples;
        let ends = self.exact.entry(first).or_insert_with(|| {
            ends(samples, first, NOISE)
                .take(LOOKAHEAD)
                .map(|(last, easings)| ((last - first) as u16, easings))
                .collect()
        });
        ends.iter()
            .map(|&(span, easings)| (first + usize::from(span), easings))
            .collect()
    }

    fn farthest_exact(&mut self, first: usize) -> Option<Key> {
        if let Some(ends) = self.exact.get(&first) {
            return ends
                .first()
                .map(|&(span, easings)| (first + usize::from(span), easings));
        }
        let samples = self.samples;
        self.farthest[first].get(first, || ends(samples, first, NOISE).next())
    }

    fn farthest_approximate(&mut self, first: usize) -> Option<Key> {
        let samples = self.samples;
        self.approximate[first].get(first, || {
            ends(samples, first, TOLERANCE)
                .next()
                .or_else(|| ends(samples, first, READ_TOLERANCE).next())
        })
    }

    /// How near the samples the candidate's segment from `first` and the one
    /// after it play, 0 at best. Worked out only when two candidates are
    /// alike in rank, as it looks at every sample of both segments.
    fn nearness(&self, first: usize, candidate: &Candidate) -> f64 {
        let (last, easings) = candidate.end;
        let error = noise_error(self.samples, first, last, easings);
        match candidate.after {
            Some((reach, after)) => -error - noise_error(self.samples, last, reach, after),
            None => -error,
        }
    }

    /// Of the ends from `first` within float noise, the one the segment after
    /// it reaches farthest from, then the one that is that far itself, then
    /// the one `shared` has the most other joints keyed at, then the one whose
    /// two segments play nearest the samples, and of ends alike in all four
    /// the nearest to `first`.
    ///
    /// An end no segment goes on from, as when the next key is a frame later,
    /// is as far as an earlier end reaches with a second segment. It's taken
    /// first: it gets there with a key less, and which of the two plays
    /// nearer the samples is only float noise.
    fn best_exact(&mut self, first: usize, shared: &BTreeMap<usize, usize>) -> Option<Key> {
        let count = self.samples.exact.len();
        let mut best: Option<Candidate> = None;
        for end in self.exact_ends(first) {
            let last = end.0;
            let shared_count = shared.get(&last).copied().unwrap_or(0);
            let (reach, after) = if last + 1 == count {
                (count, None)
            } else {
                let after = self.farthest_exact(last);
                (after.map_or(last, |(reach, _)| reach), after)
            };
            let mut candidate = Candidate {
                end,
                rank: (reach, after.is_none(), shared_count),
                after,
                nearness: None,
            };
            let is_best = match &mut best {
                None => true,
                Some(best) => match best.rank.cmp(&candidate.rank) {
                    Ordering::Less => true,
                    Ordering::Greater => false,
                    Ordering::Equal => {
                        let nearness = self.nearness(first, &candidate);
                        candidate.nearness = Some(nearness);
                        let best_nearness = match best.nearness {
                            Some(nearness) => nearness,
                            None => self.nearness(first, best),
                        };
                        best.nearness = Some(best_nearness);
                        best_nearness.total_cmp(&nearness) != Ordering::Greater
                    }
                },
            };
            if is_best {
                best = Some(candidate);
            }
        }
        best.map(|candidate| candidate.end)
    }
}

/// The shape a key that can take `easings` plays with.
fn preferred(easings: Easings) -> Easing {
    SHAPES
        .into_iter()
        .find(|&shape| easings.contains(shape))
        .unwrap_or(Easing::Linear)
}

/// How far the segment plays from the samples between its keys at worst, as
/// a share of float noise.
fn noise_error(samples: &Samples, first: usize, last: usize, easings: Easings) -> f64 {
    let easing = preferred(easings);
    let segment = samples.segment(first, last, Blend::RotationVector);
    let span = (last - first) as f64;
    (first + 1..last)
        .map(|middle| {
            let played = segment.at(easing.ease((middle - first) as f64 / span));
            let target = &samples.exact[middle];
            let distance = math::length(&math::sub(&played.translation, &target.translation));
            let angle = math::angle_between(&played.rotation, &target.rotation);
            (distance / NOISE.translation).max(angle / NOISE.rotation)
        })
        .fold(0.0, f64::max)
}

/// Whether a joint moves, between two samples, far more than float noise.
fn is_moving(samples: &Samples, first: usize, last: usize) -> bool {
    let (from, to) = (&samples.exact[first], &samples.exact[last]);
    math::length(&math::sub(&from.translation, &to.translation)) > 1000.0 * NOISE.translation
        || math::angle_between(&from.rotation, &to.rotation) > 1000.0 * NOISE.rotation
}

/// A segment within float noise bends at a sample it plays this share of
/// float noise off, or more.
const BEND_SHARE: f64 = 0.5;

/// Whether the segment from a key at `first` to `end` bends at `middle`: a
/// key there that the joint plays nearly the same without.
fn is_bent_at(samples: &Samples, first: usize, end: Key, middle: usize) -> bool {
    let (last, easings) = end;
    let alpha = (middle - first) as f64 / (last - first) as f64;
    let played = samples
        .segment(first, last, Blend::RotationVector)
        .at(preferred(easings).ease(alpha));
    !played
        .distance(&samples.exact[middle])
        .is_within(NOISE, BEND_SHARE)
}

/// What a clip's samples were baked from, which decides a joint's next key
/// where no segment from its last plays within float noise.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Not known yet. A joint is taken as baked from keys from where it has
    /// moved along a segment within float noise, and from curves until then.
    Unknown,
    /// A KeyframeSequence's keys: the next sample is the next key, as only
    /// the segment a joint was baked from stands for it.
    Keys,
    /// Anything else, such as curves keyed by hand, which no keys play
    /// exactly: the next key is the farthest sample a segment reaches within
    /// the tolerance.
    Curves,
}

/// A segment within the tolerance outreaches one within float noise when it
/// reaches this many times as far, or this many samples where there is none.
/// Samples baked from keys have a segment within float noise up to each key,
/// and seldom one within the tolerance that far past it. A slow curve has
/// short segments within float noise all along it.
const OUTREACH: usize = 2;

/// What fitting a joint without knowing the clip's origin shows of it, as
/// the samples its segments span.
#[derive(Default, Clone, Copy)]
struct Evidence {
    /// Along segments within float noise that the joint moves along and none
    /// within the tolerance outreaches, as keys leave.
    keys: usize,
    /// From keys where a segment within the tolerance outreaches, as curves
    /// leave.
    curves: usize,
}

/// A joint's keys on Roblox's normal path. From each key the next is one that
/// some easing reaches within float noise. Of those, it's the one the segment
/// after it reaches farthest from, then the one whose two segments play
/// nearest the samples (`Search::best_exact` has the whole order). A joint
/// still before a key, which eases out of it slowly, fits a sample or two
/// past it within float noise, and the segment after doesn't; a joint that
/// hardly moves fits past its key too, but less near. Of ends alike in
/// reach, the one where `shared` has the most other joints keyed is taken
/// first.
///
/// A joint that hardly moves up to the end taken stops instead at the first
/// sample where other joints have keys, if it can, when it's still up to the
/// end, within float noise, or the segment to the end bends there
/// (`is_bent_at`). So it keys where the rest do, and a key it plays nearly
/// the same without, which one bake's float noise shows and the next one's
/// hides, comes back from both. Where the segment passes straight through,
/// the joint keeps its end: a clip thinned to keys that only play near it
/// has each joint's keys at its own samples, and what they play is fitted to
/// the same keys.
///
/// Failing that, the clip's `origin` decides. In a clip from curves, an end
/// within float noise is also passed over for one within the tolerance that
/// outreaches it.
///
/// Also returns what the joint shows of the clip's origin, when that isn't
/// known.
fn fit_joint(
    search: &mut Search,
    shared: &BTreeMap<usize, usize>,
    origin: Origin,
) -> (Vec<Key>, Evidence) {
    let samples = search.samples;
    let count = samples.exact.len();
    let mut keys = Vec::new();
    let mut first = 0;
    let mut is_baked = origin == Origin::Keys;
    let mut evidence = Evidence::default();
    while first + 1 < count {
        let best = search.best_exact(first, shared);
        let exact = best.map(|end| {
            if is_moving(samples, first, end.0) {
                return end;
            }
            let is_still = samples.exact[first].is_near(&samples.exact[end.0], NOISE);
            let still_until = samples.still_until(first, NOISE);
            shared
                .range(first + 1..end.0)
                .filter(|&(&last, &count)| {
                    count > 0 && (is_still || is_bent_at(samples, first, end, last))
                })
                .find_map(|(&last, _)| {
                    let easings = if last == first + 1 {
                        Easings::like(Easing::Linear)
                    } else {
                        fitting(samples, first, last, NOISE, still_until)
                    };
                    (easings != Easings::NONE).then_some((last, easings))
                })
                .unwrap_or(end)
        });
        let is_exact_moving = exact.is_some_and(|exact| is_moving(samples, first, exact.0));
        // The end within the tolerance that outreaches the best within float
        // noise, looked for only where it's used.
        let outreaching = |search: &mut Search| {
            let exact_span = best.map_or(1, |best| best.0 - first);
            search
                .farthest_approximate(first)
                .filter(|near| near.0 - first >= OUTREACH * exact_span)
        };
        let step = (first + 1, Easings::like(Easing::Linear));
        let next = match origin {
            Origin::Curves => outreaching(search).or(exact).unwrap_or(step),
            Origin::Unknown | Origin::Keys => {
                is_baked |= is_exact_moving;
                match exact {
                    Some(exact) => exact,
                    None if is_baked => step,
                    None => search.farthest_approximate(first).unwrap_or(step),
                }
            }
        };
        if origin == Origin::Unknown && (exact.is_none() || is_exact_moving) {
            let span = next.0 - first;
            if outreaching(search).is_some() {
                evidence.curves += span;
            } else if exact.is_some() {
                evidence.keys += span;
            }
        }
        keys.push((first, next.1));
        first = next.0;
    }
    // The last key's easing shapes nothing.
    keys.push((count - 1, Easings::ALL));
    (keys, evidence)
}

/// Linear keys for Roblox's fast path, the same for every joint: at the
/// widest even spacing, in samples, at which they play within float noise of
/// every sample by nlerp, as that path blends them, and at every sample when
/// no wider spacing does.
fn fast_path_keys(joints: &[Samples], count: usize) -> Vec<Key> {
    let step = (2..count)
        .rev()
        .filter(|&step| (count - 1).is_multiple_of(step))
        .find(|&step| {
            joints.iter().all(|samples| {
                (0..count - 1).step_by(step).all(|first| {
                    let segment = Try {
                        first,
                        last: first + step,
                        easing: Easing::Linear,
                        blend: Blend::Nlerp,
                        tolerance: NOISE,
                    };
                    is_near(samples, &segment)
                })
            })
        })
        .unwrap_or(1);
    (0..count)
        .step_by(step)
        .map(|sample| (sample, Easings::of(Easing::Linear)))
        .collect()
}

pub struct Fitted {
    /// Each joint's keys, in the order the joints were given.
    pub joints: Vec<Vec<Key>>,
    /// Whether the keys are for Roblox's fast path: every joint keyed alike,
    /// evenly spaced, and to be Linear.
    pub is_fast_path: bool,
    /// Whether the clip's file names the path. Keys for the normal path are
    /// then never left to play on the fast one.
    pub is_path_named: bool,
}

/// `fit` of each joint, by index. The joints are split evenly between as many
/// threads as there are cores, and the threads joined in order, so the result
/// is the same whichever finishes first.
fn each_joint<S: Send, T: Send>(
    joints: &mut [S],
    fit: impl Fn(usize, &mut S) -> T + Sync,
) -> Vec<T> {
    let threads = thread::available_parallelism().map_or(1, NonZero::get);
    let share = joints.len().div_ceil(threads).max(1);
    thread::scope(|scope| {
        let fits: Vec<_> = joints
            .chunks_mut(share)
            .enumerate()
            .map(|(chunk, joints)| {
                let fit = &fit;
                scope.spawn(move || {
                    joints
                        .iter_mut()
                        .enumerate()
                        .map(|(index, joint)| fit(chunk * share + index, joint))
                        .collect::<Vec<T>>()
                })
            })
            .collect();
        fits.into_iter()
            .flat_map(|fit| fit.join().expect("a joint's fit panicked"))
            .collect()
    })
}

/// Fits keys to `count` samples of each joint, for one of Roblox's two
/// paths.
///
/// The two paths play alike at keys, so nothing in a clip's samples shows
/// which one played between them. A clip exported from a sequence names the
/// path that sequence plays on (`named`), and is keyed for it, whatever the
/// other would take. Its samples were baked from that sequence's keys, so on
/// the normal path it is thinned as a clip from keys, whatever they look
/// like.
///
/// A clip that names none has no more than its samples, which either path
/// plays. It is keyed for whichever needs fewer poses, the normal path on a
/// tie, as it keeps easings.
pub fn fit(joints: &[Samples], count: usize, named: Option<Blend>) -> Fitted {
    let is_path_named = named.is_some();
    let for_fast_path = |keys: Vec<Key>| Fitted {
        joints: vec![keys; joints.len()],
        is_fast_path: true,
        is_path_named,
    };
    if named == Some(Blend::Nlerp) {
        return for_fast_path(fast_path_keys(joints, count));
    }
    let origin = if is_path_named {
        Origin::Keys
    } else {
        Origin::Unknown
    };
    let normal = normal_path_keys(joints, origin);
    if named.is_none() {
        let fast = fast_path_keys(joints, count);
        let normal_poses: usize = normal.iter().map(Vec::len).sum();
        if fast.len() * joints.len() < normal_poses {
            return for_fast_path(fast);
        }
    }
    Fitted {
        joints: normal,
        is_fast_path: false,
        is_path_named,
    }
}

/// Each joint's keys for the normal path, in a clip baked from `origin`.
///
/// An origin that isn't known, keys or curves, is read from the samples.
/// Either way it decides only how each joint is thinned (`fit_joint`), and
/// never the path.
fn normal_path_keys(joints: &[Samples], origin: Origin) -> Vec<Vec<Key>> {
    let mut searches: Vec<Search> = joints.iter().map(Search::new).collect();
    let alone = BTreeMap::new();
    let fit_alone = |searches: &mut [Search], origin: Origin| -> (Vec<Vec<Key>>, Vec<Evidence>) {
        each_joint(searches, |_, search| fit_joint(search, &alone, origin))
            .into_iter()
            .unzip()
    };
    let (origin, first_keys) = if origin == Origin::Unknown {
        // Fitted once to learn what the clip was baked from: keys, if its
        // joints show more samples of keys than of curves. A clip from curves
        // is then fitted as one.
        let (unknown_keys, evidence) = fit_alone(&mut searches, Origin::Unknown);
        let shown = |part: fn(&Evidence) -> usize| evidence.iter().map(part).sum::<usize>();
        if shown(|evidence| evidence.keys) > shown(|evidence| evidence.curves) {
            (Origin::Keys, unknown_keys)
        } else {
            (Origin::Curves, fit_alone(&mut searches, Origin::Curves).0)
        }
    } else {
        (origin, fit_alone(&mut searches, origin).0)
    };
    // Fitted once more: this time, each joint prefers the samples where the
    // fit before put the keys of other joints that move. A joint still until
    // a key that eases slowly out of it would otherwise take a segment that's
    // only within the tolerance.
    // A key counts where the joint moves into it or out of it.
    let moving_keys = |samples: &Samples, keys: &[Key]| -> Vec<usize> {
        (0..keys.len())
            .filter(|&index| {
                let into = index > 0 && is_moving(samples, keys[index - 1].0, keys[index].0);
                let out =
                    index + 1 < keys.len() && is_moving(samples, keys[index].0, keys[index + 1].0);
                into || out
            })
            .map(|index| keys[index].0)
            .collect()
    };
    let own_keys: Vec<Vec<usize>> = joints
        .iter()
        .zip(&first_keys)
        .map(|(samples, keys)| moving_keys(samples, keys))
        .collect();
    let mut keyed: BTreeMap<usize, usize> = BTreeMap::new();
    for &sample in own_keys.iter().flatten() {
        *keyed.entry(sample).or_default() += 1;
    }
    each_joint(&mut searches, |index, search| {
        let mut shared = keyed.clone();
        for sample in &own_keys[index] {
            *shared.get_mut(sample).unwrap() -= 1;
        }
        fit_joint(search, &shared, origin).0
    })
}

/// A gap between keyframes this far off the mean gap, in percent, keeps a
/// sequence off Roblox's fast path. One 5% off doesn't. Between the two
/// nothing is measured, so a sequence there is taken as one that may be on it.
const UNEVEN_GAP_PERCENT: u64 = 6;

/// Whether Roblox may take keyframes at these samples as evenly spaced.
fn may_be_evenly_spaced(at: &[usize]) -> bool {
    let gaps = at.len() as u64 - 1;
    let length = (at[at.len() - 1] - at[0]) as u64;
    at.windows(2).all(|pair| {
        let gap = (pair[1] - pair[0]) as u64;
        (gap * gaps).abs_diff(length) * 100 < UNEVEN_GAP_PERCENT * length
    })
}

/// Picks each key's easing from the ones it can take. A key that can take one
/// only gets it. One that can take several, such as a still joint's, gets the
/// style most of the other keys at its sample have, then the easing, else the
/// same through the whole clip, as a clip baked from a KeyframeSequence most
/// often eases a keyframe's poses alike. A Linear segment's direction can't
/// be seen. With nothing to go on, a still joint's segment is Cubic InOut and
/// a Linear one has direction In.
///
/// `fitted` is the fitted joints, with `samples` theirs in the same order, and
/// `held` the keys of joints held at rest. When the picks may play on
/// Roblox's fast path, the last key of the first joint is made Cubic, which
/// shapes nothing and keeps the sequence off that path. They are left as they
/// are only when the clip's file names no path and the fitted joints play
/// within the tolerance there. Keys fitted on the normal path play there only
/// if they are evenly spaced, as the fast path moves the others, and only if
/// none is written for the normal path alone (`written`).
pub fn pick_easings(
    fitted: &Fitted,
    held: &[Vec<Key>],
    samples: &[Samples],
) -> Vec<Vec<(usize, Easing)>> {
    let keys: Vec<&Vec<Key>> = fitted.joints.iter().chain(held).collect();
    if fitted.is_fast_path {
        return keys
            .iter()
            .map(|keys| {
                keys.iter()
                    .map(|&(sample, _)| (sample, Easing::Linear))
                    .collect()
            })
            .collect();
    }

    /// How many keys can take only that easing, and how many only its style.
    #[derive(Default, Clone, Copy)]
    struct Votes {
        easing: [usize; 6],
        style: [usize; 6],
    }

    impl Votes {
        fn add(&mut self, easings: Easings) {
            let possible: Vec<Easing> = EASINGS
                .into_iter()
                .filter(|&easing| easings.contains(easing))
                .collect();
            let all_alike = |part: fn(Easing) -> u32| {
                possible
                    .iter()
                    .all(|&easing| part(easing) == part(possible[0]))
            };
            let style = |easing: Easing| easing.style_and_direction().0;
            for easing in EASINGS {
                if possible.len() == 1 && possible[0] == easing {
                    self.easing[easing.index()] += 1;
                }
                if all_alike(style) && style(possible[0]) == style(easing) {
                    self.style[easing.index()] += 1;
                }
            }
        }
    }

    let mut at_sample: BTreeMap<usize, Votes> = BTreeMap::new();
    let mut in_clip = Votes::default();
    for &(sample, easings) in keys.iter().copied().flatten() {
        if easings != Easings::ALL {
            at_sample.entry(sample).or_default().add(easings);
            in_clip.add(easings);
        }
    }
    // Ties go to the first of these.
    const DEFAULT_ORDER: [Easing; 6] = [
        Easing::CubicInOut,
        Easing::Linear,
        Easing::LinearOut,
        Easing::LinearInOut,
        Easing::CubicIn,
        Easing::CubicOut,
    ];
    let pick = |sample: usize, easings: Easings| -> Easing {
        let here = at_sample.get(&sample).copied().unwrap_or_default();
        DEFAULT_ORDER
            .into_iter()
            .filter(|&easing| easings.contains(easing))
            .rev()
            .max_by_key(|&easing| {
                let index = easing.index();
                (
                    here.style[index],
                    here.easing[index],
                    in_clip.style[index],
                    in_clip.easing[index],
                )
            })
            .unwrap()
    };

    let mut picked: Vec<Vec<(usize, Easing)>> = keys
        .iter()
        .map(|keys| {
            keys.iter()
                .map(|&(sample, easings)| (sample, pick(sample, easings)))
                .collect()
        })
        .collect();

    let at: Vec<usize> = picked[0].iter().map(|key| key.0).collect();
    let may_be_fast = picked
        .iter()
        .all(|keys| keys.iter().map(|key| key.0).eq(at.iter().copied()))
        && picked.iter().flatten().all(|key| key.1.is_linear())
        && may_be_evenly_spaced(&at);
    if may_be_fast {
        let is_even = at.windows(2).all(|pair| pair[1] - pair[0] == at[1] - at[0]);
        let holds_by_nlerp = !fitted.is_path_named
            && is_even
            && samples.iter().all(|samples| {
                samples.is_written_alike
                    && at.windows(2).all(|pair| {
                        let segment = Try {
                            first: pair[0],
                            last: pair[1],
                            easing: Easing::Linear,
                            blend: Blend::Nlerp,
                            tolerance: TOLERANCE,
                        };
                        is_near(samples, &segment)
                    })
            });
        if !holds_by_nlerp {
            picked[0].last_mut().unwrap().1 = Easing::CubicInOut;
        }
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A joint's samples: at each, its translation and its Euler angles in
    /// degrees, both rounded to float32 as an FBX holds them.
    fn joint(count: usize, pose: impl Fn(usize) -> (Vec3, Vec3)) -> Samples {
        let rounded = |values: Vec3| values.map(|value| f64::from(value as f32));
        Samples::new((0..count).map(|sample| {
            let (translation, degrees) = pose(sample);
            Pose {
                translation: rounded(translation),
                rotation: math::euler([0, 1, 2], &rounded(degrees)),
            }
        }))
    }

    /// A joint that turns about X and slides along it between keys, each a
    /// sample, a value and the easing out of it.
    fn keyed(sample: usize, keys: &[(usize, f64, Easing)]) -> (Vec3, Vec3) {
        let index = keys
            .windows(2)
            .position(|pair| sample < pair[1].0)
            .unwrap_or(keys.len() - 2);
        let (from, to) = (keys[index], keys[index + 1]);
        let alpha = (sample - from.0) as f64 / (to.0 - from.0) as f64;
        let value = from.1 + (to.1 - from.1) * from.2.ease(alpha.min(1.0));
        ([value / 10.0, 0.0, 0.0], [value, 0.0, 0.0])
    }

    /// A number from -1 to 1 that is the same for the same sample.
    fn jitter(sample: usize) -> f64 {
        let hash = (sample as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 11;
        hash as f64 / (1u64 << 52) as f64 - 1.0
    }

    /// Joints that hold, ease, move straight, sway and shake, so that every
    /// part of the search has ends to find and ends to turn down.
    fn joints() -> Vec<Samples> {
        const COUNT: usize = 220;
        let keys = [
            (0, 0.0, Easing::Linear),
            (30, 40.0, Easing::CubicInOut),
            (40, 10.0, Easing::Linear),
            (150, 10.0, Easing::CubicOut),
            (170, -30.0, Easing::CubicIn),
            (195, 5.0, Easing::Linear),
            (COUNT - 1, 5.0, Easing::Linear),
        ];
        // A hold that leaves its pose for a moment, partway through a block.
        let nudged = [
            (0, 10.0, Easing::Linear),
            (130, 10.0, Easing::CubicInOut),
            (136, 12.0, Easing::CubicInOut),
            (142, 10.0, Easing::Linear),
            (COUNT - 1, 10.0, Easing::Linear),
        ];
        let sway = |sample: usize, size: f64| {
            let time = sample as f64;
            (
                [(time / 40.0).sin() * size / 40.0, 0.0, 0.0],
                [
                    (time / 37.0).sin() * size,
                    (time / 23.0 + 1.0).sin() * size * 0.75,
                    (time / 51.0).cos() * size / 2.0,
                ],
            )
        };
        vec![
            joint(COUNT, |sample| keyed(sample, &keys)),
            // Shaken by about float noise, which is 0.0003 degrees.
            joint(COUNT, |sample| {
                let (translation, [x, y, z]) = keyed(sample, &keys);
                (translation, [x + jitter(sample) * 0.0004, y, z])
            }),
            joint(COUNT, |sample| sway(sample, 20.0)),
            joint(COUNT, |sample| sway(sample, 0.5)),
            joint(COUNT, |sample| keyed(sample, &nudged)),
            // A hold whose ends score alike, then a sway no end fits.
            joint(COUNT, |sample| sway(sample.max(120), 20.0)),
            // Held where a key is read 0.01 degrees off, then turned away.
            joint(COUNT, |sample| {
                let turned = sample.saturating_sub(100) as f64 * 0.05;
                ([0.0; 3], [0.009 + turned, 0.0096, 0.0072])
            }),
            // Held where a key is read as rest, but for two samples that are
            // read as rest from further off than the tolerance allows.
            joint(COUNT, |sample| {
                let degrees = if sample % 60 == 0 { 0.007 } else { 0.002 };
                ([0.0; 3], [degrees, 0.0, 0.0])
            }),
        ]
    }

    /// `fitting` by trying every easing at every sample, but for a hold.
    fn plain_fitting(
        samples: &Samples,
        first: usize,
        last: usize,
        tolerance: Tolerance,
    ) -> Easings {
        let is_held = (first..=last).all(|sample| {
            let moved = samples.exact[first].distance(&samples.exact[sample]);
            moved.is_within(NOISE, STILL_SHARE)
        });
        if is_held && samples.chord(first, last).is_within(NOISE, CHORD_SHARE) {
            return Easings::ALL;
        }
        let segment = Segment::new(
            &samples.played[first],
            &samples.played[last],
            Blend::RotationVector,
        );
        let span = (last - first) as f64;
        let fits = |easing: Easing| {
            let is_near_at = |time: f64, target: &Turn| {
                let alpha = easing.ease(time / span);
                let tolerance = samples.tolerance_at(tolerance, first as f64 + time);
                segment.at(alpha).is_near(target, tolerance)
            };
            (first + 1..last)
                .all(|middle| is_near_at((middle - first) as f64, &samples.exact[middle]))
                && (!tolerance.is_between_checked
                    || (first..last).all(|middle| {
                        [Blend::Nlerp, Blend::RotationVector].iter().any(|&blend| {
                            let targets = samples.between(middle, blend);
                            BETWEEN.iter().zip(&targets).all(|(offset, target)| {
                                is_near_at((middle - first) as f64 + offset, target)
                            })
                        })
                    }))
        };
        let mut shapes = SHAPES.into_iter().filter(|&easing| fits(easing));
        let Some(preferred) = shapes.next() else {
            return Easings::NONE;
        };
        shapes
            .filter(|&shape| is_alike_between(&segment, first, last, preferred, shape))
            .fold(Easings::like(preferred), |easings, shape| {
                easings.union(Easings::like(shape))
            })
    }

    #[test]
    fn the_search_finds_the_ends_that_trying_every_segment_does() {
        for (index, samples) in joints().iter().enumerate() {
            let count = samples.exact.len();
            for tolerance in [NOISE, TOLERANCE, READ_TOLERANCE] {
                for first in (0..count).step_by(3) {
                    let found: Vec<Key> = ends(samples, first, tolerance).collect();
                    let plain: Vec<Key> = (first + 2..count)
                        .rev()
                        .map(|last| (last, plain_fitting(samples, first, last, tolerance)))
                        .filter(|(_, easings)| *easings != Easings::NONE)
                        .collect();
                    assert_eq!(found, plain, "joint {index} from {first}");
                }
            }
        }
    }

    #[test]
    fn the_best_end_is_the_one_scoring_every_end_picks() {
        let shared: BTreeMap<usize, usize> = [(30, 2), (40, 1), (100, 3), (150, 1), (195, 2)]
            .into_iter()
            .collect();
        for (index, samples) in joints().iter().enumerate() {
            let count = samples.exact.len();
            for shared in [&BTreeMap::new(), &shared] {
                let mut search = Search::new(samples);
                for first in 0..count - 1 {
                    let plain = ends(samples, first, NOISE)
                        .take(LOOKAHEAD)
                        .map(|(last, easings)| {
                            let shared_count = shared.get(&last).copied().unwrap_or(0);
                            let error = noise_error(samples, first, last, easings);
                            let after = ends(samples, last, NOISE).next();
                            let score = match after {
                                _ if last + 1 == count => (count, true, shared_count, -error),
                                Some((reach, after)) => (
                                    reach,
                                    false,
                                    shared_count,
                                    -error - noise_error(samples, last, reach, after),
                                ),
                                None => (last, true, shared_count, -error),
                            };
                            ((last, easings), score)
                        })
                        .max_by(|(_, a), (_, b)| {
                            (a.0, a.1, a.2)
                                .cmp(&(b.0, b.1, b.2))
                                .then(a.3.total_cmp(&b.3))
                        })
                        .map(|(end, _)| end);
                    assert_eq!(
                        search.best_exact(first, shared),
                        plain,
                        "joint {index} from {first}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_joint_still_for_longer_than_a_segment_is_keyed_in_between() {
        let samples = joint(3 * MAX_SPAN, |_| ([1.0, 2.0, 3.0], [10.0, 20.0, 30.0]));
        let (keys, _) = fit_joint(
            &mut Search::new(&samples),
            &BTreeMap::new(),
            Origin::Unknown,
        );
        let at: Vec<usize> = keys.iter().map(|key| key.0).collect();
        assert_eq!(at.len(), 4, "{at:?}");
        assert!(
            at.windows(2).all(|pair| pair[1] - pair[0] <= MAX_SPAN),
            "{at:?}"
        );
        assert_eq!((at[0], at[3]), (0, 3 * MAX_SPAN - 1));
    }

    /// A joint that turns `rate` degrees a sample up to a key at sample 10,
    /// with `bend` degrees more at sample 7 and less of it either side, turns
    /// `jump` degrees more by a key a frame later, and holds.
    fn turning(rate: f64, bend: f64, jump: f64) -> Samples {
        joint(20, |sample| {
            let time = sample.min(10) as f64;
            let bent = if sample <= 7 {
                time / 7.0
            } else {
                (10.0 - time) / 3.0
            };
            let jumped = if sample > 10 { jump } else { 0.0 };
            (
                [0.0; 3],
                [30.0 + rate * time + bend * bent + jumped, 0.0, 0.0],
            )
        })
    }

    /// A bend of 0.6 of float noise: one segment to sample 10 is within float
    /// noise, and two that meet at sample 7 are nearer.
    const BEND: f64 = 0.00017;

    #[test]
    fn an_end_the_next_key_is_a_frame_after_is_taken_over_one_that_reaches_it() {
        let samples = turning(1.0, BEND, 50.0);
        let fits = fitting(&samples, 0, 10, NOISE, 0);
        assert_eq!(fits, Easings::like(Easing::Linear));
        assert!(noise_error(&samples, 0, 10, fits) > 0.5);
        assert!(
            noise_error(&samples, 0, 7, fits) + noise_error(&samples, 7, 10, fits) < 0.1,
            "the two segments are no nearer than the one"
        );

        let (keys, _) = fit_joint(
            &mut Search::new(&samples),
            &BTreeMap::new(),
            Origin::Unknown,
        );
        let at: Vec<usize> = keys.iter().map(|key| key.0).collect();
        assert_eq!(at, [0, 10, 11, 19]);
    }

    /// The first joint moves far enough for a key to count only up to its
    /// bend. Keyed there, it would draw the second joint to that sample, and
    /// be drawn itself to the second's key at sample 10.
    #[test]
    fn joints_don_t_follow_one_to_a_key_it_doesn_t_keep() {
        let joints = [turning(0.06, BEND, 0.2), turning(1.0, 0.0, 50.0)];
        let fitted = fit(&joints, 20, None);
        assert!(!fitted.is_fast_path);
        for (index, keys) in fitted.joints.iter().enumerate() {
            let at: Vec<usize> = keys.iter().map(|key| key.0).collect();
            assert_eq!(at, [0, 10, 11, 19], "joint {index}");
        }
    }

    #[test]
    fn a_clip_is_fitted_for_the_path_named_or_the_one_of_fewer_poses() {
        // A joint that jumps about, which either path keys at each of its 12
        // samples, and one that turns steadily, which the normal path keys at
        // its ends.
        let jumping = || {
            joint(12, |sample| {
                ([0.0; 3], [5.0 * (sample * sample % 7) as f64, 0.0, 0.0])
            })
        };
        let steady = || joint(12, |sample| ([0.0; 3], [sample as f64, 0.0, 0.0]));
        let poses = |fitted: &Fitted| -> usize { fitted.joints.iter().map(Vec::len).sum() };

        let both = [jumping(), steady()];
        let fast = fit(&both, 12, Some(Blend::Nlerp));
        assert!(fast.is_fast_path);
        assert_eq!(poses(&fast), 24);
        for named in [Some(Blend::RotationVector), None] {
            let normal = fit(&both, 12, named);
            assert!(!normal.is_fast_path);
            assert_eq!(poses(&normal), 14);
        }

        // Alone, the first joint has 12 poses on either path.
        let alone = [jumping()];
        assert!(fit(&alone, 12, Some(Blend::Nlerp)).is_fast_path);
        for named in [Some(Blend::RotationVector), None] {
            let normal = fit(&alone, 12, named);
            assert!(!normal.is_fast_path);
            assert_eq!(poses(&normal), 12);
        }
    }

    /// The matrix of a rotation vector.
    fn matrix(vector: &Vec3) -> Mat3 {
        let [w, x, y, z] = math::from_rotation_vector(vector);
        [
            [
                1.0 - 2.0 * (y * y + z * z),
                2.0 * (x * y - w * z),
                2.0 * (x * z + w * y),
            ],
            [
                2.0 * (x * y + w * z),
                1.0 - 2.0 * (x * x + z * z),
                2.0 * (y * z - w * x),
            ],
            [
                2.0 * (x * z - w * y),
                2.0 * (y * z + w * x),
                1.0 - 2.0 * (x * x + y * y),
            ],
        ]
    }

    /// A thousand rotations about scattered axes, by angles spread from
    /// `low` to `high` degrees.
    fn turns(low: f64, high: f64) -> impl Iterator<Item = Mat3> {
        (0..1000).map(move |turn| {
            let axis = [1, 2, 3].map(|part| jitter(turn * 4 + part));
            let degrees = low + (high - low) * (jitter(turn * 4) + 1.0) / 2.0;
            let length = math::length(&axis);
            matrix(&axis.map(|part| part / length * degrees.to_radians()))
        })
    }

    /// A rotation `turn` radians off the one `vector` is of, about an axis
    /// that `seed` picks.
    fn nudged(vector: &Vec3, turn: f64, seed: usize) -> Mat3 {
        let axis = [1, 2, 3].map(|part| jitter(seed * 4 + part));
        let length = math::length(&axis);
        math::mul(
            &matrix(&axis.map(|part| part / length * turn)),
            &matrix(vector),
        )
    }

    #[test]
    fn a_key_roblox_read_is_read_the_same_when_written_again() {
        // Where the angle is read coarsely, and at half a turn, where the
        // axis is read from the diagonal. Then up to half a turn, where the
        // axis is read coarsely too: a key there is read within half of
        // float noise of what was read of it before, on the grid or off it.
        let near = NOISE.rotation / 2.0;
        let bands = [
            (0.01, 0.2, 0.000001),
            (0.2, 5.0, 0.000001),
            (180.0, 180.0, 0.000001),
            (170.0, 179.5, near),
            (179.5, 179.99, near),
            (179.99, 180.0, near),
        ];
        let apart = |one: &Vec3, other: &Vec3| {
            math::angle_between(
                &math::from_rotation_vector(one),
                &math::from_rotation_vector(other),
            )
        };
        let read_again =
            |read: &Vec3| math::axis_angle(&written(&matrix(read), Blend::RotationVector));
        for (low, high, near) in bands {
            for rotation in turns(low, high) {
                let read = math::axis_angle(&written(&rotation, Blend::RotationVector));
                let again = read_again(&read);
                let moved = apart(&read, &again);
                assert!(
                    moved <= near,
                    "{read:?} is read as {again:?}, {moved} radians off"
                );
                let settled = apart(&again, &read_again(&again));
                assert!(
                    settled <= near,
                    "{again:?} is read {settled} radians off the third time"
                );
            }
        }
    }

    #[test]
    fn a_key_near_half_a_turn_is_read_as_near_as_roblox_reads_its_angle() {
        for rotation in turns(179.0, 180.0).chain(turns(179.9, 180.0)) {
            let cosine = 0.5 * (rotation[0][0] + rotation[1][1] + rotation[2][2] - 1.0);
            let angle = cosine.acos();
            // The angles Roblox reads either side of it: their cosines are
            // whole steps of `GRID` from -1.
            let steps = (1.0 + cosine) / GRID;
            let nearest = [steps.floor(), steps.ceil()]
                .map(|steps| ((steps * GRID - 1.0).acos() - angle).abs())
                .into_iter()
                .fold(f64::MAX, f64::min);
            let written = written(&rotation, Blend::RotationVector);
            let error = read_error(&written, &math::quat_from_mat(&rotation));
            // The axis is read within 0.003 degrees, as near as the grid
            // has one.
            assert!(
                error <= nearest + 0.00005,
                "{error} radians off, where the angle is read {nearest} off"
            );
        }
    }

    #[test]
    fn a_joint_held_near_half_a_turn_comes_back_keyed_at_its_ends() {
        const COUNT: usize = 30;
        for (index, rotation) in turns(179.0, 180.0).step_by(5).enumerate() {
            // What Roblox reads of a key there, baked at every sample with
            // float noise, as the export of a sequence that holds it is.
            let read = math::axis_angle(&written(&rotation, Blend::RotationVector));
            let samples = Samples::new((0..COUNT).map(|sample| Pose {
                translation: [0.0; 3],
                rotation: nudged(
                    &read,
                    0.0000002 * jitter(index * 31 + sample),
                    index * 57 + sample,
                ),
            }));
            let moved = math::angle_between(
                &samples.played[0].rotation,
                &math::from_rotation_vector(&read),
            );
            assert!(moved <= NOISE.rotation + 0.0000002, "{moved} radians");
            for origin in [Origin::Unknown, Origin::Keys, Origin::Curves] {
                let (keys, _) = fit_joint(&mut Search::new(&samples), &BTreeMap::new(), origin);
                let at: Vec<usize> = keys.iter().map(|key| key.0).collect();
                assert_eq!(at, [0, COUNT - 1], "rotation {index}");
            }
        }
    }

    #[test]
    fn keys_written_for_the_normal_path_alone_are_kept_off_the_fast_path() {
        // Two samples a hundredth of a degree apart, which Linear keys play
        // on either path.
        let turned = |degrees: f64| {
            Samples::new([0.0, 0.01].into_iter().map(|more| Pose {
                translation: [0.0; 3],
                rotation: matrix(&[0.6, 0.0, 0.8].map(|axis| axis * (degrees + more).to_radians())),
            }))
        };
        let last_easing = |samples: Samples, is_path_named: bool| {
            let linear = Easings::of(Easing::Linear);
            let fitted = Fitted {
                joints: vec![vec![(0, linear), (1, linear)]],
                is_fast_path: false,
                is_path_named,
            };
            pick_easings(&fitted, &[], &[samples])[0][1].1
        };
        assert!(turned(120.0).is_written_alike);
        assert_eq!(last_easing(turned(120.0), false), Easing::Linear);
        assert!(!turned(179.95).is_written_alike);
        assert_eq!(last_easing(turned(179.95), false), Easing::CubicInOut);
        // A clip whose file names the normal path is always kept off the
        // fast one.
        assert_eq!(last_easing(turned(120.0), true), Easing::CubicInOut);
    }

    #[test]
    fn a_key_is_written_as_its_rotation_with_the_diagonal_stepped() {
        let read_error = |matrix: &Mat3, rotation: &Mat3| {
            let read = math::from_rotation_vector(&math::axis_angle(matrix));
            math::angle_between(&read, &math::quat_from_mat(rotation))
        };
        let step = |value: f32, steps: i8| {
            (0..steps.unsigned_abs()).fold(value, |value, _| {
                if steps > 0 {
                    value.next_up()
                } else {
                    value.next_down()
                }
            })
        };
        for (low, high) in [(0.0, 5.0), (5.0, 175.0), (175.0, 180.0)] {
            for rotation in turns(low, high) {
                // Short of 175 degrees a key is written alike for both
                // paths. Past it, one for the normal path may be on a grid.
                let normal = super::written(&rotation, Blend::RotationVector);
                let written = written(&rotation, Blend::Nlerp);
                if high <= 175.0 {
                    assert_eq!(normal, written);
                }
                for entry in normal.iter().flatten() {
                    assert_eq!(f64::from(*entry as f32), *entry);
                    assert!(entry.abs() <= 1.0);
                }
                let rounded = rotation.map(|row| row.map(|value| f64::from(value as f32)));
                assert!(read_error(&written, &rotation) <= read_error(&rounded, &rotation));
                for row in 0..3 {
                    for column in 0..3 {
                        let own = rotation[row][column] as f32;
                        let entry = written[row][column] as f32;
                        assert_eq!(f64::from(entry), written[row][column]);
                        if row == column {
                            assert!(
                                (step(own, -2)..=step(own, 2)).contains(&entry),
                                "{entry} is over two steps from {own}"
                            );
                            assert!(entry.abs() <= 1.0);
                        } else {
                            assert_eq!(entry, own);
                        }
                    }
                }
            }
        }
        for blend in [Blend::RotationVector, Blend::Nlerp] {
            assert_eq!(written(&math::IDENTITY, blend), math::IDENTITY);
        }
    }

    #[test]
    fn a_joint_held_where_a_key_is_read_coarsely_is_keyed_at_its_ends() {
        // 0.015 degrees is read as no turn or as 0.028 degrees, either of
        // them further off than the tolerance.
        let samples = joint(100, |_| ([0.0; 3], [0.009, 0.0096, 0.0072]));
        assert!(samples.read_errors[0] > TOLERANCE.rotation);
        for origin in [Origin::Unknown, Origin::Keys, Origin::Curves] {
            let (keys, evidence) = fit_joint(&mut Search::new(&samples), &BTreeMap::new(), origin);
            let at: Vec<usize> = keys.iter().map(|key| key.0).collect();
            assert_eq!(at, [0, 99]);
            assert_eq!((evidence.keys, evidence.curves), (0, 0));
        }
    }

    #[test]
    fn a_joint_stops_where_other_joints_have_keys_only_if_still_or_bent_there() {
        let shared: BTreeMap<usize, usize> = [(7, 1), (13, 2)].into_iter().collect();
        let still = joint(20, |_| ([1.0, 2.0, 3.0], [10.0, 20.0, 30.0]));
        // A twentieth of a degree over the clip, straight: 170 times float
        // noise.
        let turning = joint(20, |sample| {
            ([0.0; 3], [30.0 + 0.0025 * sample as f64, 0.0, 0.0])
        });
        // Two ten-thousandths of a stud over the clip, 100 times float noise,
        // through a key at `key` that it plays `share` of float noise off
        // without.
        let bent = |key: usize, share: f64| {
            joint(20, move |sample| {
                let rise = if sample < key {
                    sample as f64 / key as f64
                } else {
                    (19 - sample) as f64 / (19 - key) as f64
                };
                let slide = 0.0002 * sample as f64 / 19.0 + share * NOISE.translation * rise;
                ([0.0, slide - 0.0019, 0.0], [0.0; 3])
            })
        };
        for origin in [Origin::Unknown, Origin::Keys, Origin::Curves] {
            let keys_at = |samples: &Samples| -> Vec<usize> {
                let (keys, _) = fit_joint(&mut Search::new(samples), &shared, origin);
                keys.iter().map(|key| key.0).collect()
            };
            assert_eq!(keys_at(&still), [0, 7, 13, 19]);
            assert_eq!(keys_at(&turning), [0, 19]);
            assert_eq!(keys_at(&bent(13, 0.75)), [0, 13, 19]);
            assert_eq!(keys_at(&bent(13, 0.25)), [0, 19]);
            // A key where no other joint has one leaves the segment within
            // half of float noise at the samples where they do.
            assert_eq!(keys_at(&bent(10, 0.6)), [0, 19]);
        }
    }

    #[test]
    fn joints_are_fitted_in_order() {
        for count in [0, 1, 7, 1000] {
            let mut joints: Vec<usize> = (0..count).map(|joint| joint * 2).collect();
            let fits = each_joint(&mut joints, |index, joint| (index, *joint));
            let expected: Vec<(usize, usize)> =
                (0..count).map(|joint| (joint, joint * 2)).collect();
            assert_eq!(fits, expected);
        }
    }
}
