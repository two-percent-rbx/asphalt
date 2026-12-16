use super::*;
use fit::{ROTATION_TOLERANCE, TRANSLATION_TOLERANCE};
use math::{Mat3, Quat, Vec3};
use rbx_dom_weak::{Instance, types::Variant, ustr};
use reader::{Node, Property};
use scene::{Axis, Bone, Channel, Curve};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

/// The FBX and the poses written keep float32 values, so what's compared
/// agrees to well within this.
const ROUNDING: f64 = 1e-5;

/// Each FBX fixture beside the poses its conversion must give, as
/// `<name>.fbx` and `<name>.expected.json`.
fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("assets")
        .join("fbx")
        .join(name);
    fs::read(&path).unwrap_or_else(|err| panic!("Failed to read {}: {err}", path.display()))
}

fn property<'a>(instance: &'a Instance, name: &str) -> &'a Variant {
    instance
        .properties
        .get(&ustr(name))
        .unwrap_or_else(|| panic!("{} has no {name}", instance.name))
}

fn cframe_numbers(variant: &Variant) -> [f64; 12] {
    let Variant::CFrame(cframe) = variant else {
        panic!("Not a CFrame: {variant:?}");
    };
    let p = cframe.position;
    let o = cframe.orientation;
    [
        p.x, p.y, p.z, o.x.x, o.x.y, o.x.z, o.y.x, o.y.y, o.y.z, o.z.x, o.z.y, o.z.z,
    ]
    .map(f64::from)
}

struct DecodedPose {
    name: String,
    parent: Option<String>,
    weight: f32,
    easing: Easing,
    numbers: [f64; 12],
}

fn enum_value(variant: &Variant) -> u32 {
    let Variant::Enum(value) = variant else {
        panic!("Not an enum: {variant:?}");
    };
    value.to_u32()
}

/// Every pose under `instance`, depth first.
fn collect_poses(
    dom: &WeakDom,
    instance: &Instance,
    parent: Option<&str>,
    out: &mut Vec<DecodedPose>,
) {
    for child in instance.children() {
        let pose = dom.get_by_ref(*child).unwrap();
        assert_eq!(pose.class, "Pose");
        let style = enum_value(property(pose, "EasingStyle"));
        let direction = enum_value(property(pose, "EasingDirection"));
        let easing = match (style, direction) {
            (0, 0) => Easing::Linear,
            (0, 1) => Easing::LinearOut,
            (0, 2) => Easing::LinearInOut,
            (3, 0) => Easing::CubicIn,
            (3, 1) => Easing::CubicOut,
            (3, 2) => Easing::CubicInOut,
            _ => panic!("{} has EasingStyle {style}", pose.name),
        };
        let Variant::Float32(weight) = *property(pose, "Weight") else {
            panic!("{}'s Weight is not a float", pose.name);
        };
        out.push(DecodedPose {
            name: pose.name.clone(),
            parent: parent.map(str::to_owned),
            weight,
            easing,
            numbers: cframe_numbers(property(pose, "CFrame")),
        });
        collect_poses(dom, pose, Some(&pose.name), out);
    }
}

/// The one KeyframeSequence in a converted `.rbxm`.
fn decode(bytes: &[u8]) -> (WeakDom, rbx_dom_weak::types::Ref) {
    let dom = rbx_binary::from_reader(bytes).unwrap();
    let roots = dom.root().children();
    assert_eq!(roots.len(), 1);
    let sequence = roots[0];
    assert_eq!(dom.get_by_ref(sequence).unwrap().class, "KeyframeSequence");
    (dom, sequence)
}

/// Converts `<name>.fbx` and checks it against `<name>.expected.json`: every
/// key on a frame, each pose's parent and weight, every expected frame played
/// within the tolerance, and each pose kept at one within `ROUNDING`. Returns the worst difference of a kept pose.
fn check_fixture(name: &str) -> f64 {
    let bytes = fbx_to_keyframe_sequence(&fixture(&format!("{name}.fbx")), name).unwrap();
    let expected: Value =
        serde_json::from_slice(&fixture(&format!("{name}.expected.json"))).unwrap();

    let (dom, sequence) = decode(&bytes);
    let sequence = dom.get_by_ref(sequence).unwrap();
    assert_eq!(sequence.name, name);
    // No fixture carries roblox_looped or roblox_priority, so each gets the
    // defaults. The expected JSON's own is_looped and priority come from
    // omni-forge's lib/clips, which the converter doesn't read (Prime's is
    // Action3), so they aren't compared.
    assert_eq!(property(sequence, "Loop"), &Variant::Bool(false));
    assert_eq!(
        property(sequence, "Priority"),
        &Variant::Enum(Enum::from_u32(2))
    );
    assert!(
        !sequence.properties.contains_key(&ustr("AuthoredHipHeight")),
        "AuthoredHipHeight is left at Roblox's default"
    );

    let fps = expected["fps"].as_f64().unwrap();
    let expected_bones = expected["bones"].as_array().unwrap();
    let (playback, keyframes) = Playback::read(&dom, sequence);

    // Every frame of the FBX is played within the tolerance, by each bone
    // that isn't held at rest over its curves.
    let nodes = reader::read(&fixture(&format!("{name}.fbx"))).unwrap();
    let scene = scene::read(&nodes).unwrap();
    let sampler = Sampler::new(&scene).unwrap();
    for (index, bone) in scene.bones.iter().enumerate() {
        if !bone.is_animated() || scene.held.contains(&index) {
            continue;
        }
        for sample in 0..sampler.count {
            let time = key_time(sample, scene.fps);
            let pose = sampler.pose(index, sample);
            let expected = math::quat_from_mat(&pose.rotation);
            let (translation, rotation) = playback.sample(&bone.name, time).unwrap();
            assert_near(
                &bone.name,
                time,
                (&translation, &rotation),
                (&pose.translation, &expected),
                playback.read_error(&expected),
            );
        }
    }

    for (time, poses) in &keyframes {
        assert_eq!(
            *time,
            ((f64::from(*time) * fps).round() / fps) as f32,
            "{time} is not a frame's time"
        );
        for pose in poses {
            let bone = &pose.name;
            let expected_bone = expected_bones
                .iter()
                .find(|expected_bone| expected_bone["name"] == bone.as_str())
                .unwrap_or_else(|| panic!("{bone} is not an expected bone"));
            assert_eq!(
                pose.parent.as_deref(),
                expected_bone["parent"].as_str(),
                "{bone}'s parent"
            );
            // An animated bone not keyed in a keyframe may carry the ones
            // below it, at weight 0.
            let weight = f64::from(pose.weight);
            assert!(
                weight == expected_bone["weight"].as_f64().unwrap() || weight == 0.0,
                "{bone}'s weight is {weight}"
            );
        }
    }

    // The expected keys are frames, their times to four places. Each is
    // played within the thinning's tolerance, and a frame the conversion kept
    // matches its numbers.
    let mut worst = 0.0f64;
    for expected_key in expected["keys"].as_array().unwrap() {
        let frame_time = (expected_key["time"].as_f64().unwrap() * fps).round() / fps;
        let kept = keyframes
            .iter()
            .find(|(time, _)| *time == frame_time as f32);

        for expected_bone in expected_bones {
            let bone = expected_bone["name"].as_str().unwrap();
            let expected_numbers: Vec<f64> = expected_key["poses"][bone]
                .as_array()
                .unwrap()
                .iter()
                .map(|number| number.as_f64().unwrap())
                .collect();

            if let Some(pose) = kept.and_then(|(_, poses)| {
                poses
                    .iter()
                    .find(|pose| pose.name == bone && pose.weight > 0.0)
            }) {
                for (index, expected_number) in expected_numbers.iter().enumerate() {
                    let difference = (pose.numbers[index] - expected_number).abs();
                    worst = worst.max(difference);
                    assert!(
                        difference <= ROUNDING,
                        "{bone} at {frame_time}: number {index} is {}, expected {expected_number}",
                        pose.numbers[index]
                    );
                }
            }

            if expected_bone["weight"].as_f64().unwrap() > 0.0 {
                let (translation, rotation) = playback.sample(bone, frame_time).unwrap();
                let expected = turn(&expected_numbers.try_into().unwrap());
                assert_near(
                    bone,
                    frame_time,
                    (&translation, &rotation),
                    (&expected.0, &expected.1),
                    playback.read_error(&expected.1),
                );
            }
        }
    }

    worst
}

/// A CFrame's numbers as its translation and its rotation matrix.
fn rows(numbers: &[f64; 12]) -> (Vec3, Mat3) {
    (
        [numbers[0], numbers[1], numbers[2]],
        [
            [numbers[3], numbers[4], numbers[5]],
            [numbers[6], numbers[7], numbers[8]],
            [numbers[9], numbers[10], numbers[11]],
        ],
    )
}

/// A CFrame's numbers as its translation and rotation.
fn turn(numbers: &[f64; 12]) -> (Vec3, Quat) {
    let (translation, rows) = rows(numbers);
    (translation, math::quat_from_mat(&rows))
}

/// How far Roblox's normal path reads a key written for `rotation` from it,
/// in radians: its angle is read coarsely near no turn and near half a turn.
fn read_error(rotation: &Quat) -> f64 {
    let written = fit::written(&mat_from_quat(rotation), fit::Blend::RotationVector);
    let read = math::from_rotation_vector(&math::axis_angle(&written));
    math::angle_between(&read, rotation)
}

/// What a played pose is off by, when it's further than the thinning's
/// tolerance from what it stands for: with the rounding, 0.0063 degrees and
/// 0.00006 studs. Its rotation may be `read_error` radians further off, what
/// a key there would be read off it.
fn miss(played: (&Vec3, &Quat), expected: (&Vec3, &Quat), read_error: f64) -> Option<String> {
    let distance = math::length(&math::sub(played.0, expected.0));
    let angle = math::angle_between(played.1, expected.1);
    if distance.is_nan() || distance > TRANSLATION_TOLERANCE + ROUNDING {
        return Some(format!("{distance} studs off"));
    }
    if angle.is_nan() || angle > ROTATION_TOLERANCE + ROUNDING + read_error {
        return Some(format!(
            "{angle} radians off, with {read_error} for the read"
        ));
    }
    None
}

fn assert_near(
    bone: &str,
    time: f64,
    played: (&Vec3, &Quat),
    expected: (&Vec3, &Quat),
    read_error: f64,
) {
    if let Some(miss) = miss(played, expected, read_error) {
        panic!("{bone} at {time}: {miss}");
    }
}

/// A converted sequence played as Roblox plays one, as measured in Studio. A
/// joint's keys are the poses of it with weight, and a weight-0 pose is
/// skipped. It is at rest before its first key and holds after its last. A
/// key's rotation is read from its matrix as G3D's `Matrix3::toAxisAngle`
/// reads one, and two keys blend by rotation vector, the one that turns
/// further taken the other way round its axis when that is nearer. A sequence
/// that keys every joint in every keyframe or in none, is all Linear and has
/// every gap between keyframes within 5% of the mean gap reads each key as
/// its matrix's quaternion and blends by nlerp instead, with its keyframes
/// played evenly spaced.
struct Playback {
    /// When each keyframe plays.
    times: Vec<f64>,
    keys: BTreeMap<String, Vec<(usize, Vec3, Quat, Easing)>>,
    is_nlerp: bool,
}

const REST: (Vec3, Quat) = ([0.0; 3], [1.0, 0.0, 0.0, 0.0]);

