//! Converts a skeletal animation in a binary FBX into a Roblox
//! KeyframeSequence, saved as a binary model (`.rbxm`).
//!
//! The conversion knows nothing about the rig: each bone becomes a `Pose`
//! named after it, nested as the bones are, and each pose is the bone's local
//! transform against its own rest, `N_rest^-1 * N(t)`. The rest is the bones'
//! static `Lcl` values, which is the pose the scene was in when the file was
//! exported, so a file has to be exported on frame 0 with the skeleton at rest.
//! Frame 0 is never converted: the clip is frames 1 and on, up to the last key.
//!
//! A bone with no animation curves isn't animated. It's left out, unless an
//! animated bone below it needs it in the chain, where it's an identity pose of
//! weight 0 so that a lower-priority animation shows through.
//!
//! The clip's settings are read from custom properties on a root bone or the
//! node above it (Blender's armature object):
//!
//! - `roblox_looped`: a bool, false when missing
//! - `roblox_priority`: an `AnimationPriority` name such as `"Action2"`, or its
//!   value, `Action` when missing

use anyhow::{Context, bail};
use log::warn;
use rbx_dom_weak::{
    InstanceBuilder, WeakDom,
    types::{CFrame, Enum, Matrix3, Vector3},
};

mod math;
mod reader;
mod scene;

use math::{Mat3, Quat, Vec3};
use scene::{Interpolation, Scene, TICKS_PER_SECOND};

/// A blended pose may be this far from the frame it stands in for, in the
/// units of the bones' translation (studs).
const TRANSLATION_TOLERANCE: f64 = 0.004;
/// The same for rotation, in radians.
const ROTATION_TOLERANCE: f64 = 0.006;
/// The longest clip converted, an hour.
const MAX_SECONDS: f64 = 3600.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    Idle,
    Movement,
    Action,
    Action2,
    Action3,
    Action4,
    Core,
}

const PRIORITIES: &[(Priority, &str, u32)] = &[
    (Priority::Idle, "Idle", 0),
    (Priority::Movement, "Movement", 1),
    (Priority::Action, "Action", 2),
    (Priority::Action2, "Action2", 3),
    (Priority::Action3, "Action3", 4),
    (Priority::Action4, "Action4", 5),
    (Priority::Core, "Core", 1000),
];

impl Priority {
    fn from_name(name: &str) -> Option<Self> {
        PRIORITIES
            .iter()
            .find(|(_, n, _)| n.eq_ignore_ascii_case(name))
            .map(|(priority, _, _)| *priority)
    }

    fn from_value(value: i64) -> Option<Self> {
        PRIORITIES
            .iter()
            .find(|(_, _, v)| i64::from(*v) == value)
            .map(|(priority, _, _)| *priority)
    }

    fn value(self) -> u32 {
        PRIORITIES
            .iter()
            .find(|(priority, _, _)| *priority == self)
            .map(|(_, _, value)| *value)
            .unwrap()
    }
}

/// A bone's pose against its rest.
#[derive(Debug, Clone, Copy)]
struct Pose {
    translation: Vec3,
    rotation: Mat3,
}

struct Clip {
    is_looped: bool,
    priority: Priority,
    names: Vec<String>,
    /// Each bone's pose weight, `None` for a bone left out.
    weights: Vec<Option<f32>>,
    children: Vec<Vec<usize>>,
    roots: Vec<usize>,
    /// The kept frames' times in seconds, and every bone's pose at each.
    keys: Vec<(f64, Vec<Pose>)>,
}

/// Converts the FBX in `data` into a `.rbxm` holding one KeyframeSequence
/// named `name`. The same input always gives the same bytes.
pub fn fbx_to_keyframe_sequence(data: &[u8], name: &str) -> anyhow::Result<Vec<u8>> {
    let clip = read_clip(data)?;
    write_keyframe_sequence(&clip, name)
}

