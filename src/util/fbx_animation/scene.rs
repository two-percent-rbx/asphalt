//! Reads a skeleton, its animation curves and the clip's settings out of an
//! FBX node tree.

use super::{
    Priority,
    math::{self, Mat3, Vec3},
    reader::{Node, Property},
};
use anyhow::{Context, bail};
use std::collections::BTreeMap;

pub const TICKS_PER_SECOND: f64 = 46_186_158_000.0;
/// The highest frame rate read. A clip's keys at a thousandth of a second
/// land on its frames.
const MAX_FPS: f64 = 1000.0;
/// The deepest a bone is read, a root being 1 deep. A keyframe's poses nest
/// as the bones do, and are built and written by going down them.
pub const MAX_DEPTH: usize = 256;

pub struct Scene {
    pub fps: f64,
    /// Depth first, roots and each bone's children sorted by name.
    pub bones: Vec<Bone>,
    pub is_looped: Option<bool>,
    pub priority: Option<Priority>,
    /// The bones `roblox_held` names, by index, sorted.
    pub held: Vec<usize>,
    /// `roblox_nlerp`: whether the sequence the file was exported from plays
    /// on Roblox's fast path.
    pub is_nlerp: Option<bool>,
}

pub struct Bone {
    pub name: String,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub translation: Channel,
    pub rotation: Channel,
    pub rotation_order: [usize; 3],
    /// `Rpre` and `Rpost^-1`, when `RotationActive` is on.
    pub pre_post: Option<(Mat3, Mat3)>,
}

/// One `Lcl` property: its static value, which is the rest, and on each axis
/// either a curve or the value the axis holds without one.
pub struct Channel {
    pub value: Vec3,
    pub axes: [Axis; 3],
}

pub enum Axis {
    Curve(Curve),
    Held(f64),
}

pub struct Curve {
    pub times: Vec<i64>,
    pub values: Vec<f32>,
    pub interpolations: Vec<Interpolation>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Interpolation {
    Constant,
    Linear,
    Cubic,
}

impl Bone {
    pub fn is_animated(&self) -> bool {
        self.translation
            .curves()
            .chain(self.rotation.curves())
            .next()
            .is_some()
    }
}

impl Channel {
    pub fn curves(&self) -> impl Iterator<Item = &Curve> {
        self.axes.iter().filter_map(|axis| match axis {
            Axis::Curve(curve) => Some(curve),
            Axis::Held(_) => None,
        })
    }

    pub fn sample(&self, tick: f64) -> Vec3 {
        [0, 1, 2].map(|axis| match &self.axes[axis] {
            Axis::Curve(curve) => curve.sample(tick),
            Axis::Held(value) => *value,
        })
    }
}

impl Curve {
    pub fn sample(&self, tick: f64) -> f64 {
        let last = self.times.len() - 1;
        if tick <= self.times[0] as f64 {
            return self.values[0].into();
        }
        if tick >= self.times[last] as f64 {
            return self.values[last].into();
        }

        let next = self.times.partition_point(|&time| (time as f64) <= tick);
        let index = next - 1;
        let from = f64::from(self.values[index]);
        if self.interpolations[index] == Interpolation::Constant {
            return from;
        }

        let to = f64::from(self.values[next]);
        let start = self.times[index] as f64;
        let alpha = (tick - start) / (self.times[next] as f64 - start);
        from + (to - from) * alpha
    }
}

struct Model<'a> {
    name: String,
    is_bone: bool,
    props: BTreeMap<&'a [u8], &'a [Property]>,
}

impl Model<'_> {
    fn vector(&self, name: &str, default: Vec3) -> anyhow::Result<Vec3> {
        let Some(values) = self.props.get(name.as_bytes()) else {
            return Ok(default);
        };
        let mut out = [0.0; 3];
        for (axis, value) in out.iter_mut().enumerate() {
            *value = values
                .get(axis)
                .and_then(Property::as_f64)
                .with_context(|| format!("{}'s {name} is not a vector", self.name))?;
        }
        if !out.iter().all(|value| value.is_finite()) {
            bail!("{}'s {name} is not finite", self.name);
        }
        Ok(out)
    }

    fn integer(&self, name: &str) -> Option<i64> {
        self.props.get(name.as_bytes())?.first()?.as_i64()
    }

    fn first(&self, name: &str) -> Option<&Property> {
        self.props.get(name.as_bytes())?.first()
    }
}

/// A `Properties70` node's `P` children by name, each with its values.
fn properties70(node: &Node) -> BTreeMap<&[u8], &[Property]> {
    let mut props = BTreeMap::new();
    let Some(list) = node.child("Properties70") else {
        return props;
    };
    for p in list.children_named("P") {
        if let Some(name) = p.props.first().and_then(Property::as_bytes) {
            props.insert(name, p.props.get(4..).unwrap_or_default());
        }
    }
    props
}