impl Playback {
    /// The playback of `sequence`, and each keyframe's time and poses.
    fn read(dom: &WeakDom, sequence: &Instance) -> (Self, Vec<(f32, Vec<DecodedPose>)>) {
        let mut keyframes = Vec::new();
        for keyframe in sequence.children() {
            let keyframe = dom.get_by_ref(*keyframe).unwrap();
            assert_eq!(keyframe.class, "Keyframe");
            let Variant::Float32(time) = *property(keyframe, "Time") else {
                panic!("A Time is not a float");
            };
            let mut poses = Vec::new();
            collect_poses(dom, keyframe, None, &mut poses);
            keyframes.push((time, poses));
        }

        let mut matrices: BTreeMap<String, Vec<(usize, Vec3, Mat3, Easing)>> = BTreeMap::new();
        let mut is_linear = true;
        for (index, (_, poses)) in keyframes.iter().enumerate() {
            for pose in poses {
                is_linear &= pose.easing.is_linear();
                let entry = matrices.entry(pose.name.clone()).or_default();
                if pose.weight > 0.0 {
                    let (translation, rows) = rows(&pose.numbers);
                    entry.push((index, translation, rows, pose.easing));
                }
            }
        }

        let mut times: Vec<f64> = keyframes.iter().map(|(time, _)| f64::from(*time)).collect();
        let mean = (times[times.len() - 1] - times[0]) / (times.len() - 1).max(1) as f64;
        let is_nlerp = is_linear
            && matrices
                .values()
                .all(|keys| keys.is_empty() || keys.len() == times.len())
            && times
                .windows(2)
                .all(|pair| (pair[1] - pair[0] - mean).abs() <= 0.05 * mean + 1e-9);
        if is_nlerp {
            let start = times[0];
            for (index, time) in times.iter_mut().enumerate() {
                *time = start + index as f64 * mean;
            }
        }
        let read = |rows: &Mat3| {
            if is_nlerp {
                math::quat_from_mat(rows)
            } else {
                math::from_rotation_vector(&math::axis_angle(rows))
            }
        };
        let keys = matrices
            .into_iter()
            .map(|(name, keys)| {
                let keys = keys
                    .into_iter()
                    .map(|(index, translation, rows, easing)| {
                        (index, translation, read(&rows), easing)
                    })
                    .collect();
                (name, keys)
            })
            .collect();

        (
            Self {
                times,
                keys,
                is_nlerp,
            },
            keyframes,
        )
    }

    fn sample(&self, name: &str, time: f64) -> Option<(Vec3, Quat)> {
        let keys = self.keys.get(name)?;
        let (first, last) = (keys.first()?, keys.last()?);
        if time < self.times[first.0] {
            return Some(REST);
        }
        if time >= self.times[last.0] {
            return Some((last.1, last.2));
        }

        let pair = keys
            .windows(2)
            .find(|pair| time < self.times[pair[1].0])
            .unwrap();
        let (from, to) = (&pair[0], &pair[1]);
        let (start, end) = (self.times[from.0], self.times[to.0]);
        let alpha = from.3.ease((time - start) / (end - start));
        let rotation = if self.is_nlerp {
            math::nlerp(&from.2, &math::same_side(&from.2, &to.2), alpha)
        } else {
            let ways = |rotation: &Quat| math::both_ways(&math::rotation_vector(rotation));
            let (from, to) = math::nearer_ways(&ways(&from.2), &ways(&to.2));
            math::from_rotation_vector(&math::lerp(&from, &to, alpha))
        };
        Some((math::lerp(&from.1, &to.1, alpha), rotation))
    }

    /// How far a key written for `rotation` is read from it on the path the
    /// sequence takes: the nlerp path reads a key's quaternion, which
    /// float32 keeps finely.
    fn read_error(&self, rotation: &Quat) -> f64 {
        if self.is_nlerp {
            return 0.0;
        }
        read_error(rotation)
    }
}

#[test]
fn prime_matches_expected_poses() {
    let worst = check_fixture("prime");
    println!("Worst pose difference: {worst:e}");
}

#[test]
fn held_matches_expected_poses() {
    check_fixture("held");
}

#[test]
fn partial_axis_matches_expected_poses() {
    check_fixture("partial_axis");
}

#[test]
fn conversion_is_deterministic() {
    let fbx = fixture("prime.fbx");
    let first = fbx_to_keyframe_sequence(&fbx, "prime").unwrap();
    let second = fbx_to_keyframe_sequence(&fbx, "prime").unwrap();
    assert!(first == second, "Converting twice gave different bytes");
}

#[test]
fn rejects_non_fbx() {
    assert!(fbx_to_keyframe_sequence(b"not an fbx", "x").is_err());
    assert!(fbx_to_keyframe_sequence(b"; FBX 7.4.0 project file", "x").is_err());
}

#[test]
fn priorities_by_name_and_value() {
    assert_eq!(Priority::from_name("Action2"), Some(Priority::Action2));
    assert_eq!(Priority::from_name("core"), Some(Priority::Core));
    assert_eq!(Priority::from_name("Fast"), None);
    assert_eq!(Priority::from_value(1000), Some(Priority::Core));
    assert_eq!(Priority::Action4.value(), 5);
}

fn curve(frames: &[(i64, f32)]) -> Curve {
    curve_at(60.0, frames)
}

/// A curve of Linear keys at frames of `fps`.
fn curve_at(fps: f64, frames: &[(i64, f32)]) -> Curve {
    Curve {
        times: frames
            .iter()
            .map(|(frame, _)| frame_tick(*frame as usize, fps))
            .collect(),
        values: frames.iter().map(|(_, value)| *value).collect(),
        interpolations: vec![Interpolation::Linear; frames.len()],
    }
}

fn bone(name: &str, parent: Option<usize>, children: Vec<usize>, x: Option<Curve>) -> Bone {
    Bone {
        name: name.to_string(),
        parent,
        children,
        translation: Channel {
            value: [0.0; 3],
            axes: [
                x.map_or(Axis::Held(0.0), Axis::Curve),
                Axis::Held(0.0),
                Axis::Held(0.0),
            ],
        },
        rotation: Channel {
            value: [0.0; 3],
            axes: [Axis::Held(0.0), Axis::Held(0.0), Axis::Held(0.0)],
        },
        rotation_order: [0, 1, 2],
        pre_post: None,
    }
}

/// Root, with Middle (holding Animated) and Still under it. Animated moves
/// along X from frame 0 (rest) to frame 3.
fn test_scene() -> Scene {
    let moves = curve(&[(0, 0.0), (1, 1.0), (2, 2.0), (3, 4.0)]);
    Scene {
        fps: 60.0,
        bones: vec![
            bone("Root", None, vec![1, 3], None),
            bone("Middle", Some(0), vec![2], None),
            bone("Animated", Some(1), Vec::new(), Some(moves)),
            bone("Still", Some(0), Vec::new(), None),
        ],
        is_looped: None,
        priority: None,
        held: Vec::new(),
        is_nlerp: None,
    }
}

/// The scene's clip written and read back.
fn written(scene: &Scene) -> (Playback, Vec<(f32, Vec<DecodedPose>)>) {
    let clip = clip_from_scene(scene).unwrap();
    let (dom, sequence) = decode(&write_keyframe_sequence(&clip, "written").unwrap());
    Playback::read(&dom, dom.get_by_ref(sequence).unwrap())
}

/// Each keyframe's poses as (name, weight).
fn weights(keyframes: &[(f32, Vec<DecodedPose>)]) -> Vec<Vec<(&str, f32)>> {
    keyframes
        .iter()
        .map(|(_, poses)| {
            poses
                .iter()
                .map(|pose| (pose.name.as_str(), pose.weight))
                .collect()
        })
        .collect()
}

#[test]
fn unanimated_bones_carry_weight_zero_or_are_left_out() {
    let (_, keyframes) = written(&test_scene());
    let carried = vec![("Root", 0.0), ("Middle", 0.0), ("Animated", 1.0)];
    assert_eq!(weights(&keyframes), vec![carried; 3]);
}

#[test]
fn frame_zero_is_never_converted() {
    let (playback, keyframes) = written(&test_scene());
    let moves: Vec<f64> = playback.keys["Animated"]
        .iter()
        .map(|key| key.1[0])
        .collect();
    // Frames 1, 2 and 3; 2 is kept since no easing takes 1 to 3 through it.
    assert_eq!(moves, vec![1.0, 2.0, 4.0]);
    let times: Vec<f32> = keyframes.iter().map(|(time, _)| *time).collect();
    assert_eq!(
        times,
        vec![0.0, (1.0f64 / 60.0) as f32, (2.0f64 / 60.0) as f32]
    );
}

#[test]
fn times_are_the_nearest_float32() {
    assert_eq!(key_time(18, 300.0) as f32, "0.06".parse::<f32>().unwrap());
    assert_eq!(key_time(15, 120.0) as f32, 0.125);
    assert_eq!(
        key_time(7, 600.0) as f32,
        "0.011666667".parse::<f32>().unwrap()
    );
    assert_eq!(key_time(53, 60.0) as f32, (53.0f64 / 60.0) as f32);
}

/// A curve keyed at every frame from 0 to `last`, `value` of the frame.
fn baked(last: i64, value: impl Fn(f64) -> f64) -> Curve {
    let frames: Vec<(i64, f32)> = (0..=last)
        .map(|frame| (frame, value(frame as f64) as f32))
        .collect();
    curve(&frames)
}

/// A bone's pose in a clip at any sample, whole or between two.
type Motion<'a> = &'a dyn Fn(usize, f64) -> (Vec3, Quat);

/// A scene's bones between each two of its frames, blended as one of
/// Roblox's paths blends two keys at them.
fn blended(scene: &Scene, blend: fit::Blend) -> impl Fn(usize, f64) -> (Vec3, Quat) + '_ {
    let sampler = Sampler::new(scene).unwrap();
    move |bone, sample| {
        let turn = |sample: f64| fit::Turn::exact(&sampler.pose(bone, sample as usize));
        let segment = fit::Segment::new(&turn(sample.floor()), &turn(sample.ceil()), blend);
        let played = segment.at(sample.fract());
        (played.translation, played.rotation)
    }
}

/// Writes and reads back the scene's clip, and checks that it plays within
/// the tolerance of the scene at every frame and a quarter, half and three
/// quarters of the way to the next. A scene holds only its frames, so between
/// two it is taken to do either of the blends Roblox plays between keys at
/// them. Returns the playback and keyframes.
fn check_played(scene: &Scene) -> (Playback, Vec<(f32, Vec<DecodedPose>)>) {
    let [nlerped, turned] =
        [fit::Blend::Nlerp, fit::Blend::RotationVector].map(|blend| blended(scene, blend));
    check_played_with(scene, &[&nlerped, &turned], Playback::read_error)
}

/// `check_played` against `expected`, what the scene was baked from.
fn check_played_against(
    scene: &Scene,
    expected: impl Fn(usize, f64) -> (Vec3, Quat),
) -> (Playback, Vec<(f32, Vec<DecodedPose>)>) {
    check_played_with(scene, &[&expected], Playback::read_error)
}

/// `check_played` with nothing allowed for the read of a key: from every key
/// of the scene's clip, some segment is within the tolerance.
fn check_played_within_tolerance(scene: &Scene) -> (Playback, Vec<(f32, Vec<DecodedPose>)>) {
    let [nlerped, turned] =
        [fit::Blend::Nlerp, fit::Blend::RotationVector].map(|blend| blended(scene, blend));
    check_played_with(scene, &[&nlerped, &turned], |_, _| 0.0)
}