fn read_clip(data: &[u8]) -> anyhow::Result<Clip> {
    let nodes = reader::read(data).context("Failed to read the FBX")?;
    clip_from_scene(&scene::read(&nodes)?)
}

fn clip_from_scene(scene: &Scene) -> anyhow::Result<Clip> {
    let frames = sample(scene)?;
    let kept = thin(&frames);

    // Bones are depth first, so each bone's children come after it.
    let mut weights: Vec<Option<f32>> = scene
        .bones
        .iter()
        .map(|bone| bone.is_animated().then_some(1.0))
        .collect();
    for (index, bone) in scene.bones.iter().enumerate().rev() {
        if let Some(parent) = bone.parent
            && weights[index].is_some()
            && weights[parent].is_none()
        {
            weights[parent] = Some(0.0);
        }
    }

    Ok(Clip {
        is_looped: scene.is_looped.unwrap_or(false),
        priority: scene.priority.unwrap_or(Priority::Action),
        names: scene.bones.iter().map(|bone| bone.name.clone()).collect(),
        weights,
        children: scene
            .bones
            .iter()
            .map(|bone| bone.children.clone())
            .collect(),
        roots: (0..scene.bones.len())
            .filter(|&index| scene.bones[index].parent.is_none())
            .collect(),
        keys: kept
            .into_iter()
            .map(|index| (key_time(index + 1, scene.fps), frames[index].clone()))
            .collect(),
    })
}

fn local_matrix(bone: &scene::Bone, rotation: &Vec3) -> Mat3 {
    let rotation = math::euler(bone.rotation_order, rotation);
    match &bone.pre_post {
        Some((pre, post_inverse)) => math::mul(pre, &math::mul(&rotation, post_inverse)),
        None => rotation,
    }
}

/// Frame `frame`'s time in ticks.
fn frame_tick(frame: usize, fps: f64) -> i64 {
    (frame as f64 * TICKS_PER_SECOND / fps).round() as i64
}

/// A keyframe's time in seconds from frame 1, to four places.
fn key_time(frame: usize, fps: f64) -> f64 {
    let seconds = (frame_tick(frame, fps) - frame_tick(1, fps)) as f64 / TICKS_PER_SECOND;
    (seconds * 10_000.0).round() / 10_000.0
}

/// Every bone's pose at every frame from frame 1, frame 0 being the rest.
fn sample(scene: &Scene) -> anyhow::Result<Vec<Vec<Pose>>> {
    let curves = || {
        scene
            .bones
            .iter()
            .flat_map(|bone| bone.translation.curves().chain(bone.rotation.curves()))
    };

    let end = curves()
        .map(|curve| *curve.times.last().unwrap())
        .max()
        .context("FBX has a skeleton but no animation")?;
    let last_frame = (end as f64 * scene.fps / TICKS_PER_SECOND).round();
    if last_frame < 1.0 {
        bail!("FBX has no keys after frame 0, which holds the rest");
    }
    if last_frame > MAX_SECONDS * scene.fps {
        bail!("FBX's animation runs past {MAX_SECONDS} seconds");
    }

    if curves().any(|curve| curve.interpolations.contains(&Interpolation::Cubic)) {
        warn!("FBX has cubic keys, which are read as linear; bake the animation to keep its shape");
    }

    let rests: Vec<(Vec3, Mat3)> = scene
        .bones
        .iter()
        .map(|bone| {
            let rotation = local_matrix(bone, &bone.rotation.value);
            (bone.translation.value, math::transpose(&rotation))
        })
        .collect();

    Ok((1..=last_frame as usize)
        .map(|frame| {
            let tick = frame_tick(frame, scene.fps) as f64;
            scene
                .bones
                .iter()
                .zip(&rests)
                .map(|(bone, (rest_translation, rest_inverse))| {
                    let translation = bone.translation.sample(tick);
                    let rotation = local_matrix(bone, &bone.rotation.sample(tick));
                    Pose {
                        translation: math::mul_vec(
                            rest_inverse,
                            &math::sub(&translation, rest_translation),
                        ),
                        rotation: math::mul(rest_inverse, &rotation),
                    }
                })
                .collect()
        })
        .collect())
}