fn object_id(node: &Node) -> anyhow::Result<i64> {
    node.props
        .first()
        .and_then(Property::as_i64)
        .with_context(|| format!("An FBX {} has no id", node.name))
}

fn frame_rate(nodes: &[Node]) -> anyhow::Result<f64> {
    let settings = nodes
        .iter()
        .find(|node| node.name == "GlobalSettings")
        .context("FBX has no GlobalSettings")?;
    let props = properties70(settings);
    let time_mode = props
        .get(b"TimeMode".as_slice())
        .and_then(|values| values.first()?.as_i64())
        .unwrap_or(0);

    // Blender's table. Any other mode, 14 among them, is a custom rate.
    let fps = match time_mode {
        1 => 120.0,
        2 => 100.0,
        3 => 60.0,
        4 => 50.0,
        5 => 48.0,
        6 | 7 => 30.0,
        8 | 9 => 30.0 / 1.001,
        10 => 25.0,
        11 => 24.0,
        13 => 24.0 / 1.001,
        15 => 96.0,
        16 => 72.0,
        17 => 60.0 / 1.001,
        18 => 120.0 / 1.001,
        _ => props
            .get(b"CustomFrameRate".as_slice())
            .and_then(|values| values.first()?.as_f64())
            .with_context(|| {
                format!("FBX's TimeMode {time_mode} needs a CustomFrameRate, and it has none")
            })?,
    };
    if !(fps > 0.0 && fps <= MAX_FPS) {
        bail!("FBX's frame rate {fps} is not above 0 and at most {MAX_FPS}");
    }
    Ok(fps)
}

fn read_curve(node: &Node) -> anyhow::Result<Curve> {
    let times = match node.child("KeyTime").and_then(|n| n.props.first()) {
        Some(Property::I64Array(times)) => times.clone(),
        _ => bail!("An FBX AnimationCurve has no KeyTime"),
    };
    let values = match node.child("KeyValueFloat").and_then(|n| n.props.first()) {
        Some(Property::F32Array(values)) => values.clone(),
        Some(Property::F64Array(values)) => values.iter().map(|&v| v as f32).collect(),
        _ => bail!("An FBX AnimationCurve has no KeyValueFloat"),
    };
    if times.is_empty() || times.len() != values.len() {
        bail!("An FBX AnimationCurve has no keys, or not one value to each key");
    }
    if times.windows(2).any(|pair| pair[0] >= pair[1]) {
        bail!("An FBX AnimationCurve's keys are out of order");
    }
    // A float64 value past float32's range is infinite by now.
    if !values.iter().all(|value| value.is_finite()) {
        bail!("An FBX AnimationCurve has a value that is not finite");
    }

    let flags = match node.child("KeyAttrFlags").and_then(|n| n.props.first()) {
        Some(Property::I32Array(flags)) if !flags.is_empty() => flags.clone(),
        _ => vec![0x04],
    };
    let ref_counts = match node.child("KeyAttrRefCount").and_then(|n| n.props.first()) {
        Some(Property::I32Array(counts)) => counts.clone(),
        _ => Vec::new(),
    };

    // Each attribute in KeyAttrFlags covers the number of keys its
    // KeyAttrRefCount gives, in order.
    let mut interpolations = Vec::with_capacity(times.len());
    for (attr, flag) in flags.iter().enumerate() {
        let count = match ref_counts.get(attr) {
            Some(&count) => usize::try_from(count).unwrap_or(0),
            None => times.len(),
        };
        let interpolation = if flag & 0x02 != 0 {
            Interpolation::Constant
        } else if flag & 0x08 != 0 {
            Interpolation::Cubic
        } else {
            Interpolation::Linear
        };
        let remaining = times.len() - interpolations.len();
        interpolations.extend(std::iter::repeat_n(interpolation, count.min(remaining)));
    }
    let last = *interpolations.last().unwrap_or(&Interpolation::Linear);
    interpolations.resize(times.len(), last);

    Ok(Curve {
        times,
        values,
        interpolations,
    })
}

fn rotation_order(value: Option<i64>) -> anyhow::Result<[usize; 3]> {
    Ok(match value.unwrap_or(0) {
        // 6 is spherical, read as XYZ
        0 | 6 => [0, 1, 2],
        1 => [0, 2, 1],
        2 => [1, 2, 0],
        3 => [1, 0, 2],
        4 => [2, 0, 1],
        5 => [2, 1, 0],
        other => bail!("Unknown FBX RotationOrder {other}"),
    })
}