/// Checks that the scene's clip plays near one of `motions` from each frame
/// to the next, the same one all that way. `read_error` is how far off its
/// rotation a key may be read: a played rotation may be that much further
/// off.
fn check_played_with(
    scene: &Scene,
    motions: &[Motion],
    read_error: impl Fn(&Playback, &Quat) -> f64,
) -> (Playback, Vec<(f32, Vec<DecodedPose>)>) {
    let count = Sampler::new(scene).unwrap().count;
    let (playback, keyframes) = written(scene);

    for (index, bone) in scene.bones.iter().enumerate() {
        if !bone.is_animated() {
            continue;
        }
        for first in 0..count {
            let quarters: &[f64] = if first + 1 < count {
                &[0.0, 0.25, 0.5, 0.75]
            } else {
                &[0.0]
            };
            let miss_of = |expected: Motion, sample: f64| {
                let time = sample / scene.fps;
                let (translation, rotation) = playback.sample(&bone.name, time).unwrap();
                let expected_pose = expected(index, sample);
                // Between two samples, a share of what each one's key is read off.
                let read_error = |whole: f64| read_error(&playback, &expected(index, whole).1);
                let share = sample.fract();
                let read_error =
                    read_error(sample.floor()) * (1.0 - share) + read_error(sample.ceil()) * share;
                miss(
                    (&translation, &rotation),
                    (&expected_pose.0, &expected_pose.1),
                    read_error,
                )
                .map(|miss| format!("{} at {time}: {miss}", bone.name))
            };
            let misses: Vec<String> = motions
                .iter()
                .filter_map(|&expected| {
                    quarters
                        .iter()
                        .find_map(|quarter| miss_of(expected, first as f64 + quarter))
                })
                .collect();
            assert!(misses.len() < motions.len(), "{}", misses.join(", and "));
        }
    }
    (playback, keyframes)
}

/// How far `playback` turns a bone of `scene` from `expected`, in radians
/// past what keys at the two frames around are read off: the farthest of
/// every frame and three times between each two.
fn farthest_turn(scene: &Scene, playback: &Playback, expected: Motion) -> f64 {
    let count = Sampler::new(scene).unwrap().count;
    let mut farthest: f64 = 0.0;
    for (index, bone) in scene.bones.iter().enumerate() {
        if !bone.is_animated() {
            continue;
        }
        for quarter in 0..=4 * (count - 1) {
            let sample = quarter as f64 / 4.0;
            let (_, played) = playback.sample(&bone.name, sample / scene.fps).unwrap();
            let read_error = |whole: f64| read_error(&expected(index, whole).1);
            let share = sample.fract();
            let read_error =
                read_error(sample.floor()) * (1.0 - share) + read_error(sample.ceil()) * share;
            let turn = math::angle_between(&played, &expected(index, sample).1) - read_error;
            farthest = farthest.max(turn);
        }
    }
    farthest
}

/// A bone that spins all the way round Y while it rocks about X and Z and
/// moves, over two seconds, which needs keys at most frames.
fn spinning_scene() -> Scene {
    let mut scene = test_scene();
    let spinning = &mut scene.bones[2];
    spinning.translation.axes[1] = Axis::Curve(baked(120, |frame| (frame / 9.0).sin() * 0.5));
    spinning.rotation.axes = [
        Axis::Curve(baked(120, |frame| (frame / 11.0).sin() * 50.0)),
        Axis::Curve(baked(120, |frame| frame * 3.0)),
        Axis::Curve(baked(120, |frame| (frame / 7.0).cos() * 30.0 - 30.0)),
    ];
    scene
}

#[test]
fn thinned_frames_play_within_tolerance() {
    check_played(&spinning_scene());
}

#[test]
fn evenly_spaced_keys_that_nlerp_misses_are_kept_off_the_fast_path() {
    // A steady turn about Y: by rotation vector the first and last frames
    // blend to every frame between, but two Linear keys are evenly spaced,
    // and nlerp lags a third of the way through a 127.5 degree turn. The last
    // key is made Cubic, which shapes nothing.
    let mut scene = test_scene();
    scene.bones[2].translation.axes[0] = Axis::Held(0.0);
    scene.bones[2].rotation.axes[1] = Axis::Curve(curve(&[(0, 0.0), (4, 170.0)]));
    let (playback, keyframes) = check_played_against(&scene, |_, sample| {
        let turn = math::axis_rotation(1, (sample + 1.0) * 42.5);
        ([0.0; 3], math::quat_from_mat(&turn))
    });
    assert_eq!(keyframes.len(), 2);
    assert!(!playback.is_nlerp);
    assert_eq!(playback.keys["Animated"][1].3, Easing::CubicInOut);
}

/// A bone that slides one way, then back, turning round at frame `turn` of
/// `last`: its samples are a frame less, as frame 0 is the rest.
fn turning_scene(turn: i64, last: i64) -> Scene {
    let mut scene = test_scene();
    let slides = curve(&[(0, 0.0), (1, 0.0), (turn, 3.0), (last, 1.0)]);
    scene.bones[2].translation.axes[0] = Axis::Curve(slides);
    scene
}

#[test]
fn keys_a_twentieth_off_even_are_kept_off_the_fast_path() {
    // Samples 0, 21 and 40: gaps 5% off their mean, which Roblox takes as
    // even, and would play the middle key at sample 20.
    let (playback, keyframes) = check_played(&turning_scene(22, 41));
    let easings: Vec<Easing> = playback.keys["Animated"].iter().map(|key| key.3).collect();
    assert_eq!(keyframes.len(), 3);
    assert_eq!(
        easings,
        [Easing::Linear, Easing::Linear, Easing::CubicInOut]
    );
    assert!(!playback.is_nlerp);
}

#[test]
fn keys_farther_off_even_are_left_linear() {
    // Samples 0, 53 and 100: gaps 6% off their mean, which Roblox doesn't
    // take as even.
    let (playback, keyframes) = check_played(&turning_scene(54, 101));
    let easings: Vec<Easing> = playback.keys["Animated"].iter().map(|key| key.3).collect();
    assert_eq!(keyframes.len(), 3);
    assert_eq!(easings, [Easing::Linear; 3]);
    assert!(!playback.is_nlerp);
}

/// Euler angles in degrees, XYZ, of a rotation: `Rz * Ry * Rx`.
fn euler_xyz(m: &Mat3) -> Vec3 {
    let y = (-m[2][0]).clamp(-1.0, 1.0).asin();
    let x = m[2][1].atan2(m[2][2]);
    let z = m[1][0].atan2(m[0][0]);
    [x, y, z].map(f64::to_degrees)
}

fn mat_from_quat(q: &Quat) -> Mat3 {
    let [w, x, y, z] = *q;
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

/// A bone that bakes what `pose` gives at each sample of `count`, at frames
/// of `fps`: frame 0 is rest and frame 1 is sample 0.
fn baked_bone(
    name: &str,
    parent: Option<usize>,
    fps: f64,
    count: usize,
    pose: impl Fn(f64) -> (Vec3, Quat),
) -> Bone {
    let poses: Vec<(Vec3, Vec3)> = (0..count)
        .map(|sample| {
            let (translation, rotation) = pose(sample as f64);
            (translation, euler_xyz(&mat_from_quat(&rotation)))
        })
        .collect();
    let axis = |value: &dyn Fn(&(Vec3, Vec3)) -> f64| {
        let frames: Vec<(i64, f32)> = std::iter::once((0, 0.0))
            .chain(
                poses
                    .iter()
                    .enumerate()
                    .map(|(sample, pose)| (sample as i64 + 1, value(pose) as f32)),
            )
            .collect();
        Axis::Curve(curve_at(fps, &frames))
    };

    let mut bone = bone(name, parent, Vec::new(), None);
    bone.translation.axes = [0, 1, 2].map(|i| axis(&|pose| pose.0[i]));
    bone.rotation.axes = [0, 1, 2].map(|i| axis(&|pose| pose.1[i]));
    bone
}

/// A scene of one such bone.
fn baked_scene(fps: f64, count: usize, pose: impl Fn(f64) -> (Vec3, Quat)) -> Scene {
    Scene {
        fps,
        bones: vec![baked_bone("Bone", None, fps, count, pose)],
        is_looped: None,
        priority: None,
        held: Vec::new(),
        is_nlerp: None,
    }
}

/// A KeyframeSequence's keys, each a sample, a translation, a rotation vector
/// and an easing, played at `sample`, whole or between two.
fn eased(keys: &[(usize, Vec3, Vec3, Easing)], sample: f64) -> (Vec3, Quat) {
    let index = keys
        .windows(2)
        .position(|pair| sample <= pair[1].0 as f64)
        .unwrap();
    let (from, to) = (&keys[index], &keys[index + 1]);
    let alpha = from
        .3
        .ease((sample - from.0 as f64) / (to.0 - from.0) as f64);
    let turn = |translation: Vec3, vector: &Vec3| fit::Turn {
        translation,
        rotation: math::from_rotation_vector(vector),
    };
    let segment = fit::Segment::new(
        &turn(from.1, &from.2),
        &turn(to.1, &to.2),
        fit::Blend::RotationVector,
    );
    let played = segment.at(alpha);
    (played.translation, played.rotation)
}

/// Three eased segments over a tilted turn, then a Linear one.
const EASED_KEYS: [(usize, Vec3, Vec3, Easing); 5] = [
    (0, [0.0, 0.0, 0.0], [0.1, 0.2, -0.1], Easing::CubicOut),
    (72, [0.0, 0.5, 0.25], [1.2, -0.4, 0.3], Easing::CubicInOut),
    (150, [0.25, 0.25, 0.0], [-0.3, 1.5, 0.6], Easing::CubicIn),
    (204, [0.0, 0.0, 0.5], [0.4, 0.4, 0.4], Easing::Linear),
    (240, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], Easing::Linear),
];

/// A two-second clip at 120 a second baked from `EASED_KEYS`.
fn eased_scene() -> Scene {
    baked_scene(120.0, 241, |sample| eased(&EASED_KEYS, sample))
}

#[test]
fn eased_keys_come_back_as_they_were() {
    let (playback, keyframes) =
        check_played_against(&eased_scene(), |_, sample| eased(&EASED_KEYS, sample));
    let times: Vec<f32> = keyframes.iter().map(|(time, _)| *time).collect();
    let expected: Vec<f32> = [0, 72, 150, 204, 240]
        .map(|sample| (sample as f64 / 120.0) as f32)
        .to_vec();
    assert_eq!(times, expected);
    // The last key's easing shapes nothing, so it isn't compared.
    let easings: Vec<Easing> = playback.keys["Bone"].iter().map(|key| key.3).collect();
    assert_eq!(
        easings[..4],
        [
            Easing::CubicOut,
            Easing::CubicInOut,
            Easing::CubicIn,
            Easing::Linear,
        ]
    );
}

/// Segments between keys that turn past a third of a turn, where one of the
/// two goes the other way round its axis, through half a turn, and into and
/// out of a key at half a turn.
const TURNED_KEYS: [(usize, Vec3, Vec3, Easing); 7] = [
    (0, [0.0, 0.0, 0.0], [2.9, 0.0, 0.0], Easing::CubicInOut),
    (40, [0.0, 0.5, 0.0], [-0.5, 2.8, 0.3], Easing::Linear),
    (80, [0.25, 0.0, 0.0], [0.0, 0.0, 3.1], Easing::CubicOut),
    (120, [0.0, 0.0, 0.0], [0.0, 0.0, -3.1], Easing::CubicIn),
    (160, [0.0, 0.0, 0.5], [2.1, -2.1, 0.0], Easing::Linear),
    (
        200,
        [0.0, 0.0, 0.0],
        [0.0, std::f64::consts::PI, 0.0],
        Easing::Linear,
    ),
    (240, [0.0, 0.0, 0.0], [1.0, 0.5, 0.0], Easing::Linear),
];

