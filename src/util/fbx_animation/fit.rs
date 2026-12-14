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
//!   none, and is evenly spaced blends its quaternions by nlerp instead.

use super::{
    Pose,
    math::{self, Quat, Vec3},
};
use std::collections::BTreeMap;

/// A played pose may be this far from the sample it stands for, in the units
/// of the bones' translation (studs).
pub const TRANSLATION_TOLERANCE: f64 = 0.00005;
/// The same for rotation, in radians (0.0057 degrees).
pub const ROTATION_TOLERANCE: f64 = 0.0001;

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
}

/// One joint's samples, exact and as Roblox reads them back once written,
/// and a quarter, half and three quarters of the way between each two by
/// nlerp, as the fast path plays two keys a sample apart, and within float
/// noise of the normal path.
pub struct Samples {
    exact: Vec<Turn>,
    played: Vec<Turn>,
    between: Vec<[Turn; 3]>,
}

/// Where between two samples `Samples::between` is.
const BETWEEN: [f64; 3] = [0.25, 0.5, 0.75];

impl Samples {
    pub fn new<'a>(poses: impl Iterator<Item = &'a Pose>) -> Self {
        let (exact, played): (Vec<Turn>, Vec<Turn>) = poses
            .map(|pose| (Turn::exact(pose), Turn::played(pose)))
            .unzip();
        let between = exact
            .windows(2)
            .map(|pair| {
                BETWEEN.map(|alpha| Turn {
                    translation: math::lerp(&pair[0].translation, &pair[1].translation, alpha),
                    rotation: math::nlerp(
                        &pair[0].rotation,
                        &math::same_side(&pair[0].rotation, &pair[1].rotation),
                        alpha,
                    ),
                })
            })
            .collect();
        Self {
            exact,
            played,
            between,
        }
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

/// Whether the segment plays near every sample between its keys. The middle
/// one is tried first, as it's the one most likely off.
fn is_near(samples: &Samples, segment: &Try) -> bool {
    let Try {
        first,
        last,
        easing,
        blend,
        tolerance,
    } = *segment;
    let segment = Segment::new(&samples.played[first], &samples.played[last], blend);
    let span = (last - first) as f64;
    let is_near_at = |middle: usize| {
        let alpha = easing.ease((middle - first) as f64 / span);
        segment.at(alpha).is_near(&samples.exact[middle], tolerance)
    };
    let is_near_between = |middle: usize| {
        BETWEEN
            .iter()
            .zip(&samples.between[middle])
            .all(|(offset, target)| {
                let alpha = easing.ease((middle - first) as f64 / span + offset / span);
                segment.at(alpha).is_near(target, tolerance)
            })
    };
    let center = (first + last) / 2;
    (center == first || is_near_at(center))
        && (first + 1..last).all(is_near_at)
        && (!tolerance.is_between_checked || (first..last).all(is_near_between))
}

/// Whether two easings of the segment from `first` to `last` play alike,
/// within float noise, halfway between each two samples.
fn is_alike_between(samples: &Samples, first: usize, last: usize, a: Easing, b: Easing) -> bool {
    let segment = Segment::new(
        &samples.played[first],
        &samples.played[last],
        Blend::RotationVector,
    );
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
fn fitting(samples: &Samples, first: usize, last: usize, tolerance: Tolerance) -> Easings {
    let mut shapes = SHAPES.into_iter().filter(|&easing| {
        let segment = Try {
            first,
            last,
            easing,
            blend: Blend::RotationVector,
            tolerance,
        };
        is_near(samples, &segment)
    });
    let Some(preferred) = shapes.next() else {
        return Easings::NONE;
    };
    shapes
        .filter(|&shape| is_alike_between(samples, first, last, preferred, shape))
        .fold(Easings::like(preferred), |easings, shape| {
            easings.union(Easings::like(shape))
        })
}

/// The samples after `first`, farthest first, that some easing reaches within
/// `tolerance`, and the easings that do.
fn ends(
    samples: &Samples,
    first: usize,
    tolerance: Tolerance,
) -> impl Iterator<Item = (usize, Easings)> + '_ {
    (first + 2..samples.exact.len())
        .rev()
        .map(move |last| (last, fitting(samples, first, last, tolerance)))
        .filter(|(_, easings)| *easings != Easings::NONE)
}

/// How many of the farthest exact ends are weighed against each other.
const LOOKAHEAD: usize = 64;

/// A joint's key: the sample it's at, and the easings it can take.
pub type Key = (usize, Easings);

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
    let segment = Segment::new(
        &samples.played[first],
        &samples.played[last],
        Blend::RotationVector,
    );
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

/// A joint's keys on Roblox's normal path. From each key the next is one that
/// some easing reaches within float noise. Of those, it's the one the segment
/// after it reaches farthest from, then the one whose two segments play
/// nearest the samples. A joint still before a key, which eases out of it
/// slowly, fits a sample or two past it within float noise, and the segment
/// after doesn't; a joint that hardly moves fits past its key too, but less
/// near. Of ends alike so far, the one where `shared` has the most other
/// joints keyed is taken first. A joint that hardly moves up to the end
/// taken stops instead at the first sample where other joints have keys, if
/// it can, so it keys where the rest do.
///
/// Failing that, a joint baked from keys, which `is_baked` says or which
/// has moved along a segment within float noise, takes the next sample as
/// its next key. Any other takes the farthest end within the tolerance, and
/// failing that, the next sample.
fn fit_joint(
    samples: &Samples,
    shared: &BTreeMap<usize, usize>,
    is_baked: bool,
) -> (Vec<Key>, bool) {
    let count = samples.exact.len();
    // The farthest exact end from each sample, found once.
    let mut farthest: Vec<Option<Option<Key>>> = vec![None; count];
    let mut score = |first: usize, (last, easings): Key| -> (usize, usize, f64) {
        let is_shared = shared.get(&last).copied().unwrap_or(0);
        let error = noise_error(samples, first, last, easings);
        if last + 1 == count {
            return (count, is_shared, -error);
        }
        let after = *farthest[last].get_or_insert_with(|| ends(samples, last, NOISE).next());
        match after {
            Some((reach, after)) => (
                reach,
                is_shared,
                -error - noise_error(samples, last, reach, after),
            ),
            None => (last, is_shared, -error),
        }
    };

    let mut keys = Vec::new();
    let mut first = 0;
    let mut is_baked = is_baked;
    while first + 1 < count {
        let exact = ends(samples, first, NOISE)
            .take(LOOKAHEAD)
            .map(|end| (end, score(first, end)))
            .max_by(|(_, a), (_, b)| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.total_cmp(&b.2)))
            .map(|(end, _)| end)
            .map(|end| {
                if is_moving(samples, first, end.0) {
                    return end;
                }
                shared
                    .range(first + 1..end.0)
                    .filter(|(_, count)| **count > 0)
                    .find_map(|(&last, _)| {
                        let easings = if last == first + 1 {
                            Easings::like(Easing::Linear)
                        } else {
                            fitting(samples, first, last, NOISE)
                        };
                        (easings != Easings::NONE).then_some((last, easings))
                    })
                    .unwrap_or(end)
            });
        if let Some((last, _)) = exact {
            is_baked |= is_moving(samples, first, last);
        }
        let step = (first + 1, Easings::like(Easing::Linear));
        let next = exact
            .or_else(|| {
                if is_baked {
                    return Some(step);
                }
                ends(samples, first, TOLERANCE).next()
            })
            .unwrap_or(step);
        keys.push((first, next.1));
        first = next.0;
    }
    // The last key's easing shapes nothing.
    keys.push((count - 1, Easings::ALL));
    (keys, is_baked)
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

/// `fit` of each joint, by index, the joints fitted side by side.
fn each_joint<T: Send>(joints: &[Samples], fit: impl Fn(usize, &Samples) -> T + Sync) -> Vec<T> {
    std::thread::scope(|scope| {
        let fits: Vec<_> = joints
            .iter()
            .enumerate()
            .map(|(index, samples)| {
                let fit = &fit;
                scope.spawn(move || fit(index, samples))
            })
            .collect();
        fits.into_iter()
            .map(|fit| fit.join().expect("a joint's fit panicked"))
            .collect()
    })
}

/// Fits keys to `count` samples of each joint, on whichever of Roblox's two
/// paths needs fewer poses, the normal path on a tie, as it keeps easings.
/// The fast path is also taken when no joint was baked from keys on the
/// normal path and its keys don't play like nlerp between samples: a sequence
/// baked from the fast path keyed at every frame.
pub fn fit(joints: &[Samples], count: usize) -> Fitted {
    // Fitted twice: the second time, each joint prefers the samples where the
    // first put the keys of other joints that move, and is baked from keys if
    // any joint was. A joint still until a key that eases slowly out of it
    // would otherwise take a segment that's only within the tolerance.
    let alone = BTreeMap::new();
    let (first_keys, was_baked): (Vec<Vec<Key>>, Vec<bool>) =
        each_joint(joints, |_, samples| fit_joint(samples, &alone, false))
            .into_iter()
            .unzip();
    let is_clip_baked = was_baked.contains(&true);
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
    let (normal, is_baked): (Vec<Vec<Key>>, Vec<bool>) = each_joint(joints, |index, samples| {
        let mut shared = keyed.clone();
        for sample in &own_keys[index] {
            *shared.get_mut(sample).unwrap() -= 1;
        }
        fit_joint(samples, &shared, is_clip_baked)
    })
    .into_iter()
    .unzip();

    let step = fast_path_step(joints, count);
    let fast: Vec<Key> = (0..count)
        .step_by(step)
        .map(|sample| (sample, Easings::of(Easing::Linear)))
        .collect();
    let is_fast_needed = !is_baked.contains(&true)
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

/// Picks each key's easing from the ones it can take. A key that can take one
/// only gets it. One that can take several, such as a still joint's, gets the
/// style most of the other keys at its sample have, then the easing, else the
/// same through the whole clip, as a clip baked from a KeyframeSequence most
/// often eases a keyframe's poses alike. A Linear segment's direction can't
/// be seen. With nothing to go on, a still joint's segment is Cubic InOut and
/// a Linear one has direction In.
///
/// `fitted` is the fitted joints, with `samples` theirs in the same order, and
/// `held` the keys of joints held at rest. When the picks happen to qualify
/// for Roblox's fast path, and the fitted joints don't play within the
/// tolerance by nlerp, the last key of the first joint is made Cubic, which
/// shapes nothing.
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

    let is_like_fast = picked.iter().all(|keys| {
        *keys.iter().map(|key| key.0).collect::<Vec<_>>()
            == *picked[0].iter().map(|key| key.0).collect::<Vec<_>>()
    }) && picked.iter().flatten().all(|key| key.1.is_linear())
        && picked[0]
            .windows(2)
            .all(|pair| pair[1].0 - pair[0].0 == picked[0][1].0 - picked[0][0].0);
    if is_like_fast {
        let holds_by_nlerp = samples.iter().all(|samples| {
            picked[0].windows(2).all(|pair| {
                let segment = Try {
                    first: pair[0].0,
                    last: pair[1].0,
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