/// The bool custom property `name` holds: an int, 0 or 1, as Blender writes
/// a bool, or the string `"false"` or `"true"`. Any other value is an error.
fn read_bool(property: &Property, name: &str) -> anyhow::Result<bool> {
    match (property.as_i64(), property.as_bytes()) {
        (Some(0), _) | (_, Some(b"false")) => Ok(false),
        (Some(1), _) | (_, Some(b"true")) => Ok(true),
        _ => bail!("{name} must be a bool: 0 or 1, or \"false\" or \"true\""),
    }
}

fn read_priority(property: &Property) -> anyhow::Result<Priority> {
    if let Some(value) = property.as_i64() {
        return Priority::from_value(value)
            .with_context(|| format!("roblox_priority {value} is not an AnimationPriority"));
    }
    let name = property
        .as_bytes()
        .context("roblox_priority must be a string")?;
    let name = String::from_utf8_lossy(name);
    Priority::from_name(&name)
        .with_context(|| format!("roblox_priority {name:?} is not an AnimationPriority"))
}

/// The bones named in `roblox_held`, a comma-separated list.
fn read_held(property: &Property, bones: &[Bone]) -> anyhow::Result<Vec<usize>> {
    let names = property
        .as_bytes()
        .context("roblox_held must be a string")?;
    let names = String::from_utf8_lossy(names);
    let mut held = Vec::new();
    for name in names
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let index = bones
            .iter()
            .position(|bone| bone.name == name)
            .with_context(|| format!("roblox_held names {name:?}, which is not in the skeleton"))?;
        held.push(index);
    }
    held.sort_unstable();
    held.dedup();
    Ok(held)
}