#[test]
fn keys_turned_past_a_third_of_a_turn_come_back_as_they_were() {
    let scene = baked_scene(120.0, 241, |sample| eased(&TURNED_KEYS, sample));
    let (playback, keyframes) =
        check_played_against(&scene, |_, sample| eased(&TURNED_KEYS, sample));
    let times: Vec<f32> = keyframes.iter().map(|(time, _)| *time).collect();
    let expected: Vec<f32> = TURNED_KEYS
        .map(|key| (key.0 as f64 / 120.0) as f32)
        .to_vec();
    assert_eq!(times, expected);
    let easings: Vec<Easing> = playback.keys["Bone"].iter().map(|key| key.3).collect();
    assert_eq!(easings[..6], TURNED_KEYS.map(|key| key.3)[..6]);
}

#[test]
fn every_joint_is_keyed_in_the_first_keyframe() {
    // Before its first key a joint is at rest, and doesn't hold that key.
    for scene in [
        test_scene(),
        spinning_scene(),
        easing_out_scene(),
        eased_scene(),
    ] {
        let (playback, _) = written(&scene);
        for (name, keys) in &playback.keys {
            assert!(keys.first().is_none_or(|key| key.0 == 0), "{name}");
        }
    }
}

#[test]
fn converting_what_a_conversion_plays_gives_the_same_keys() {
    let scene = eased_scene();
    let (playback, keyframes) = written(&scene);
    let rebaked = baked_scene(scene.fps, 241, |sample| {
        playback.sample("Bone", sample / scene.fps).unwrap()
    });
    let (again, again_keyframes) = written(&rebaked);

    let times = |keyframes: &[(f32, Vec<DecodedPose>)]| -> Vec<f32> {
        keyframes.iter().map(|(time, _)| *time).collect()
    };
    assert_eq!(times(&keyframes), times(&again_keyframes));
    for (key, again) in playback.keys["Bone"].iter().zip(&again.keys["Bone"]) {
        assert_eq!(key.3, again.3);
        assert!(math::length(&math::sub(&key.1, &again.1)) < 1e-5);
        assert!(math::angle_between(&key.2, &again.2) < 1e-5);
    }
}

/// A bone swaying once in four seconds about a tilted axis, `degrees` each
/// way, and sliding `studs` each way: its pose at a sample.
fn sway(degrees: f64, studs: f64) -> impl Fn(f64) -> (Vec3, Quat) {
    move |sample| {
        let sway = (sample / 240.0 * std::f64::consts::TAU).sin();
        let turn = degrees.to_radians() * sway;
        (
            [studs * sway, 0.0, studs / 2.0 * sway],
            math::from_rotation_vector(&[0.6, 0.64, 0.48].map(|axis| axis * turn)),
        )
    }
}

/// Four seconds of that sway: curves keyed by hand, baked at every frame.
fn swaying_scene(degrees: f64, studs: f64) -> Scene {
    baked_scene(60.0, 240, sway(degrees, studs))
}

/// Four seconds of a bone easing out of its rest, `degrees` about X at its
/// furthest, and back: curves keyed by hand, baked at every frame.
fn easing_out_of_rest_scene(degrees: f64) -> Scene {
    baked_scene(60.0, 240, |sample| {
        let eased = (1.0 - (sample / 239.0 * std::f64::consts::TAU).cos()) / 2.0;
        let turn = degrees.to_radians() * eased;
        ([0.0; 3], math::from_rotation_vector(&[turn, 0.0, 0.0]))
    })
}

/// Sways that only the turn's tolerance holds back, then ones that the
/// slide's does.
const SWAYS: [(f64, f64); 4] = [(0.5, 0.0), (2.0, 0.0), (0.5, 0.02), (2.0, 0.02)];

#[test]
fn a_slow_sway_keyed_by_hand_is_thinned_to_the_tolerance() {
    // Near where it turns round and where it passes its rest, a sway plays
    // within float noise of a short segment, as a clip baked from keys does
    // of every one.
    for (degrees, studs) in SWAYS {
        let (_, keyframes) = check_played(&swaying_scene(degrees, studs));
        assert!(
            keyframes.len() <= 60,
            "{} keyframes for {degrees} degrees and {studs} studs",
            keyframes.len()
        );
    }
}

#[test]
fn a_joint_easing_out_of_rest_is_not_keyed_at_every_frame() {
    // A frame after its rest the bone has turned 0.008 degrees, which a key
    // plays as no turn: further off than the tolerance, as every segment
    // past it is.
    let (playback, keyframes) = check_played(&easing_out_of_rest_scene(45.0));
    assert!(!playback.is_nlerp);
    assert!(keyframes.len() <= 180, "{} keyframes", keyframes.len());
}

#[test]
fn nothing_is_allowed_for_the_read_where_a_segment_is_within_the_tolerance() {
    // Slowly enough out of its rest for a segment from there to reach past
    // where a key is read 0.01 degrees off.
    for degrees in [0.5, 2.0] {
        check_played_within_tolerance(&easing_out_of_rest_scene(degrees));
    }
}

#[test]
fn a_joint_wobbling_where_every_key_is_read_as_rest_is_keyed_at_its_ends() {
    // From 0.0065 to 0.0125 degrees, further from its rest than the
    // tolerance.
    let scene = baked_scene(60.0, 120, |sample| {
        let degrees = 0.0095 + 0.003 * (sample / 7.0).sin();
        (
            [0.0; 3],
            math::from_rotation_vector(&[degrees.to_radians(), 0.0, 0.0]),
        )
    });
    let (playback, keyframes) = check_played(&scene);
    assert!(!playback.is_nlerp);
    assert_eq!(keyframes.len(), 2);
}

#[test]
fn converting_what_a_thinned_sway_plays_gives_the_same_keys() {
    for (degrees, studs) in SWAYS {
        let scene = swaying_scene(degrees, studs);
        let (playback, keyframes) = written(&scene);
        let rebaked = baked_scene(scene.fps, 240, |sample| {
            playback.sample("Bone", sample / scene.fps).unwrap()
        });
        let (again, again_keyframes) = written(&rebaked);

        let times = |keyframes: &[(f32, Vec<DecodedPose>)]| -> Vec<f32> {
            keyframes.iter().map(|(time, _)| *time).collect()
        };
        assert_eq!(times(&keyframes), times(&again_keyframes));
        let easings = |playback: &Playback| -> Vec<Easing> {
            playback.keys["Bone"].iter().map(|key| key.3).collect()
        };
        let count = keyframes.len();
        assert_eq!(
            easings(&playback)[..count - 1],
            easings(&again)[..count - 1]
        );
    }
}

#[test]
fn a_segment_that_misses_between_frames_is_not_taken() {
    // A bone at rest turns a third of a degree over three frames, nearly as
    // a Cubic InOut would take it: within the tolerance at the two frames
    // between, but not between the frames, where it goes straight from one
    // to the next.
    let scene = baked_scene(60.0, 40, |sample| {
        let turned = match sample as usize {
            ..=10 => 0.0,
            11 => 0.16,
            12 => 0.84,
            _ => 1.0,
        };
        (
            [0.0; 3],
            math::from_rotation_vector(&[0.006 * turned, 0.0, 0.0]),
        )
    });
    let (playback, _) = check_played(&scene);
    let frames: Vec<i64> = frame_keys(&playback, "Bone", scene.fps)
        .iter()
        .map(|key| key.0)
        .collect();
    assert!(
        frames.windows(4).any(|run| run == [11, 12, 13, 14]),
        "{frames:?}"
    );
}

/// Four seconds of an Arm that `arm` poses and a Fist that `fist` poses, each
/// baked at every frame.
fn arm_and_fist_scene(
    arm: impl Fn(f64) -> (Vec3, Quat),
    fist: impl Fn(f64) -> (Vec3, Quat),
) -> Scene {
    Scene {
        fps: 60.0,
        bones: vec![
            bone("Root", None, vec![1, 2], None),
            baked_bone("Arm", Some(0), 60.0, 240, arm),
            baked_bone("Fist", Some(0), 60.0, 240, fist),
        ],
        is_looped: None,
        priority: None,
        held: Vec::new(),
        is_nlerp: None,
    }
}

/// A bone at rest that swings `degrees` about X and half that about Y over
/// eight frames, eased in and out, and holds there: its pose at a sample.
/// Halfway it turns a fifth of `degrees` in a frame, about an axis that
/// tilts as it goes.
fn swing(degrees: f64) -> impl Fn(f64) -> (Vec3, Quat) {
    move |sample| {
        let along = ((sample - 100.0) / 8.0).clamp(0.0, 1.0);
        let turn = degrees * along * along * (3.0 - 2.0 * along);
        let turned = math::euler([0, 1, 2], &[turn, turn / 2.0, 0.0]);
        ([0.0; 3], math::quat_from_mat(&turned))
    }
}

/// A bone at rest that is `degrees` about X from one frame to the next, and
/// holds there.
fn snap(degrees: f64) -> impl Fn(f64) -> (Vec3, Quat) {
    move |sample| {
        let turn = if sample > 100.0 {
            degrees.to_radians()
        } else {
            0.0
        };
        ([0.0; 3], math::from_rotation_vector(&[turn, 0.0, 0.0]))
    }
}

/// Each joint's keys but its last, whose easing shapes nothing, as the frame
/// and the easing.
fn shaping_keys(playback: &Playback, name: &str) -> Vec<(i64, Easing)> {
    let keys = frame_keys(playback, name, 60.0);
    keys[..keys.len() - 1].to_vec()
}

#[test]
fn a_fast_move_keyed_by_hand_leaves_the_rest_of_the_clip_thinned() {
    // The Fist turns 12 degrees a frame or more, where the two blends Roblox
    // plays between keys at two frames are further apart than the tolerance.
    let (alone, _) = check_played(&swaying_scene(2.0, 0.02));
    let arm_alone = shaping_keys(&alone, "Bone");
    assert!(arm_alone.iter().any(|key| !key.1.is_linear()));

    let arm = || sway(2.0, 0.02);
    let swings = [60.0, 90.0, 120.0].map(|degrees| arm_and_fist_scene(arm(), swing(degrees)));
    let snaps = [30.0, 90.0].map(|degrees| arm_and_fist_scene(arm(), snap(degrees)));
    for (index, scene) in swings.iter().chain(&snaps).enumerate() {
        let (playback, keyframes) = check_played(scene);
        assert!(!playback.is_nlerp, "scene {index}");
        assert_eq!(shaping_keys(&playback, "Arm"), arm_alone, "scene {index}");
        assert!(
            keyframes.len() <= arm_alone.len() + 12,
            "{} keyframes for scene {index}",
            keyframes.len()
        );
    }
}

#[test]
fn a_fast_swing_between_holds_is_keyed_only_where_it_moves() {
    for degrees in [60.0, 90.0, 120.0] {
        let (playback, keyframes) = check_played(&baked_scene(60.0, 240, swing(degrees)));
        assert!(!playback.is_nlerp);
        assert!(keyframes.len() <= 12, "{} keyframes", keyframes.len());
    }
}

