use super::*;
use rbx_dom_weak::{Instance, types::Variant, ustr};
use reader::{Node, Property};
use scene::{Axis, Bone, Channel, Curve};
use serde_json::Value;
use std::{fs, path::Path};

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
    name: String,
    parent: Option<String>,
    weight: f32,
    numbers: [f64; 12],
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
        let Variant::Float32(weight) = *property(pose, "Weight") else {
            panic!("{}'s Weight is not a float", pose.name);
        };
        out.push(DecodedPose {
            name: pose.name.clone(),
            parent: parent.map(str::to_owned),
            weight,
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

/// Converts `<name>.fbx` and checks it against `<name>.expected.json`: the
/// keys' times exactly, the pose tree's names, parents and weights, and every
/// pose within `POSE_TOLERANCE`. Returns the worst pose difference.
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

    let expected_bones = expected["bones"].as_array().unwrap();

    let expected_keys = expected["keys"].as_array().unwrap();
    assert_eq!(sequence.children().len(), expected_keys.len());

    let mut worst = 0.0f64;
    for (keyframe, expected_key) in sequence.children().iter().zip(expected_keys) {
        let keyframe = dom.get_by_ref(*keyframe).unwrap();
        assert_eq!(keyframe.class, "Keyframe");

        // The expected times are to four places, and the converted are the
        // frames' exact times.
        let fps = expected["fps"].as_f64().unwrap();
        let expected_time = expected_key["time"].as_f64().unwrap();
        let frame_time = (expected_time * fps).round() / fps;
        assert_eq!(
            property(keyframe, "Time"),
            &Variant::Float32(frame_time as f32)
        );

        let mut poses = Vec::new();
        collect_poses(&dom, keyframe, None, &mut poses);

        let expected_poses = expected_key["poses"].as_object().unwrap();
        assert_eq!(
            poses.len(),
            expected_bones.len(),
            "Poses at {expected_time}"
        );

        for (pose, expected_bone) in poses.iter().zip(expected_bones) {
            let bone = &pose.name;
            assert_eq!(bone, expected_bone["name"].as_str().unwrap());
            assert_eq!(
                pose.parent.as_deref(),
                expected_bone["parent"].as_str(),
                "{bone}'s parent"
            );
            assert_eq!(
                f64::from(pose.weight),
                expected_bone["weight"].as_f64().unwrap(),
                "{bone}'s weight"
            );

            let expected_pose = &expected_poses[bone.as_str()];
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

    worst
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
    }
}

#[test]
fn unanimated_bones_carry_weight_zero_or_are_left_out() {
    let clip = clip_from_scene(&test_scene()).unwrap();
    assert_eq!(clip.weights, vec![Some(0.0), Some(0.0), Some(1.0), None]);
}

#[test]
fn frame_zero_is_never_converted() {
    let clip = clip_from_scene(&test_scene()).unwrap();
    let frames: Vec<f64> = clip
        .keys
        .iter()
        .map(|(_, poses)| poses[2].translation[0])
        .collect();
    // Frames 1, 2 and 3; 2 is kept since 1 to 3 bends.
    assert_eq!(frames, vec![1.0, 2.0, 4.0]);
    let times: Vec<f64> = clip.keys.iter().map(|(time, _)| *time).collect();
    assert_eq!(times, vec![0.0, 1.0 / 60.0, 2.0 / 60.0]);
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

#[test]
fn rejects_an_hour_long_clip() {
    let mut scene = test_scene();
    let hours = curve(&[(0, 0.0), (60 * 60 * 60 + 1, 1.0)]);
    scene.bones[2].translation.axes[0] = Axis::Curve(hours);
    let error = clip_from_scene(&scene).err().unwrap();
    assert!(error.to_string().contains("3600 seconds"), "{error}");
}