pub fn read(nodes: &[Node]) -> anyhow::Result<Scene> {
    let fps = frame_rate(nodes)?;

    let objects = nodes
        .iter()
        .find(|node| node.name == "Objects")
        .context("FBX has no Objects")?;

    let mut models = BTreeMap::new();
    // Each curve node's `d|X`, `d|Y` and `d|Z`: what an axis without a curve
    // holds.
    let mut curve_nodes = BTreeMap::new();
    let mut curves = BTreeMap::new();
    for node in &objects.children {
        match node.name.as_str() {
            "Model" => {
                let id = object_id(node)?;
                let name = node
                    .props
                    .get(1)
                    .and_then(Property::as_bytes)
                    .context("An FBX Model has no name")?;
                let name = name.split(|&byte| byte == 0).next().unwrap_or_default();
                let is_bone = node
                    .props
                    .get(2)
                    .and_then(Property::as_bytes)
                    .is_some_and(|ty| ty == b"LimbNode");
                models.insert(
                    id,
                    Model {
                        name: String::from_utf8_lossy(name).into_owned(),
                        is_bone,
                        props: properties70(node),
                    },
                );
            }
            "AnimationCurveNode" => {
                let props = properties70(node);
                let defaults = [b"d|X", b"d|Y", b"d|Z"]
                    .map(|name| props.get(name.as_slice())?.first()?.as_f64());
                if !defaults.iter().flatten().all(|value| value.is_finite()) {
                    bail!("An FBX AnimationCurveNode has a value that is not finite");
                }
                curve_nodes.insert(object_id(node)?, defaults);
            }
            "AnimationCurve" => {
                curves.insert(object_id(node)?, node);
            }
            _ => {}
        }
    }

    let mut model_parents = BTreeMap::new();
    // (model, property) to curve node
    let mut channel_nodes = BTreeMap::new();
    // (curve node, axis) to curve
    let mut axis_curves = BTreeMap::new();

    let connections = nodes.iter().find(|node| node.name == "Connections");
    for connection in connections.iter().flat_map(|node| node.children_named("C")) {
        let kind = connection.props.first().and_then(Property::as_bytes);
        let child = connection.props.get(1).and_then(Property::as_i64);
        let parent = connection.props.get(2).and_then(Property::as_i64);
        let property = connection.props.get(3).and_then(Property::as_bytes);
        let (Some(kind), Some(child), Some(parent)) = (kind, child, parent) else {
            continue;
        };

        match (kind, property) {
            (b"OO", _)
                if models.contains_key(&child) && (parent == 0 || models.contains_key(&parent)) =>
            {
                model_parents.insert(child, parent);
            }
            (b"OP", Some(property)) if curve_nodes.contains_key(&child) => {
                let channel = match property {
                    b"Lcl Translation" => 0,
                    b"Lcl Rotation" => 1,
                    _ => continue,
                };
                if channel_nodes.insert((parent, channel), child).is_some() {
                    let name = models.get(&parent).map_or("?", |model| &model.name);
                    bail!(
                        "{name} has more than one animation on a property; export a single action"
                    );
                }
            }
            (b"OP", Some(property)) if curves.contains_key(&child) => {
                let axis = match property {
                    b"d|X" => 0,
                    b"d|Y" => 1,
                    b"d|Z" => 2,
                    _ => continue,
                };
                axis_curves.insert((parent, axis), child);
            }
            _ => {}
        }
    }

    let bone_parent = |id: i64| {
        model_parents
            .get(&id)
            .copied()
            .filter(|parent| models.get(parent).is_some_and(|model| model.is_bone))
    };

    let mut bone_children: BTreeMap<Option<i64>, Vec<i64>> = BTreeMap::new();
    for (&id, model) in &models {
        if model.is_bone {
            bone_children.entry(bone_parent(id)).or_default().push(id);
        }
    }

    for children in bone_children.values_mut() {
        children.sort_by(|a, b| models[a].name.as_bytes().cmp(models[b].name.as_bytes()));
    }

    let roots = bone_children.get(&None).cloned().unwrap_or_default();
    if roots.is_empty() {
        bail!("FBX has no skeleton (no LimbNode models)");
    }

    let read_channel = |id: i64, channel: usize, default: Vec3| -> anyhow::Result<Channel> {
        let model = &models[&id];
        let name = if channel == 0 {
            "Lcl Translation"
        } else {
            "Lcl Rotation"
        };
        let value = model.vector(name, default)?;
        let mut axes = value.map(Axis::Held);
        if let Some(curve_node) = channel_nodes.get(&(id, channel)) {
            for (axis, slot) in axes.iter_mut().enumerate() {
                match axis_curves.get(&(*curve_node, axis)) {
                    Some(curve) => {
                        *slot =
                            Axis::Curve(read_curve(curves[curve]).with_context(|| {
                                format!("Failed to read {}'s {name}", model.name)
                            })?);
                    }
                    None => {
                        if let Some(held) = curve_nodes[curve_node][axis] {
                            *slot = Axis::Held(held);
                        }
                    }
                }
            }
        }
        Ok(Channel { value, axes })
    };

    let mut bones: Vec<Bone> = Vec::new();
    let mut to_visit: Vec<(i64, Option<usize>, usize)> =
        roots.iter().rev().map(|&id| (id, None, 1)).collect();
    while let Some((id, parent, depth)) = to_visit.pop() {
        let model = &models[&id];
        if depth > MAX_DEPTH {
            bail!(
                "FBX's skeleton is more than {MAX_DEPTH} bones deep at {}",
                model.name
            );
        }
        let index = bones.len();
        if let Some(parent) = parent {
            bones[parent].children.push(index);
        }

        // RotationOrder, PreRotation and PostRotation only apply when
        // RotationActive is on.
        let is_rotation_active = model.integer("RotationActive").unwrap_or(0) != 0;
        let (rotation_order, pre_post) = if is_rotation_active {
            let pre = model.vector("PreRotation", [0.0; 3])?;
            let post = model.vector("PostRotation", [0.0; 3])?;
            (
                rotation_order(model.integer("RotationOrder"))
                    .with_context(|| format!("Failed to read {}'s RotationOrder", model.name))?,
                Some((
                    math::euler([0, 1, 2], &pre),
                    math::transpose(&math::euler([0, 1, 2], &post)),
                )),
            )
        } else {
            ([0, 1, 2], None)
        };

        bones.push(Bone {
            name: model.name.clone(),
            parent,
            children: Vec::new(),
            translation: read_channel(id, 0, [0.0; 3])?,
            rotation: read_channel(id, 1, [0.0; 3])?,
            rotation_order,
            pre_post,
        });

        if let Some(children) = bone_children.get(&Some(id)) {
            to_visit.extend(
                children
                    .iter()
                    .rev()
                    .map(|&child| (child, Some(index), depth + 1)),
            );
        }
    }

    // Clip settings live on a root bone or the model above it (Blender's
    // armature object), as custom properties.
    let mut holders = roots.clone();
    holders.extend(roots.iter().filter_map(|id| model_parents.get(id)));
    let mut is_looped = None;
    let mut priority = None;
    let mut held = None;
    let mut is_nlerp = None;
    for model in holders.iter().filter_map(|id| models.get(id)) {
        if is_looped.is_none()
            && let Some(property) = model.first("roblox_looped")
        {
            is_looped = Some(read_bool(property, "roblox_looped")?);
        }
        if is_nlerp.is_none()
            && let Some(property) = model.first("roblox_nlerp")
        {
            is_nlerp = Some(read_bool(property, "roblox_nlerp")?);
        }
        if priority.is_none()
            && let Some(property) = model.first("roblox_priority")
        {
            priority = Some(read_priority(property)?);
        }
        if held.is_none()
            && let Some(property) = model.first("roblox_held")
        {
            held = Some(read_held(property, &bones)?);
        }
    }

    Ok(Scene {
        fps,
        bones,
        is_looped,
        priority,
        held: held.unwrap_or_default(),
        is_nlerp,
    })
}