#[test]
fn a_fast_turn_that_speeds_up_is_thinned() {
    // 15 degrees a frame and a little more each frame: straight enough for
    // a Linear segment over a few frames, which plays the rotation vector's
    // blend between them and not the nlerp of two frames.
    let scene = baked_scene(60.0, 96, |sample| {
        let degrees: f64 = 15.0 * sample + 0.001 * sample * sample;
        (
            [0.0; 3],
            math::from_rotation_vector(&[0.6, 0.0, 0.8].map(|axis| axis * degrees.to_radians())),
        )
    });
    let (playback, keyframes) = check_played(&scene);
    assert!(!playback.is_nlerp);
    assert!(keyframes.len() <= 48, "{} keyframes", keyframes.len());
}

/// A bone that waves `degrees` each way about a tilted axis, once in `period`
/// frames times a whole turn's radians: its pose at a sample.
fn wave(degrees: f64, period: f64) -> impl Fn(f64) -> (Vec3, Quat) {
    move |sample| {
        let turn = degrees.to_radians() * (sample / period).sin();
        (
            [0.0; 3],
            math::from_rotation_vector(&[turn, turn / 2.0, 0.0]),
        )
    }
}

/// A scene of `scene`'s bones, each one that `playback` has keys of baked
/// from what it plays at every frame of `count`. It names the path
/// `playback` is played on, as the export of a sequence does.
fn rebaked(scene: &Scene, playback: &Playback, count: usize) -> Scene {
    let bones = scene
        .bones
        .iter()
        .map(|original| {
            let name = original.name.as_str();
            let is_keyed = playback.keys.get(name).is_some_and(|keys| !keys.is_empty());
            let mut rebaked = if is_keyed {
                baked_bone(name, original.parent, scene.fps, count, |sample| {
                    playback.sample(name, sample / scene.fps).unwrap()
                })
            } else {
                bone(name, original.parent, Vec::new(), None)
            };
            rebaked.children = original.children.clone();
            rebaked
        })
        .collect();
    Scene {
        fps: scene.fps,
        bones,
        is_looped: scene.is_looped,
        priority: scene.priority,
        held: scene.held.clone(),
        is_nlerp: Some(playback.is_nlerp),
    }
}

#[test]
fn converting_what_a_clip_keyed_by_hand_plays_gives_the_same_keys() {
    // An Arm that sways, a little or a lot, beside a Fist that swings fast,
    // snaps, or waves and so is keyed at most frames; and Prime, a real bake
    // of curves keyed by hand. None names a path, and each is thinned on the
    // normal path to keys that only play near it, which its own export is
    // then baked from.
    let prime = scene::read(&reader::read(&fixture("prime.fbx")).unwrap()).unwrap();
    let scenes = [
        arm_and_fist_scene(sway(2.0, 0.02), swing(90.0)),
        arm_and_fist_scene(sway(0.5, 0.0), swing(90.0)),
        arm_and_fist_scene(sway(0.5, 0.0), snap(90.0)),
        arm_and_fist_scene(sway(0.05, 0.0), wave(90.0, 20.0)),
        arm_and_fist_scene(sway(0.2, 0.0), wave(10.0, 9.0)),
        arm_and_fist_scene(sway(0.5, 0.0), wave(60.0, 3.0)),
        arm_and_fist_scene(sway(2.0, 0.02), wave(40.0, 60.0)),
        prime,
    ];
    for (index, scene) in scenes.iter().enumerate() {
        let count = Sampler::new(scene).unwrap().count;
        let (playback, keyframes) = written(scene);
        assert!(!playback.is_nlerp, "scene {index}");
        let (again, again_keyframes) = written(&rebaked(scene, &playback, count));
        assert!(!again.is_nlerp, "scene {index}");

        let times = |keyframes: &[(f32, Vec<DecodedPose>)]| -> Vec<f32> {
            keyframes.iter().map(|(time, _)| *time).collect()
        };
        assert_eq!(times(&keyframes), times(&again_keyframes), "scene {index}");
        for (name, keys) in &playback.keys {
            let again = &again.keys[name];
            let at = |keys: &[(usize, Vec3, Quat, Easing)]| -> Vec<(usize, Easing)> {
                keys.iter().map(|key| (key.0, key.3)).collect()
            };
            assert_eq!(at(keys), at(again), "{name} in scene {index}");
            for (key, again) in keys.iter().zip(again) {
                assert!(math::length(&math::sub(&key.1, &again.1)) < 1e-5);
                assert!(math::angle_between(&key.2, &again.2) < 1e-5);
            }
        }
    }
}

#[test]
fn a_key_a_joint_plays_nearly_the_same_without_comes_back_where_others_are_keyed() {
    // A Thigh that turns from key to key, and a Shin that slides two
    // ten-thousandths of a stud through the same keyframes. Without its key
    // at 87 the Shin plays that sample 0.0000018 studs off, within float
    // noise, which a bake's rounding shows in one export and not the next.
    let thigh_turns = [0.0, 0.03, 0.035, 0.02, 0.0];
    let shin_slides = [-0.0017, -0.0019, -0.0019, -0.001_799_76, -0.0017];
    let keys = |pose: &dyn Fn(usize) -> (Vec3, Vec3)| -> Vec<(usize, Vec3, Vec3, Easing)> {
        [0, 34, 62, 87, 111]
            .into_iter()
            .enumerate()
            .map(|(index, sample)| {
                let (translation, vector) = pose(index);
                (sample, translation, vector, Easing::Linear)
            })
            .collect()
    };
    let thigh = keys(&|index| ([0.0; 3], [thigh_turns[index], 0.0, 0.0]));
    let shin = keys(&|index| ([0.0, shin_slides[index], 0.0], [0.0; 3]));
    let scene = Scene {
        fps: 60.0,
        bones: vec![
            bone("Root", None, vec![1, 2], None),
            baked_bone("Thigh", Some(0), 60.0, 112, |sample| eased(&thigh, sample)),
            baked_bone("Shin", Some(0), 60.0, 112, |sample| eased(&shin, sample)),
        ],
        is_looped: None,
        priority: None,
        held: Vec::new(),
        is_nlerp: None,
    };

    let samples = |playback: &Playback, name: &str| -> Vec<i64> {
        playback.keys[name]
            .iter()
            .map(|key| (playback.times[key.0] * scene.fps).round() as i64)
            .collect()
    };
    let (playback, _) = written(&scene);
    let (again, _) = written(&rebaked(&scene, &playback, 112));
    for playback in [&playback, &again] {
        assert_eq!(samples(playback, "Thigh"), [0, 34, 62, 87, 111]);
        assert_eq!(samples(playback, "Shin"), [0, 34, 62, 87, 111]);
    }
}

/// An Arm baked from Linear keys and a Dial that rests, then eases out over
/// one-frame Linear keys that a Cubic Out from its rest plays within the
/// tolerance, but not within float noise.
fn easing_out_scene() -> Scene {
    let arm = curve(&[(0, 0.0), (1, 0.0), (5, 0.4), (8, 0.9), (13, 0.0)]);
    let dial = curve(&[
        (0, 0.0),
        (5, 0.0),
        (6, 0.0),
        (7, -0.0002),
        (8, -0.0008),
        (10, -0.0032),
        (13, -0.0094),
    ]);
    Scene {
        fps: 60.0,
        bones: vec![
            bone("Root", None, vec![1, 2], None),
            bone("Arm", Some(0), Vec::new(), Some(arm)),
            bone("Dial", Some(0), Vec::new(), Some(dial)),
        ],
        is_looped: None,
        priority: None,
        held: Vec::new(),
        is_nlerp: None,
    }
}

/// The frames a joint is keyed at, and their easings.
fn frame_keys(playback: &Playback, name: &str, fps: f64) -> Vec<(i64, Easing)> {
    playback.keys[name]
        .iter()
        .map(|key| ((playback.times[key.0] * fps).round() as i64 + 1, key.3))
        .collect()
}

#[test]
fn a_baked_clip_keys_a_joint_easing_out_of_rest_at_its_frames() {
    let scene = easing_out_scene();
    let (playback, _) = check_played(&scene);
    let dial = frame_keys(&playback, "Dial", scene.fps);
    let frames: Vec<i64> = dial.iter().map(|key| key.0).collect();
    assert!(frames.windows(4).any(|run| run == [5, 6, 7, 8]));
    assert!(dial.iter().all(|key| key.1.is_linear()));

    // Converting what it plays gives the same keys.
    let mut rebaked = easing_out_scene();
    for bone in &mut rebaked.bones[1..] {
        let frames: Vec<(i64, f32)> = std::iter::once((0, 0.0))
            .chain((0..13).map(|sample| {
                let time = key_time(sample, scene.fps);
                let (translation, _) = playback.sample(&bone.name, time).unwrap();
                (sample as i64 + 1, translation[0] as f32)
            }))
            .collect();
        bone.translation.axes[0] = Axis::Curve(curve(&frames));
    }
    let (again, _) = written(&rebaked);
    for name in ["Arm", "Dial"] {
        assert_eq!(
            frame_keys(&again, name, scene.fps),
            frame_keys(&playback, name, scene.fps)
        );
    }
}

#[test]
fn an_nlerp_sequence_comes_back_on_the_fast_path() {
    // Linear keys every 4 frames of a turn about a tilted axis, blended as
    // Roblox's fast path blends them.
    let keys: Vec<(usize, Quat)> = (0..=6)
        .map(|key| {
            let angle = key as f64 * 30.0;
            let turn = math::mul(
                &math::axis_rotation(0, angle),
                &math::axis_rotation(2, angle / 2.0),
            );
            (key * 4, math::quat_from_mat(&turn))
        })
        .collect();
    let nlerped = |sample: f64| {
        let index = ((sample / 4.0) as usize).min(5);
        let (from, to) = (&keys[index], &keys[index + 1]);
        let alpha = (sample - from.0 as f64) / 4.0;
        let to_rotation = math::same_side(&from.1, &to.1);
        ([0.0; 3], math::nlerp(&from.1, &to_rotation, alpha))
    };
    // With no path named, the fast path's 7 poses are fewer.
    for is_nlerp in [None, Some(true)] {
        let scene = Scene {
            is_nlerp,
            ..baked_scene(60.0, 25, nlerped)
        };
        let (playback, keyframes) = check_played_against(&scene, |_, sample| nlerped(sample));
        assert!(playback.is_nlerp);
        assert_eq!(keyframes.len(), 7);
    }
    let scene = Scene {
        is_nlerp: Some(false),
        ..baked_scene(60.0, 25, nlerped)
    };
    let (playback, keyframes) = check_played(&scene);
    assert!(!playback.is_nlerp);
    assert!(keyframes.len() > 7);
}

/// A bone that turns 20 degrees a frame times `scale`, a third less to two
/// thirds more as it goes, about an axis that tilts: its pose at a sample.
fn turning(scale: f64) -> impl Fn(f64) -> (Vec3, Quat) {
    move |sample| {
        let turn = math::mul(
            &math::axis_rotation(0, scale * (20.0 * sample + 40.0 * (sample / 3.0).sin())),
            &math::axis_rotation(2, scale * 30.0 * (sample / 5.0).sin()),
        );
        ([0.0; 3], math::quat_from_mat(&turn))
    }
}

