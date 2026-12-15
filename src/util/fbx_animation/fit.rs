//! Fits Roblox keys to each joint's samples, against how Roblox plays a
//! KeyframeSequence, as measured in Studio:
//!
//! - A joint's keys are the poses of it with a weight above 0. It holds before
//!   its first key and after its last.
//! - The first key's easing shapes each segment. Pose `In` is TweenService's
//!   `Out` (it starts fast), and Pose `Out` is TweenService's `In`.
//! - The translation is lerped. The rotation is blended as a rotation vector:
//!   the second key's quaternion is put on the first's side, each key's axis
//!   times angle (the angle up to 360 degrees) is lerped, and turned back.
//! - A sequence that is all Linear, keys every joint in every keyframe or in
//!   none, and has every gap between keyframes within 5% of the mean gap
//!   takes a fast path: it blends its quaternions by nlerp instead, and plays
//!   its keyframes evenly spaced, whatever their times. A gap 6% off the mean
//!   keeps it off that path.

use super::{
    Pose,
    math::{self, Quat, Vec3},
};
use std::{cmp::Ordering, collections::BTreeMap, num::NonZero, thread};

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
}

/// A segment only near the samples, not the one they were baked from, must
/// be near between them too.
const TOLERANCE: Tolerance = Tolerance {
    translation: TRANSLATION_TOLERANCE,
    rotation: ROTATION_TOLERANCE,
    is_between_checked: true,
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
};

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

    /// The pose as Roblox reads it back from the float32 CFrame written. The
    /// quaternion's sign, which decides the way a rotation vector blend turns,
    /// is the one Roblox finds from those numbers.
    pub fn played(pose: &Pose) -> Self {
        let round = |value: f64| f64::from(value as f32);
        Self {
            translation: pose.translation.map(round),
            rotation: math::quat_from_mat(&pose.rotation.map(|row| row.map(round))),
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
    played: Vec<Turn>,
    /// Each played rotation as a rotation vector, and its negation as one: a
    /// segment blends to whichever is on its first key's side.
    vectors: Vec<[Vec3; 2]>,
    /// How far each played pose is from the exact sample before it.
    behind: Vec<Distance>,
    /// How far each `BLOCK` of exact samples strays from its first, at most.
    spreads: Vec<Distance>,
}

/// Where between two samples `Samples::between` is.
const BETWEEN: [f64; 3] = [0.25, 0.5, 0.75];

/// How many samples `Samples::spreads` measures together.
const BLOCK: usize = 64;

/// A joint holds still from a key while its samples stay within this share
/// of the tolerance of the key's pose, and to a key within `CHORD_SHARE` of
/// float noise of it. Every easing between two such keys then plays within
/// the tolerance, and alike, with a tenth of it to spare for rounding.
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
        let (exact, played): (Vec<Turn>, Vec<Turn>) = poses
            .map(|pose| (Turn::exact(&pose), Turn::played(&pose)))
            .unzip();
        let vectors = played
            .iter()
            .map(|turn| {
                [turn.rotation, turn.rotation.map(|x| -x)]
                    .map(|rotation| math::rotation_vector(&rotation))
            })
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
            behind,
            spreads,
        }
    }

    /// Whether every pose can be written: one too far for a float32 can't.
    pub fn is_finite(&self) -> bool {
        self.played
            .iter()
            .all(|turn| turn.translation.iter().all(|value| value.is_finite()))
    }

    /// The exact pose a quarter, half and three quarters of the way from a
    /// sample to the next by nlerp, as the fast path plays two keys a sample
    /// apart, and within float noise of the normal path.
    fn between(&self, sample: usize) -> [Turn; 3] {
        let (from, to) = (&self.exact[sample], &self.exact[sample + 1]);
        let to_rotation = math::same_side(&from.rotation, &to.rotation);
        BETWEEN.map(|alpha| Turn {
            translation: math::lerp(&from.translation, &to.translation, alpha),
            rotation: math::nlerp(&from.rotation, &to_rotation, alpha),
        })
    }

    /// Whether the key at `last` is blended to as its negation, the one on
    /// the side of the key at `first`.
    fn is_flipped(&self, first: usize, last: usize) -> bool {
        math::dot(&self.played[first].rotation, &self.played[last].rotation) < 0.0
    }

    /// What Roblox plays between keys at two samples.
    fn segment(&self, first: usize, last: usize, blend: Blend) -> Segment {
        let (from, to) = (self.played[first], self.played[last]);
        let is_flipped = self.is_flipped(first, last);
        Segment {
            from,
            to: Turn {
                translation: to.translation,
                rotation: if is_flipped {
                    to.rotation.map(|x| -x)
                } else {
                    to.rotation
                },
            },
            vectors: (blend == Blend::RotationVector).then(|| {
                (
                    self.vectors[first][0],
                    self.vectors[last][usize::from(is_flipped)],
                )
            }),
        }
    }

    /// How far the blend between keys at two samples goes: between their
    /// translations, and between the rotation vectors it lerps. A pose it
    /// plays at a share of the way is no farther than that share of this
    /// from the first key, in studs and in radians.
    fn chord(&self, first: usize, last: usize) -> Distance {
        let to = &self.vectors[last][usize::from(self.is_flipped(first, last))];
        Distance {
            translation: math::length(&math::sub(
                &self.played[last].translation,
                &self.played[first].translation,
            )),
            rotation: math::length(&math::sub(to, &self.vectors[first][0])),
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
        let needed = ahead.max(self.behind[last]);
        needed.translation - tolerance.translation <= share * chord.translation + SLACK.translation
            && needed.rotation - tolerance.rotation <= share * chord.rotation + SLACK.rotation
    }

    /// The last sample up to which every exact one from `first` on is within
    /// `STILL_SHARE` of `tolerance` of the key at `first`, and `first` when
    /// its own isn't. A block that is still by its spread is passed whole.
    fn still_until(&self, first: usize, tolerance: Tolerance) -> usize {
        let key = &self.played[first];
        let is_still = |distance: Distance| distance.is_within(tolerance, STILL_SHARE);
        if !is_still(key.distance(&self.exact[first])) {
            return first;
        }
        let limit = self.limit(first);
        let mut sample = first;
        while sample < limit {
            let next = sample + 1;
            let to_next = key.distance(&self.exact[next]);
            let is_block_still = next.is_multiple_of(BLOCK)
                && next + BLOCK - 1 <= limit
                && is_still(to_next.plus(self.spreads[next / BLOCK]));
            if is_block_still {
                sample = next + BLOCK - 1;
            } else if is_still(to_next) {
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
    from: Turn,
    to: Turn,
    vectors: Option<(Vec3, Vec3)>,
}

impl Segment {
    /// What Roblox plays between two keys that aren't a clip's samples.
    #[cfg(test)]
    pub fn new(from: &Turn, to: &Turn, blend: Blend) -> Self {
        let to = Turn {
            translation: to.translation,
            rotation: math::same_side(&from.rotation, &to.rotation),
        };
        let vectors = (blend == Blend::RotationVector).then(|| {
            (
                math::rotation_vector(&from.rotation),
                math::rotation_vector(&to.rotation),
            )
        });
        Self {
            from: *from,
            to,
            vectors,
        }
    }

    /// The pose at `alpha`, already eased.
    pub fn at(&self, alpha: f64) -> Turn {
        Turn {
            translation: math::lerp(&self.from.translation, &self.to.translation, alpha),
            rotation: match &self.vectors {
                Some((from, to)) => math::from_rotation_vector(&math::lerp(from, to, alpha)),
                None => math::nlerp(&self.from.rotation, &self.to.rotation, alpha),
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
fn plays_near(samples: &Samples, segment: &Segment, span: &Try) -> bool {
    let Try {
        first,
        last,
        easing,
        tolerance,
        ..
    } = *span;
    let span = (last - first) as f64;
    let is_near_at = |middle: usize| {
        let alpha = easing.ease((middle - first) as f64 / span);
        segment.at(alpha).is_near(&samples.exact[middle], tolerance)
    };
    let is_near_between = |middle: usize| {
        BETWEEN
            .iter()
            .zip(samples.between(middle))
            .all(|(offset, target)| {
                let alpha = easing.ease((middle - first) as f64 / span + offset / span);
                segment.at(alpha).is_near(&target, tolerance)
            })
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
/// `still_until` is the sample the joint holds still until from `first`
/// (`Samples::still_until`). Up to there, keys the same within float noise
/// take every easing, and no sample between them needs a look.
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
        .filter(move |&last| samples.can_reach(first, last, ahead, tolerance))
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
    /// Each sample's farthest end within the tolerance.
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
        self.approximate[first].get(first, || ends(samples, first, TOLERANCE).next())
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
/// first. A joint that hardly moves up to the end taken stops instead at the
/// first sample where other joints have keys, if it can, so it keys where
/// the rest do.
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
            let still_until = samples.still_until(first, NOISE);
            shared
                .range(first + 1..end.0)
                .filter(|(_, count)| **count > 0)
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

/// Whether a joint stays within float noise of where it starts.
fn is_still(samples: &Samples) -> bool {
    (1..samples.exact.len()).all(|last| {
        !is_moving(samples, 0, last) && {
            let (from, to) = (&samples.exact[0], &samples.exact[last]);
            Turn::is_near(from, to, NOISE)
        }
    })
}

/// The widest even spacing, in samples, at which Linear keys on every joint
/// play within float noise of every sample by nlerp, as Roblox's fast path
/// blends them.
fn fast_path_step(joints: &[Samples], count: usize) -> usize {
    (2..count)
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
        .unwrap_or(1)
}

pub struct Fitted {
    /// Each joint's keys, in the order the joints were given.
    pub joints: Vec<Vec<Key>>,
    /// Whether the keys are for Roblox's fast path: every joint keyed alike,
    /// evenly spaced, and to be Linear.
    pub is_fast_path: bool,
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

/// Fits keys to `count` samples of each joint, on whichever of Roblox's two
/// paths needs fewer poses, the normal path on a tie, as it keeps easings.
/// The fast path is also taken when the clip isn't baked from keys on the
/// normal path and its keys don't play like nlerp between samples: a sequence
/// baked from the fast path keyed at every frame.
pub fn fit(joints: &[Samples], count: usize) -> Fitted {
    // Fitted once to learn what the clip was baked from: keys, if its joints
    // show more samples of keys than of curves. A clip from curves is then
    // fitted as one.
    let mut searches: Vec<Search> = joints.iter().map(Search::new).collect();
    let alone = BTreeMap::new();
    let fit_alone = |searches: &mut [Search], origin: Origin| -> (Vec<Vec<Key>>, Vec<Evidence>) {
        each_joint(searches, |_, search| fit_joint(search, &alone, origin))
            .into_iter()
            .unzip()
    };
    let (unknown_keys, evidence) = fit_alone(&mut searches, Origin::Unknown);
    let shown = |part: fn(&Evidence) -> usize| evidence.iter().map(part).sum::<usize>();
    let (origin, first_keys) =
        if shown(|evidence| evidence.keys) > shown(|evidence| evidence.curves) {
            (Origin::Keys, unknown_keys)
        } else {
            (Origin::Curves, fit_alone(&mut searches, Origin::Curves).0)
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
    let normal: Vec<Vec<Key>> = each_joint(&mut searches, |index, search| {
        let mut shared = keyed.clone();
        for sample in &own_keys[index] {
            *shared.get_mut(sample).unwrap() -= 1;
        }
        fit_joint(search, &shared, origin).0
    });

    let step = fast_path_step(joints, count);
    let fast: Vec<Key> = (0..count)
        .step_by(step)
        .map(|sample| (sample, Easings::of(Easing::Linear)))
        .collect();
    let is_fast_needed = origin == Origin::Curves
        && !joints.iter().all(is_still)
        && !joints.iter().zip(&normal).all(|(samples, keys)| {
            keys.windows(2).all(|pair| {
                let segment = Try {
                    first: pair[0].0,
                    last: pair[1].0,
                    easing: preferred(pair[0].1),
                    blend: Blend::RotationVector,
                    tolerance: TOLERANCE,
                };
                is_near(samples, &segment)
            })
        });
    if fast.len() * joints.len() < normal.iter().map(Vec::len).sum() || is_fast_needed {
        return Fitted {
            joints: vec![fast; joints.len()],
            is_fast_path: true,
        };
    }
    Fitted {
        joints: normal,
        is_fast_path: false,
    }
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
/// Roblox's fast path, and the fitted joints don't play within the tolerance
/// there, the last key of the first joint is made Cubic, which shapes nothing
/// and keeps the sequence off that path. Keys fitted on the normal path play
/// there only if they are evenly spaced, as the fast path moves the others.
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
        let holds_by_nlerp = is_even
            && samples.iter().all(|samples| {
                at.windows(2).all(|pair| {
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
        ]
    }

    /// `fitting` by trying every easing at every sample.
    fn plain_fitting(
        samples: &Samples,
        first: usize,
        last: usize,
        tolerance: Tolerance,
    ) -> Easings {
        let segment = Segment::new(
            &samples.played[first],
            &samples.played[last],
            Blend::RotationVector,
        );
        let span = (last - first) as f64;
        let fits = |easing: Easing| {
            let is_near_at = |time: f64, target: &Turn| {
                let alpha = easing.ease(time / span);
                segment.at(alpha).is_near(target, tolerance)
            };
            (first + 1..last)
                .all(|middle| is_near_at((middle - first) as f64, &samples.exact[middle]))
                && (!tolerance.is_between_checked
                    || (first..last).all(|middle| {
                        BETWEEN
                            .iter()
                            .zip(samples.between(middle))
                            .all(|(offset, target)| {
                                is_near_at((middle - first) as f64 + offset, &target)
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
            for tolerance in [NOISE, TOLERANCE] {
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
        let fitted = fit(&joints, 20);
        assert!(!fitted.is_fast_path);
        for (index, keys) in fitted.joints.iter().enumerate() {
            let at: Vec<usize> = keys.iter().map(|key| key.0).collect();
            assert_eq!(at, [0, 10, 11, 19], "joint {index}");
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
