use super::*;
use rbx_dom_weak::{Instance, types::Variant, ustr};
use scene::{Bone, Channel, Curve};
use serde_json::Value;
use std::{collections::BTreeMap, fs, path::Path};

/// The FBX keeps float32 values, so poses agree to about this.
const POSE_TOLERANCE: f64 = 1e-4;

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
    parent: Option<String>,
    weight: f32,
    numbers: [f64; 12],
}

/// Every pose under `instance`, by name.
fn collect_poses(
    dom: &WeakDom,
    instance: &Instance,
    parent: Option<&str>,
    out: &mut BTreeMap<String, DecodedPose>,
) {
    for child in instance.children() {
        let pose = dom.get_by_ref(*child).unwrap();
        assert_eq!(pose.class, "Pose");
        let Variant::Float32(weight) = *property(pose, "Weight") else {
            panic!("{}'s Weight is not a float", pose.name);
        };
        let previous = out.insert(
            pose.name.clone(),
            DecodedPose {
                parent: parent.map(str::to_owned),
                weight,
                numbers: cframe_numbers(property(pose, "CFrame")),
            },
        );
        assert!(previous.is_none(), "Two poses named {}", pose.name);
        collect_poses(dom, pose, Some(&pose.name), out);
    }
}

#[test]
fn prime_matches_expected_poses() {
    let bytes = fbx_to_keyframe_sequence(&fixture("prime.fbx"), "prime").unwrap();
    let expected: Value = serde_json::from_slice(&fixture("prime.expected.json")).unwrap();

    let dom = rbx_binary::from_reader(bytes.as_slice()).unwrap();
    let roots = dom.root().children();
    assert_eq!(roots.len(), 1);
    let sequence = dom.get_by_ref(roots[0]).unwrap();
    assert_eq!(sequence.class, "KeyframeSequence");
    assert_eq!(sequence.name, "prime");
    assert_eq!(property(sequence, "Loop"), &Variant::Bool(false));
    assert_eq!(
        property(sequence, "Priority"),
        &Variant::Enum(Enum::from_u32(2))
    );
    assert_eq!(
        property(sequence, "AuthoredHipHeight"),
        &Variant::Float32(2.0)
    );

    let expected_keys = expected["keys"].as_array().unwrap();
    assert_eq!(sequence.children().len(), expected_keys.len());

    let mut worst = 0.0f64;
    for (keyframe, expected_key) in sequence.children().iter().zip(expected_keys) {
        let keyframe = dom.get_by_ref(*keyframe).unwrap();
        assert_eq!(keyframe.class, "Keyframe");

        let expected_time = expected_key["time"].as_f64().unwrap();
        assert_eq!(
            property(keyframe, "Time"),
            &Variant::Float32(expected_time as f32)
        );

        let mut poses = BTreeMap::new();
        collect_poses(&dom, keyframe, None, &mut poses);

        let expected_poses = expected_key["poses"].as_object().unwrap();
        // A bone the expected poses leave out may only be in the tree to
        // carry an animated bone below it.
        for (bone, pose) in &poses {
            if !expected_poses.contains_key(bone) {
                assert_eq!(pose.weight, 0.0, "{bone} is animated, but not expected");
            }
        }

        for (bone, expected_pose) in expected_poses {
            let pose = poses
                .get(bone)
                .unwrap_or_else(|| panic!("No pose for {bone} at {expected_time}"));
            assert_eq!(
                pose.parent.as_deref(),
                expected["parents"][bone].as_str(),
                "{bone}'s parent"
            );
            let numbers = &pose.numbers;

            for (index, expected_number) in expected_pose.as_array().unwrap().iter().enumerate() {
                let difference = (numbers[index] - expected_number.as_f64().unwrap()).abs();
                worst = worst.max(difference);
                assert!(
                    difference <= POSE_TOLERANCE,
                    "{bone} at {expected_time}: number {index} is {}, expected {expected_number}",
                    numbers[index]
                );
            }
        }
    }

    println!("Worst pose difference: {worst:e}");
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
    let ticks_per_frame = (TICKS_PER_SECOND / 60.0) as i64;
    Curve {
        times: frames
            .iter()
            .map(|(frame, _)| frame * ticks_per_frame)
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
            curves: [x, None, None],
        },
        rotation: Channel {
            value: [0.0; 3],
            curves: [None, None, None],
        },
        rotation_order: [0, 1, 2],
        pre_post: None,
    }
}

/// Root, with Middle (holding Animated) and Still under it. Animated moves
/// along X from frame 0 (rest) to frame 3.
fn test_scene(take_start: Option<i64>) -> Scene {
    let moves = curve(&[(0, 0.0), (1, 1.0), (2, 2.0), (3, 4.0)]);
    Scene {
        fps: 60.0,
        bones: vec![
            bone("Root", None, vec![1, 3], None),
            bone("Middle", Some(0), vec![2], None),
            bone("Animated", Some(1), Vec::new(), Some(moves)),
            bone("Still", Some(0), Vec::new(), None),
        ],
        take_start,
        is_looped: None,
        priority: None,
    }
}

#[test]
fn unanimated_bones_carry_weight_zero_or_are_left_out() {
    let clip = clip_from_scene(&test_scene(None)).unwrap();
    assert_eq!(clip.weights, vec![Some(0.0), Some(0.0), Some(1.0), None]);
}

#[test]
fn frame_zero_is_never_converted() {
    let clip = clip_from_scene(&test_scene(None)).unwrap();
    let frames: Vec<f64> = clip
        .keys
        .iter()
        .map(|(_, poses)| poses[2].translation[0])
        .collect();
    // Frames 1, 2 and 3; 2 is kept since 1 to 3 bends.
    assert_eq!(frames, vec![1.0, 2.0, 4.0]);
    assert_eq!(key_time(clip.keys[0].0, clip.fps), 0.0);
}

#[test]
fn clip_starts_at_the_take_start() {
    let ticks_per_frame = (TICKS_PER_SECOND / 60.0) as i64;
    let clip = clip_from_scene(&test_scene(Some(2 * ticks_per_frame))).unwrap();
    let frames: Vec<f64> = clip
        .keys
        .iter()
        .map(|(_, poses)| poses[2].translation[0])
        .collect();
    assert_eq!(frames, vec![2.0, 4.0]);
}