#[test]
fn a_clip_is_keyed_for_the_path_its_file_names() {
    // A Fist that turns fast at every frame beside an Arm that sways. Between
    // two frames the Fist's rotation vectors blend up to 0.09 degrees from
    // its nlerp, so the two paths play its frames apart. The Arm's sway is
    // slow, as curves keyed by hand are.
    let scene = |is_nlerp: Option<bool>| Scene {
        is_nlerp,
        ..arm_and_fist_scene(sway(2.0, 0.02), turning(0.6))
    };
    let keys_of = |playback: &Playback, name: &str| -> Vec<(usize, Easing)> {
        let keys = playback.keys[name].iter();
        keys.map(|key| (key.0, key.3)).collect()
    };

    let fast = scene(Some(true));
    let (playback, keyframes) = check_played_against(&fast, blended(&fast, fit::Blend::Nlerp));
    assert!(playback.is_nlerp);
    assert_eq!(keyframes.len(), 240);
    assert_eq!(keys_of(&playback, "Arm").len(), 240);

    // A file that names the normal path was baked from a sequence's keys, so
    // the Arm keeps the keys it doesn't play within float noise without.
    let normal = scene(Some(false));
    let turned = blended(&normal, fit::Blend::RotationVector);
    let (playback, keyframes) = check_played_against(&normal, &turned);
    assert!(!playback.is_nlerp);
    assert_eq!(keyframes.len(), 240);
    assert_eq!(keys_of(&playback, "Fist").len(), 240);
    assert!(keys_of(&playback, "Arm").len() >= 220);
    let farthest = farthest_turn(&normal, &playback, &turned);
    assert!(farthest <= 0.000005, "{farthest} radians");

    // With no path named, the normal path's poses are the fewer, and the Arm
    // is thinned to the tolerance as a curve.
    let (unnamed, unnamed_keyframes) = check_played(&scene(None));
    assert!(!unnamed.is_nlerp);
    assert_eq!(unnamed_keyframes.len(), 240);
    assert_eq!(keys_of(&unnamed, "Fist"), keys_of(&playback, "Fist"));
    assert!(keys_of(&unnamed, "Arm").len() <= 48);
}

#[test]
fn a_bake_that_names_the_fast_path_is_keyed_at_every_frame() {
    // A Fist with a key at every frame of a fast-path bake. Between two
    // frames the rotation vector's blend of them is up to 0.015 degrees from
    // the nlerp the bake plays at the least `scale`, and 0.38 at the most. It
    // turns all clip long, or is held for `pause` frames from frame 100,
    // where the normal path would need no key of it. The Arm sways, which
    // that path would thin to a sixth of its frames, or is held off its rest.
    let held = |_| {
        (
            [0.1, 0.0, 0.0],
            math::from_rotation_vector(&[0.3, 0.2, 0.1]),
        )
    };
    let bakes = [
        (0.25, 0),
        (0.4, 0),
        (0.6, 0),
        (1.0, 0),
        (0.25, 2),
        (0.25, 80),
        (0.6, 2),
        (0.6, 138),
    ];
    for (scale, pause) in bakes {
        let fist = move |sample: f64| {
            let turned = if sample <= 100.0 {
                sample
            } else {
                (sample - f64::from(pause)).max(100.0)
            };
            turning(scale)(turned)
        };
        let scenes = [
            baked_scene(60.0, 240, fist),
            arm_and_fist_scene(sway(2.0, 0.02), fist),
            arm_and_fist_scene(held, fist),
        ];
        for (index, scene) in scenes.into_iter().enumerate() {
            let scene = Scene {
                is_nlerp: Some(true),
                ..scene
            };
            let (playback, keyframes) =
                check_played_against(&scene, blended(&scene, fit::Blend::Nlerp));
            assert!(
                playback.is_nlerp,
                "scene {index} at {scale}, held for {pause}"
            );
            assert_eq!(keyframes.len(), 240);
        }
    }
}

#[test]
fn one_keyframe_stays_on_the_path_its_file_names() {
    // A clip of one frame. Its key shapes nothing, and Roblox plays a
    // sequence of one keyframe on the fast path when its poses are Linear.
    let pose = |_| {
        (
            [0.1, 0.0, 0.0],
            math::from_rotation_vector(&[0.3, 0.2, 0.1]),
        )
    };
    let played = |is_nlerp: bool| {
        let scene = Scene {
            is_nlerp: Some(is_nlerp),
            ..baked_scene(60.0, 1, pose)
        };
        let (playback, keyframes) = check_played(&scene);
        assert_eq!(keyframes.len(), 1);
        let easings: Vec<Easing> = playback.keys["Bone"].iter().map(|key| key.3).collect();
        (playback.is_nlerp, easings)
    };
    assert_eq!(played(true), (true, vec![Easing::Linear]));
    assert_eq!(played(false), (false, vec![Easing::CubicInOut]));
}

/// A KeyframeSequence's key: a sample, a translation, a rotation vector and
/// an easing.
type SequenceKey = (usize, Vec3, Vec3, Easing);

/// A joint's name and its keys.
type KeyedJoint<'a> = (&'a str, &'a [SequenceKey]);

/// Four seconds of joints baked at every frame from what Roblox's normal
/// path plays of each one's keys, in a file that names that path.
fn keyed_scene(joints: &[KeyedJoint]) -> Scene {
    let mut bones = vec![bone("Root", None, (1..=joints.len()).collect(), None)];
    for &(name, keys) in joints {
        bones.push(baked_bone(name, Some(0), 60.0, 240, |sample| {
            eased(keys, sample)
        }));
    }
    Scene {
        fps: 60.0,
        bones,
        is_looped: None,
        priority: None,
        held: Vec::new(),
        is_nlerp: Some(false),
    }
}

/// `farthest_turn` of a `keyed_scene` from what its keys play.
fn farthest_from_keys(playback: &Playback, joints: &[KeyedJoint]) -> f64 {
    farthest_turn(&keyed_scene(joints), playback, &|bone, sample| {
        eased(joints[bone - 1].1, sample)
    })
}

/// `check_played` of a `keyed_scene` against what its keys play.
fn check_keyed(joints: &[KeyedJoint], is_looped: bool) -> (Playback, Vec<(f32, Vec<DecodedPose>)>) {
    let mut scene = keyed_scene(joints);
    scene.is_looped = is_looped.then_some(true);
    check_played_against(&scene, |bone, sample| eased(joints[bone - 1].1, sample))
}

/// An Arm's keys: a sway of two degrees, eased from key to key.
const SWAY_KEYS: [SequenceKey; 5] = [
    (0, [0.0; 3], [0.0; 3], Easing::CubicInOut),
    (60, [0.0; 3], [0.03, 0.02, 0.0], Easing::CubicInOut),
    (120, [0.0; 3], [-0.03, 0.0, 0.02], Easing::CubicInOut),
    (180, [0.0; 3], [0.02, -0.02, 0.0], Easing::CubicInOut),
    (239, [0.0; 3], [0.0; 3], Easing::Linear),
];

#[test]
fn fast_moves_keyed_by_hand_stay_on_the_normal_path() {
    // Joints that rest, turn 80 to 120 degrees in three to eight frames and
    // hold there, eased or Linear. At its fastest each move plays 0.07
    // degrees or more from the nlerp of the two frames it is between.
    let swing: [SequenceKey; 5] = [
        (0, [0.0; 3], [0.0; 3], Easing::CubicInOut),
        (100, [0.0; 3], [0.0; 3], Easing::CubicInOut),
        (108, [0.0; 3], [1.5, 0.75, 0.0], Easing::CubicOut),
        (200, [0.0; 3], [1.5, 0.75, 0.0], Easing::Linear),
        (239, [0.0; 3], [1.5, 0.75, 0.0], Easing::Linear),
    ];
    let swing_back: [SequenceKey; 6] = [
        (0, [0.0; 3], [0.0; 3], Easing::CubicIn),
        (50, [0.0; 3], [0.0; 3], Easing::CubicInOut),
        (56, [0.0; 3], [-1.2, 0.3, 0.6], Easing::CubicIn),
        (150, [0.0; 3], [-1.2, 0.3, 0.6], Easing::CubicInOut),
        (155, [0.0; 3], [0.2, -1.0, 0.4], Easing::Linear),
        (239, [0.0; 3], [0.2, -1.0, 0.4], Easing::Linear),
    ];
    let snap: [SequenceKey; 4] = [
        (0, [0.0; 3], [0.0; 3], Easing::Linear),
        (100, [0.0; 3], [0.0; 3], Easing::Linear),
        (103, [0.0; 3], [0.0, 2.0, 0.5], Easing::Linear),
        (239, [0.0; 3], [0.0, 2.0, 0.5], Easing::Linear),
    ];
    let both: [KeyedJoint; 3] = [("Arm", &SWAY_KEYS), ("Fist", &swing), ("Dial", &swing_back)];
    let cases: [(&[KeyedJoint], bool); 4] = [
        (&both, false),
        (&both, true),
        (&[("Arm", &SWAY_KEYS), ("Fist", &snap)], false),
        (&[("Fist", &snap)], false),
    ];
    for (index, (joints, is_looped)) in cases.into_iter().enumerate() {
        let (playback, keyframes) = check_keyed(joints, is_looped);
        assert!(!playback.is_nlerp, "case {index}");
        let keyed: BTreeSet<usize> = joints
            .iter()
            .flat_map(|(_, keys)| keys.iter().map(|key| key.0))
            .collect();
        assert!(
            keyframes.len() <= keyed.len(),
            "{} keyframes for case {index}",
            keyframes.len()
        );
    }
}

#[test]
fn keys_the_fast_path_would_take_are_left_to_it_only_when_no_path_is_named() {
    // A Fist that turns nine degrees between two Linear keys, which nlerp
    // plays within the tolerance: the keys come back all Linear and evenly
    // spaced, as the fast path takes them.
    let fist: [SequenceKey; 2] = [
        (0, [0.0; 3], [0.1, 0.05, 0.0], Easing::Linear),
        (239, [0.0; 3], [0.25, 0.1, 0.02], Easing::Linear),
    ];
    let joints: [KeyedJoint; 1] = [("Fist", &fist)];
    let easings = |playback: &Playback| -> Vec<(usize, Easing)> {
        let keys = playback.keys["Fist"].iter();
        keys.map(|key| (key.0, key.3)).collect()
    };

    // A file that names the normal path: the last key is made Cubic.
    let (playback, _) = check_keyed(&joints, false);
    assert!(!playback.is_nlerp);
    assert_eq!(
        easings(&playback),
        [(0, Easing::Linear), (1, Easing::CubicInOut)]
    );

    // The same frames in a file that names none play near them on either.
    let unnamed = Scene {
        is_nlerp: None,
        ..keyed_scene(&joints)
    };
    let (playback, _) = check_played_against(&unnamed, |_, sample| eased(&fist, sample));
    assert!(playback.is_nlerp);
    assert_eq!(
        easings(&playback),
        [(0, Easing::Linear), (1, Easing::Linear)]
    );
}

