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
//! Each animated bone's keys are fitted on their own to its pose at every
//! frame (see `fit`), and a keyframe is written at each frame some bone has a
//! key on, `Time` the nearest float32 to its time from frame 1. A bone is
//! posed only in its own keyframes. A bone with no animation curves isn't
//! animated, and neither is one whose curves leave it at its rest at every
//! frame, within `AT_REST` in `fit`: a bake gives such curves to a bone under
//! one that moves. Where an animated bone below a bone needs it in the chain,
//! the bone is an identity pose of weight 0, which Roblox skips, so that a
//! lower-priority animation shows through.
//!
//! The clip's settings are read from custom properties on a root bone or the
//! node above it (Blender's armature object):
//!
//! - `roblox_looped`: a bool, false when missing
//! - `roblox_priority`: an `AnimationPriority` name such as `"Action2"`, or its
//!   value, `Action` when missing
//! - `roblox_held`: bone names, comma-separated, none when missing. Each is an
//!   identity pose of weight 1 in every keyframe, whatever its curves, so it
//!   holds at rest over lower-priority animations.
//! - `roblox_nlerp`: a bool, which a file exported from a KeyframeSequence
//!   has: whether that sequence plays on Roblox's fast path, which blends two
//!   keys by nlerp. The clip is keyed for that path when true and for the
//!   normal path when false. A file without it, which has only its frames, is
//!   keyed for whichever path needs fewer poses.

use anyhow::{Context, bail};
use log::warn;
use rbx_dom_weak::{
    InstanceBuilder, WeakDom,
    types::{CFrame, Enum, Matrix3, Vector3},
};

mod fit;
mod math;
mod reader;
mod scene;

use fit::{Blend, Easing, Easings, Samples};
use math::{Mat3, Vec3};
use scene::{Interpolation, Scene, TICKS_PER_SECOND};
use std::collections::{BTreeMap, BTreeSet};

/// The longest clip converted, an hour.
const MAX_SECONDS: f64 = 3600.0;

/// The most poses a clip is fitted to: its frames times its bones that are
/// animated or held. A pose takes about 200 bytes to fit and, if it's keyed,
/// about 1.5 KB to write, so a clip takes 2 GB at most.
const MAX_POSES: usize = 1_250_000;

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
    children: Vec<Vec<usize>>,
    roots: Vec<usize>,
    /// The keyframes' times in seconds.
    times: Vec<f64>,
    /// Each bone's keys in order: the keyframe, the pose and its easing. A
    /// bone in `roblox_held` is the identity in every keyframe.
    keys: Vec<Vec<(usize, Pose, Easing)>>,
    /// The blend of the path the keys are for, which they are written for.
    blend: Blend,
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
    let sampler = Sampler::new(scene)?;
    let count = sampler.count;
    let bone_count = scene.bones.len();

    // A held bone's curves are ignored: they're float noise under a moving
    // parent.
    let animated: Vec<usize> = (0..bone_count)
        .filter(|bone| scene.bones[*bone].is_animated() && !scene.held.contains(bone))
        .collect();
    let poses = count.saturating_mul(animated.len() + scene.held.len());
    if poses > MAX_POSES {
        bail!(
            "FBX's animation is {count} frames of {} bones, {poses} poses, and at most {MAX_POSES} \
             are converted; shorten it or lower its frame rate",
            animated.len() + scene.held.len()
        );
    }
    // So are the curves of a bone they leave at its rest, which is then
    // keyed only if `roblox_held` names it.
    let (fitted_bones, samples): (Vec<usize>, Vec<Samples>) = animated
        .into_iter()
        .map(|bone| {
            let poses = (0..count).map(|sample| sampler.pose(bone, sample));
            (bone, Samples::new(poses))
        })
        .filter(|(_, samples)| !samples.is_at_rest())
        .unzip();
    if fitted_bones.is_empty() && scene.held.is_empty() {
        bail!(
            "FBX's animation leaves every bone at its rest; name the bones to key there in \
             roblox_held"
        );
    }
    for (&bone, samples) in fitted_bones.iter().zip(&samples) {
        if !samples.is_finite() {
            bail!(
                "FBX moves {} farther than a float32 holds",
                scene.bones[bone].name
            );
        }
    }
    let named = scene.is_nlerp.map(|is_nlerp| {
        if is_nlerp {
            Blend::Nlerp
        } else {
            Blend::RotationVector
        }
    });
    let fitted = fit::fit(&samples, count, named);

    // A held bone is keyed in every keyframe.
    let keyframe_samples: BTreeSet<usize> = [0, count - 1]
        .into_iter()
        .chain(fitted.joints.iter().flatten().map(|key| key.0))
        .collect();
    let held_keys: Vec<Vec<fit::Key>> = scene
        .held
        .iter()
        .map(|_| {
            keyframe_samples
                .iter()
                .map(|&sample| (sample, Easings::ALL))
                .collect()
        })
        .collect();
    let easings = fit::pick_easings(&fitted, &held_keys, &samples);

    let index_of: BTreeMap<usize, usize> = keyframe_samples
        .iter()
        .enumerate()
        .map(|(index, &sample)| (sample, index))
        .collect();
    let mut keys = vec![Vec::new(); bone_count];
    let rest = Pose {
        translation: [0.0; 3],
        rotation: math::IDENTITY,
    };
    for (&bone, bone_keys) in fitted_bones.iter().chain(&scene.held).zip(&easings) {
        keys[bone] = bone_keys
            .iter()
            .map(|&(sample, easing)| {
                let pose = if scene.held.contains(&bone) {
                    rest
                } else {
                    sampler.pose(bone, sample)
                };
                (index_of[&sample], pose, easing)
            })
            .collect();
    }

    Ok(Clip {
        is_looped: scene.is_looped.unwrap_or(false),
        priority: scene.priority.unwrap_or(Priority::Action),
        names: scene.bones.iter().map(|bone| bone.name.clone()).collect(),
        children: scene
            .bones
            .iter()
            .map(|bone| bone.children.clone())
            .collect(),
        roots: (0..bone_count)
            .filter(|&index| scene.bones[index].parent.is_none())
            .collect(),
        times: keyframe_samples
            .iter()
            .map(|&sample| key_time(sample, scene.fps))
            .collect(),
        keys,
        blend: if fitted.is_fast_path {
            Blend::Nlerp
        } else {
            Blend::RotationVector
        },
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

/// The time in seconds of sample `index`, frame 1 being sample 0.
fn key_time(index: usize, fps: f64) -> f64 {
    index as f64 / fps
}

/// A scene's bones posed against their rests at the clip's samples: its
/// frames from frame 1, frame 0 being the rest.
struct Sampler<'a> {
    scene: &'a Scene,
    /// Each bone's rest translation, and its rest rotation inverted.
    rests: Vec<(Vec3, Mat3)>,
    /// How many samples the clip has, up to its last key.
    count: usize,
}

impl<'a> Sampler<'a> {
    fn new(scene: &'a Scene) -> anyhow::Result<Self> {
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
            warn!(
                "FBX has cubic keys, which are read as linear; bake the animation to keep its shape"
            );
        }

        Ok(Self {
            scene,
            rests: scene
                .bones
                .iter()
                .map(|bone| {
                    let rotation = local_matrix(bone, &bone.rotation.value);
                    (bone.translation.value, math::transpose(&rotation))
                })
                .collect(),
            count: last_frame as usize,
        })
    }

    /// A bone's pose at a sample.
    fn pose(&self, bone: usize, sample: usize) -> Pose {
        let tick = frame_tick(sample + 1, self.scene.fps) as f64;
        let (rest_translation, rest_inverse) = &self.rests[bone];
        let bone = &self.scene.bones[bone];
        let translation = bone.translation.sample(tick);
        let rotation = local_matrix(bone, &bone.rotation.sample(tick));
        Pose {
            translation: math::mul_vec(rest_inverse, &math::sub(&translation, rest_translation)),
            rotation: math::mul(rest_inverse, &rotation),
        }
    }
}