/// Whether `middle` is near enough the blend of `from` and `to` at `alpha`.
fn is_near_blend(from: &Pose, middle: &Pose, to: &Pose, alpha: f64) -> bool {
    let translation = math::lerp(&from.translation, &to.translation, alpha);
    if math::length(&math::sub(&translation, &middle.translation)) > TRANSLATION_TOLERANCE {
        return false;
    }

    let from: Quat = math::quat_from_mat(&from.rotation);
    let to = math::quat_from_mat(&to.rotation);
    let blend = math::slerp(&from, &to, alpha);
    math::angle_between(&blend, &math::quat_from_mat(&middle.rotation)) <= ROTATION_TOLERANCE
}

/// The frames to keep: the first and last, and the fewest between them such
/// that every dropped frame is near the blend of the kept ones either side.
fn thin(frames: &[Vec<Pose>]) -> Vec<usize> {
    let count = frames.len();
    let mut kept = vec![0];
    let mut first = 0;

    while first + 1 < count {
        let mut last = first + 2;
        while last < count {
            let span = (last - first) as f64;
            let is_near = (first + 1..last).all(|middle| {
                let alpha = (middle - first) as f64 / span;
                (0..frames[first].len()).all(|bone| {
                    is_near_blend(
                        &frames[first][bone],
                        &frames[middle][bone],
                        &frames[last][bone],
                        alpha,
                    )
                })
            });
            if !is_near {
                break;
            }
            last += 1;
        }
        first = last - 1;
        kept.push(first);
    }

    kept
}

fn cframe(pose: &Pose) -> CFrame {
    let [x, y, z] = pose.translation.map(|value| value as f32);
    let row = |row: usize| {
        let [a, b, c] = pose.rotation[row].map(|value| value as f32);
        Vector3::new(a, b, c)
    };

    CFrame::new(
        Vector3::new(x, y, z),
        Matrix3 {
            x: row(0),
            y: row(1),
            z: row(2),
        },
    )
}

/// The pose of `bone` and the poses below it, or `None` for a bone left out.
fn pose_builder(clip: &Clip, poses: &[Pose], bone: usize) -> Option<InstanceBuilder> {
    let weight = clip.weights[bone]?;
    // A bone held only to carry the ones below it isn't animated, so it stays
    // at rest.
    let cframe = if weight > 0.0 {
        cframe(&poses[bone])
    } else {
        CFrame::identity()
    };

    Some(
        InstanceBuilder::new("Pose")
            .with_name(clip.names[bone].as_str())
            .with_property("CFrame", cframe)
            // Linear and In
            .with_property("EasingStyle", Enum::from_u32(0))
            .with_property("EasingDirection", Enum::from_u32(0))
            .with_property("Weight", weight)
            .with_children(
                clip.children[bone]
                    .iter()
                    .filter_map(|&child| pose_builder(clip, poses, child)),
            ),
    )
}

fn write_keyframe_sequence(clip: &Clip, name: &str) -> anyhow::Result<Vec<u8>> {
    let sequence = InstanceBuilder::new("KeyframeSequence")
        .with_name(name)
        .with_property("Loop", clip.is_looped)
        .with_property("Priority", Enum::from_u32(clip.priority.value()))
        .with_children(clip.keys.iter().map(|(time, poses)| {
            InstanceBuilder::new("Keyframe")
                .with_name("Keyframe")
                .with_property("Time", *time as f32)
                .with_children(
                    clip.roots
                        .iter()
                        .filter_map(|&root| pose_builder(clip, poses, root)),
                )
        }));

    let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    let sequence = dom.insert(dom.root_ref(), sequence);

    let mut bytes = Vec::new();
    rbx_binary::to_writer(&mut bytes, &dom, &[sequence])
        .context("Failed to write the KeyframeSequence")?;
    Ok(bytes)
}

#[cfg(test)]
mod tests;