#[test]
fn a_joint_keyed_at_nearly_every_frame_stays_on_the_normal_path() {
    // A Fist keyed Linear at every frame but `gaps` of them, turning 3 to 13
    // degrees a frame about an axis that tilts, in a sequence that plays on
    // the normal path: its keyframes are uneven, or with no gap its last key
    // is Cubic, which shapes nothing. Where it is fastest the rotation
    // vector's blend of two frames, which it plays, is 0.017 degrees from
    // their nlerp. It comes back within float noise, 0.000005 radians, of
    // what its keys play.
    let fist = |gaps: usize| -> Vec<SequenceKey> {
        (0..240)
            .filter(|&frame| gaps == 0 || frame == 0 || frame % (240 / (gaps + 1)) != 0)
            .map(|frame| {
                let sample = frame as f64;
                let turn = [
                    0.14 * sample + 0.28 * (sample / 3.0).sin(),
                    0.2 * (sample / 5.0).sin(),
                    0.0,
                ];
                let easing = if gaps == 0 && frame == 239 {
                    Easing::CubicInOut
                } else {
                    Easing::Linear
                };
                (frame, [0.0; 3], turn, easing)
            })
            .collect()
    };
    let keys_of = |playback: &Playback, name: &str| playback.keys[name].len();
    for gaps in 0..=4 {
        let fist = fist(gaps);
        let joints: [KeyedJoint; 1] = [("Fist", &fist)];
        let (playback, _) = check_keyed(&joints, false);
        assert!(!playback.is_nlerp, "{gaps} gaps");
        assert_eq!(keys_of(&playback, "Fist"), 240 - gaps);
        let farthest = farthest_from_keys(&playback, &joints);
        assert!(farthest <= 0.000005, "{farthest} radians, {gaps} gaps");
    }
    // Beside an Arm keyed by hand, which has a key in each of its gaps.
    for gaps in [0, 1, 3] {
        let fist = fist(gaps);
        let joints: [KeyedJoint; 2] = [("Arm", &SWAY_KEYS), ("Fist", &fist)];
        let (playback, keyframes) = check_keyed(&joints, false);
        assert!(!playback.is_nlerp, "{gaps} gaps beside the Arm");
        assert_eq!(keyframes.len(), 240);
        assert_eq!(keys_of(&playback, "Fist"), 240 - gaps);
        assert_eq!(keys_of(&playback, "Arm"), 5);
        let farthest = farthest_from_keys(&playback, &joints);
        assert!(farthest <= 0.000005, "{farthest} radians, {gaps} gaps");
    }
}

#[test]
fn a_bake_near_half_a_turn_is_keyed_as_the_fast_path_reads_it() {
    // A bone just short of half a turn about an axis that shakes, in a file
    // that names the fast path. The normal path reads a key there up to 0.004
    // degrees off, and the fast path reads it finely.
    let shake = |sample: f64| (sample * 12.9898).sin() * 43758.5453 % 1.0;
    let scene = baked_scene(60.0, 120, |sample| {
        let axis = [
            0.6 + 0.1 * shake(sample),
            0.64 + 0.1 * shake(sample + 0.5),
            0.48,
        ];
        let turn = 179.95f64.to_radians() / math::length(&axis);
        (
            [0.0; 3],
            math::from_rotation_vector(&axis.map(|part| part * turn)),
        )
    });
    let scene = Scene {
        is_nlerp: Some(true),
        ..scene
    };
    let (playback, keyframes) = check_played(&scene);
    assert!(playback.is_nlerp);
    assert_eq!(keyframes.len(), 120);
    let sampler = Sampler::new(&scene).unwrap();
    for key in &playback.keys["Bone"] {
        let sample = math::quat_from_mat(&sampler.pose(0, key.0).rotation);
        let apart = math::angle_between(&key.2, &sample);
        assert!(
            apart < 0.000001,
            "key {} is read {apart} radians off",
            key.0
        );
    }
}

#[test]
fn a_held_bone_is_identity_in_every_keyframe_over_its_curves() {
    let mut scene = test_scene();
    scene.bones[3].rotation.axes[0] = Axis::Curve(curve(&[(0, 0.0), (3, 0.0001)]));
    scene.held = vec![3];
    let (playback, keyframes) = written(&scene);
    let pose = vec![
        ("Root", 0.0),
        ("Middle", 0.0),
        ("Animated", 1.0),
        ("Still", 1.0),
    ];
    assert_eq!(weights(&keyframes), vec![pose; 3]);
    for (_, poses) in &keyframes {
        let still = poses.iter().find(|pose| pose.name == "Still").unwrap();
        assert_eq!(
            still.numbers,
            [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
        );
        assert_eq!(still.easing, Easing::Linear);
    }
    assert_eq!(playback.keys["Still"].len(), 3);
}

/// Lower turns and Arm, two bones below it, is keyed. Upper, between them,
/// has the curves a bake gives a bone under one that moves: its rest but for
/// float noise, 0.0000001 studs and 0.0000017 degrees.
fn noise_scene() -> Scene {
    let noise = |values: [f32; 2]| {
        let frames = [0, 1, 2, 3, 4, 5, 6].map(|frame| (frame, values[frame as usize % 2]));
        Axis::Curve(curve(&frames))
    };
    let mut lower = bone("Lower", Some(0), vec![2], None);
    lower.rotation.axes[0] = Axis::Curve(curve(&[(0, 0.0), (1, 0.0), (6, 90.0)]));
    let mut upper = bone("Upper", Some(1), vec![3], None);
    upper.translation.value = [0.0, 0.4000001, 0.0];
    upper.translation.axes[1] = noise([0.4000001, 0.4000002]);
    upper.rotation.axes[0] = noise([0.0000017, -0.0000017]);
    let mut arm = bone("Arm", Some(2), Vec::new(), None);
    arm.rotation.axes[0] = Axis::Curve(curve(&[(0, 0.0), (1, 0.0), (2, 30.0), (6, 30.0)]));
    Scene {
        fps: 60.0,
        bones: vec![bone("Root", None, vec![1], None), lower, upper, arm],
        is_looped: None,
        priority: None,
        held: Vec::new(),
        is_nlerp: None,
    }
}

#[test]
fn a_bone_whose_curves_are_only_float_noise_is_not_keyed() {
    let scene = noise_scene();
    assert!(scene.bones[2].is_animated());
    let (playback, keyframes) = written(&scene);
    assert!(playback.keys["Upper"].is_empty());
    let weight_of = |poses: &[(&str, f32)], name: &str| {
        let pose = poses.iter().find(|pose| pose.0 == name);
        pose.map(|pose| pose.1)
    };
    // Lower and Arm are each keyed at the first and the last keyframe, and
    // Arm at the one between. Upper only carries Arm.
    let keyed: Vec<[Option<f32>; 3]> = weights(&keyframes)
        .iter()
        .map(|poses| ["Lower", "Upper", "Arm"].map(|name| weight_of(poses, name)))
        .collect();
    assert_eq!(
        keyed,
        [
            [Some(1.0), Some(0.0), Some(1.0)],
            [Some(0.0), Some(0.0), Some(1.0)],
            [Some(1.0), Some(0.0), Some(1.0)],
        ]
    );

    // Named in `roblox_held`, it is keyed at its rest.
    let held = Scene {
        held: vec![2],
        ..noise_scene()
    };
    let (playback, keyframes) = written(&held);
    assert_eq!(playback.keys["Upper"].len(), keyframes.len());
    for poses in weights(&keyframes) {
        assert_eq!(weight_of(&poses, "Upper"), Some(1.0));
    }
}

/// Arm turns, and Fist is `radians` and `studs` off its rest at every frame.
fn off_rest_scene(radians: f64, studs: f64) -> Scene {
    let level = |value: f64| Axis::Curve(curve(&[(0, 0.0), (1, value as f32), (6, value as f32)]));
    let mut arm = bone("Arm", None, vec![1], None);
    arm.rotation.axes[0] = Axis::Curve(curve(&[(0, 0.0), (1, 0.0), (6, 30.0)]));
    let mut fist = bone("Fist", Some(0), Vec::new(), None);
    fist.translation.axes[1] = level(studs);
    fist.rotation.axes[2] = level(radians.to_degrees());
    Scene {
        fps: 60.0,
        bones: vec![arm, fist],
        is_looped: None,
        priority: None,
        held: Vec::new(),
        is_nlerp: None,
    }
}

/// The level is 0.000005 radians and 0.000002 studs: Fist is 0.9 and 1.1 of
/// it off its rest.
#[test]
fn a_joint_is_keyed_from_just_past_the_at_rest_level() {
    let is_keyed = |radians: f64, studs: f64| {
        let (playback, _) = written(&off_rest_scene(radians, studs));
        playback
            .keys
            .get("Fist")
            .is_some_and(|keys| !keys.is_empty())
    };
    assert!(!is_keyed(0.0000045, 0.0));
    assert!(is_keyed(0.0000055, 0.0));
    assert!(!is_keyed(0.0, 0.0000018));
    assert!(is_keyed(0.0, 0.0000022));
    assert!(!is_keyed(0.0000045, 0.0000018));
}

#[test]
fn rejects_a_clip_that_leaves_every_bone_at_its_rest() {
    let mut scene = noise_scene();
    for bone in [1, 3] {
        scene.bones[bone].rotation.axes[0] = Axis::Held(0.0);
    }
    let error = clip_from_scene(&scene).err().unwrap();
    assert!(error.to_string().contains("at its rest"), "{error}");

    scene.held = vec![2];
    assert!(clip_from_scene(&scene).is_ok_and(|clip| clip.times.len() == 2));
}

fn node(name: &str, props: Vec<Property>, children: Vec<Node>) -> Node {
    Node {
        name: name.to_string(),
        props,
        children,
    }
}

fn string(value: &str) -> Property {
    Property::String(value.as_bytes().to_vec())
}

/// A `Properties70` holding one custom property, or none.
fn custom_property(property: Option<(&str, &str, Property)>) -> Node {
    let children = property
        .into_iter()
        .map(|(name, ty, value)| {
            node(
                "P",
                vec![string(name), string(ty), string(""), string("A+U"), value],
                Vec::new(),
            )
        })
        .collect();
    node("Properties70", Vec::new(), children)
}

/// An FBX's nodes: an armature `Null` holding one `LimbNode`, which moves
/// along X from frame 0 to 1, with a custom property on each.
fn settings_fbx(
    on_armature: Option<(&str, &str, Property)>,
    on_bone: Option<(&str, &str, Property)>,
) -> Vec<Node> {
    let ticks_per_frame = (TICKS_PER_SECOND / 60.0) as i64;
    let connection = |props: Vec<Property>| node("C", props, Vec::new());

    vec![
        node(
            "GlobalSettings",
            Vec::new(),
            vec![custom_property(Some((
                "TimeMode",
                "enum",
                Property::I32(3),
            )))],
        ),
        node(
            "Objects",
            Vec::new(),
            vec![
                node(
                    "Model",
                    vec![
                        Property::I64(1),
                        string("Armature\0\x01Model"),
                        string("Null"),
                    ],
                    vec![custom_property(on_armature)],
                ),
                node(
                    "Model",
                    vec![
                        Property::I64(2),
                        string("Bone\0\x01Model"),
                        string("LimbNode"),
                    ],
                    vec![custom_property(on_bone)],
                ),
                node(
                    "AnimationCurveNode",
                    vec![Property::I64(3), string("T\0\x01AnimCurveNode"), string("")],
                    Vec::new(),
                ),
                node(
                    "AnimationCurve",
                    vec![Property::I64(4), string("\0\x01AnimCurve"), string("")],
                    vec![
                        node(
                            "KeyTime",
                            vec![Property::I64Array(vec![0, ticks_per_frame])],
                            Vec::new(),
                        ),
                        node(
                            "KeyValueFloat",
                            vec![Property::F32Array(vec![0.0, 1.0])],
                            Vec::new(),
                        ),
                    ],
                ),
            ],
        ),
        node(
            "Connections",
            Vec::new(),
            vec![
                connection(vec![string("OO"), Property::I64(1), Property::I64(0)]),
                connection(vec![string("OO"), Property::I64(2), Property::I64(1)]),
                connection(vec![
                    string("OP"),
                    Property::I64(3),
                    Property::I64(2),
                    string("Lcl Translation"),
                ]),
                connection(vec![
                    string("OP"),
                    Property::I64(4),
                    Property::I64(3),
                    string("d|X"),
                ]),
            ],
        ),
    ]
}

/// Converts the nodes through to a `.rbxm` and reads back `Loop` and
/// `Priority`.
fn converted_settings(nodes: &[Node]) -> (Variant, Variant) {
    let clip = clip_from_scene(&scene::read(nodes).unwrap()).unwrap();
    let bytes = write_keyframe_sequence(&clip, "settings").unwrap();
    let (dom, sequence) = decode(&bytes);
    let sequence = dom.get_by_ref(sequence).unwrap();
    (
        property(sequence, "Loop").clone(),
        property(sequence, "Priority").clone(),
    )
}

#[test]
fn clip_settings_default_to_not_looped_action() {
    let (is_looped, priority) = converted_settings(&settings_fbx(None, None));
    assert_eq!(is_looped, Variant::Bool(false));
    assert_eq!(priority, Variant::Enum(Enum::from_u32(2)));
}

#[test]
fn clip_settings_from_an_int32_bool_and_a_kstring() {
    let nodes = settings_fbx(
        Some(("roblox_priority", "KString", string("Action2"))),
        Some(("roblox_looped", "bool", Property::I32(1))),
    );
    let (is_looped, priority) = converted_settings(&nodes);
    assert_eq!(is_looped, Variant::Bool(true));
    assert_eq!(priority, Variant::Enum(Enum::from_u32(3)));
}

#[test]
fn clip_settings_from_a_numeric_priority() {
    let nodes = settings_fbx(
        Some(("roblox_looped", "bool", Property::I32(0))),
        Some(("roblox_priority", "int", Property::I32(4))),
    );
    let (is_looped, priority) = converted_settings(&nodes);
    assert_eq!(is_looped, Variant::Bool(false));
    assert_eq!(priority, Variant::Enum(Enum::from_u32(4)));
}

#[test]
fn the_path_a_file_names_is_read_from_roblox_nlerp() {
    let is_nlerp = |property: Option<(&str, &str, Property)>| {
        scene::read(&settings_fbx(property, None)).map(|scene| scene.is_nlerp)
    };
    let named = |value: Property| is_nlerp(Some(("roblox_nlerp", "bool", value)));
    assert_eq!(is_nlerp(None).unwrap(), None);
    assert_eq!(named(Property::I32(1)).unwrap(), Some(true));
    assert_eq!(named(Property::I32(0)).unwrap(), Some(false));
    assert_eq!(named(string("true")).unwrap(), Some(true));
    assert_eq!(named(string("false")).unwrap(), Some(false));
    let values = [
        string("fast"),
        Property::F64(0.5),
        Property::I32(2),
        Property::I64(-1),
    ];
    for value in values {
        let error = named(value).err().unwrap();
        assert!(error.to_string().contains("roblox_nlerp must be a bool"));
    }
}

#[test]
fn a_looped_clip_is_read_from_0_or_1_only() {
    let nodes = settings_fbx(Some(("roblox_looped", "bool", Property::I32(2))), None);
    let error = scene::read(&nodes).err().unwrap();
    assert!(error.to_string().contains("roblox_looped must be a bool"));
}

#[test]
fn the_fixture_names_no_path_and_is_thinned_on_the_normal_path() {
    let scene = scene::read(&reader::read(&fixture("prime.fbx")).unwrap()).unwrap();
    assert_eq!(scene.is_nlerp, None);
    let (playback, keyframes) = written(&scene);
    assert!(!playback.is_nlerp);
    assert_eq!(keyframes.len(), 74);
    let poses: usize = playback.keys.values().map(Vec::len).sum();
    assert!(poses < 8 * 74, "{poses} poses");
}

#[test]
fn clip_settings_reject_an_unknown_priority() {
    let nodes = settings_fbx(Some(("roblox_priority", "KString", string("Fast"))), None);
    assert!(scene::read(&nodes).is_err());
}

#[test]
fn an_axis_without_a_curve_holds_its_curve_nodes_value() {
    let mut nodes = settings_fbx(None, None);
    let curve_node = &mut nodes[1].children[2];
    curve_node.children.push(node(
        "Properties70",
        Vec::new(),
        vec![node(
            "P",
            vec![
                string("d|Y"),
                string("Number"),
                string(""),
                string("A"),
                Property::F64(2.5),
            ],
            Vec::new(),
        )],
    ));
    let scene = scene::read(&nodes).unwrap();
    let translation = scene.bones[0].translation.sample(0.0);
    assert_eq!(translation, [0.0, 2.5, 0.0]);
}

/// A `P` node of a `Properties70`.
fn p(name: &str, ty: &str, values: Vec<Property>) -> Node {
    let mut props = vec![string(name), string(ty), string(""), string("A")];
    props.extend(values);
    node("P", props, Vec::new())
}

#[test]
fn rejects_values_that_are_not_finite() {
    let curve_values = |nodes: &mut Vec<Node>, values: Property| {
        nodes[1].children[3].children[1].props = vec![values];
    };
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut nodes = settings_fbx(None, None);
        curve_values(&mut nodes, Property::F32Array(vec![0.0, value]));
        let error = scene::read(&nodes).err().unwrap();
        assert!(format!("{error:?}").contains("not finite"), "{error:?}");
    }

    // A float64 past float32's range.
    let mut nodes = settings_fbx(None, None);
    curve_values(&mut nodes, Property::F64Array(vec![0.0, 1e300]));
    assert!(scene::read(&nodes).is_err());
    let mut nodes = settings_fbx(None, None);
    curve_values(&mut nodes, Property::F64Array(vec![0.0, 1.0]));
    assert!(scene::read(&nodes).is_ok());

    // A bone's static value, and what a curve node's axis without a curve holds.
    for value in [f64::NAN, f64::INFINITY] {
        let vector = || vec![Property::F64(0.0), Property::F64(value), Property::F64(0.0)];
        let mut nodes = settings_fbx(None, None);
        nodes[1].children[1].children = vec![node(
            "Properties70",
            Vec::new(),
            vec![p("Lcl Rotation", "Lcl Rotation", vector())],
        )];
        let error = scene::read(&nodes).err().unwrap();
        assert!(format!("{error:?}").contains("not finite"), "{error:?}");

        let mut nodes = settings_fbx(None, None);
        nodes[1].children[2].children.push(node(
            "Properties70",
            Vec::new(),
            vec![p("d|Y", "Number", vec![Property::F64(value)])],
        ));
        let error = scene::read(&nodes).err().unwrap();
        assert!(format!("{error:?}").contains("not finite"), "{error:?}");
    }
}