fn cframe(pose: &Pose, blend: Blend) -> CFrame {
    let [x, y, z] = pose.translation.map(|value| value as f32);
    let rotation = fit::written(&pose.rotation, blend);
    let row = |row: usize| {
        let [a, b, c] = rotation[row].map(|value| value as f32);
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

/// The pose of `bone` and the poses below it in keyframe `keyframe`, or
/// `None` when none of them is keyed in it.
fn pose_builder(clip: &Clip, keyframe: usize, bone: usize) -> Option<InstanceBuilder> {
    let children: Vec<InstanceBuilder> = clip.children[bone]
        .iter()
        .filter_map(|&child| pose_builder(clip, keyframe, child))
        .collect();
    let keys = &clip.keys[bone];
    let key = keys
        .binary_search_by_key(&keyframe, |key| key.0)
        .ok()
        .map(|index| &keys[index]);
    let (cframe, weight, easing) = match key {
        Some((_, pose, easing)) => (cframe(pose, clip.blend), 1.0f32, *easing),
        // A pose that only carries the ones below it is skipped by its
        // weight of 0.
        None if !children.is_empty() => (CFrame::identity(), 0.0, Easing::Linear),
        None => return None,
    };
    let (style, direction) = easing.style_and_direction();

    Some(
        InstanceBuilder::new("Pose")
            .with_name(clip.names[bone].as_str())
            .with_property("CFrame", cframe)
            .with_property("EasingStyle", Enum::from_u32(style))
            .with_property("EasingDirection", Enum::from_u32(direction))
            .with_property("Weight", weight)
            .with_children(children),
    )
}

fn write_keyframe_sequence(clip: &Clip, name: &str) -> anyhow::Result<Vec<u8>> {
    let sequence = InstanceBuilder::new("KeyframeSequence")
        .with_name(name)
        .with_property("Loop", clip.is_looped)
        .with_property("Priority", Enum::from_u32(clip.priority.value()))
        .with_children(clip.times.iter().enumerate().map(|(keyframe, time)| {
            InstanceBuilder::new("Keyframe")
                .with_name("Keyframe")
                .with_property("Time", *time as f32)
                .with_children(
                    clip.roots
                        .iter()
                        .filter_map(|&root| pose_builder(clip, keyframe, root)),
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