#[test]
fn rejects_an_hour_long_clip() {
    let mut scene = test_scene();
    let hours = curve(&[(0, 0.0), (60 * 60 * 60 + 1, 1.0)]);
    scene.bones[2].translation.axes[0] = Axis::Curve(hours);
    let error = clip_from_scene(&scene).err().unwrap();
    assert!(error.to_string().contains("3600 seconds"), "{error}");
}

#[test]
fn rejects_a_clip_of_too_many_poses() {
    let mut scene = test_scene();
    scene.fps = 1000.0;
    let long = curve_at(scene.fps, &[(0, 0.0), (MAX_POSES as i64 / 2 + 1, 1.0)]);
    scene.bones[2].translation.axes[0] = Axis::Curve(long);
    assert!(clip_from_scene(&scene).is_ok_and(|clip| clip.times.len() < 1000));

    let also_long = curve_at(scene.fps, &[(0, 0.0), (MAX_POSES as i64 / 2 + 1, 1.0)]);
    scene.bones[3].translation.axes[0] = Axis::Curve(also_long);
    let error = clip_from_scene(&scene).err().unwrap();
    assert!(error.to_string().contains("2 bones"), "{error}");
    assert!(error.to_string().contains("poses"), "{error}");
}

/// `settings_fbx`'s nodes with its bone `depth` deep, the last of a chain of
/// bones.
fn deep_fbx(depth: usize) -> Vec<Node> {
    let mut nodes = settings_fbx(None, None);
    let connection = |child: i64, parent: i64| {
        let props = vec![string("OO"), Property::I64(child), Property::I64(parent)];
        node("C", props, Vec::new())
    };
    let mut parent = 1;
    for id in (10..).take(depth - 1) {
        let name = format!("Above{id}\0\x01Model");
        nodes[1].children.push(node(
            "Model",
            vec![Property::I64(id), string(&name), string("LimbNode")],
            vec![custom_property(None)],
        ));
        nodes[2].children.push(connection(id, parent));
        parent = id;
    }
    nodes[2].children[1] = connection(2, parent);
    nodes
}

#[test]
fn rejects_a_skeleton_too_deep() {
    let deepest = scene::read(&deep_fbx(scene::MAX_DEPTH)).unwrap();
    let clip = clip_from_scene(&deepest).unwrap();
    assert!(write_keyframe_sequence(&clip, "deep").is_ok());

    for depth in [scene::MAX_DEPTH + 1, 20_000] {
        let error = scene::read(&deep_fbx(depth)).err().unwrap();
        assert!(error.to_string().contains("256 bones deep"), "{error}");
    }
}

/// `settings_fbx`'s nodes at a custom frame rate.
fn custom_rate_fbx(fps: f64) -> Vec<Node> {
    let mut nodes = settings_fbx(None, None);
    let p = |name: &str, ty: &str, value: Property| {
        node(
            "P",
            vec![string(name), string(ty), string(""), string(""), value],
            Vec::new(),
        )
    };
    nodes[0].children = vec![node(
        "Properties70",
        Vec::new(),
        vec![
            p("TimeMode", "enum", Property::I32(14)),
            p("CustomFrameRate", "double", Property::F64(fps)),
        ],
    )];
    nodes
}

#[test]
fn reads_a_custom_frame_rate() {
    assert_eq!(scene::read(&custom_rate_fbx(300.0)).unwrap().fps, 300.0);
    assert_eq!(scene::read(&custom_rate_fbx(600.0)).unwrap().fps, 600.0);
}

#[test]
fn rejects_a_frame_rate_out_of_range() {
    for fps in [0.0, -60.0, f64::NAN, f64::INFINITY, 5000.0] {
        assert!(scene::read(&custom_rate_fbx(fps)).is_err(), "{fps}");
    }
}

#[test]
fn held_bones_by_name() {
    let held = |value: &str| {
        let nodes = settings_fbx(Some(("roblox_held", "KString", string(value))), None);
        scene::read(&nodes).map(|scene| scene.held)
    };
    assert_eq!(held("").unwrap(), Vec::<usize>::new());
    assert_eq!(held("Bone").unwrap(), vec![0]);
    let error = held("Bone,Nope").err().unwrap();
    assert!(error.to_string().contains("Nope"), "{error}");
    assert_eq!(
        scene::read(&settings_fbx(None, None)).unwrap().held,
        Vec::<usize>::new()
    );
}

#[test]
fn a_held_bone_overrides_its_curves() {
    let nodes = settings_fbx(Some(("roblox_held", "KString", string("Bone"))), None);
    let (playback, keyframes) = written(&scene::read(&nodes).unwrap());
    assert_eq!(weights(&keyframes), vec![vec![("Bone", 1.0)]]);
    let (translation, rotation) = playback.sample("Bone", 0.0).unwrap();
    assert_eq!((translation, rotation), ([0.0; 3], [1.0, 0.0, 0.0, 0.0]));
}
