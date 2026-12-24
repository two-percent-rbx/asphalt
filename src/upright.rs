//! Rewrites an FBX model before it's uploaded, so that the meshes Roblox makes
//! of it are the ones rbx-fbx makes.
//!
//! Roblox doesn't give a mesh its part's axes, as rbx-fbx does. It keeps the
//! geometry as the file has it, given half a turn about its Y, and puts the node's
//! rotation in the part's CFrame, which Asphalt doesn't use. So each geometry
//! is turned ahead of that. Placed by its node, the uploaded model is a jumble,
//! which doesn't matter: only its MeshIds and InitialSizes are used.
//!
//! That was measured on Blender's default export only, whose meshes are all
//! turned -90 degrees about X in the file's world. A mesh turned or scaled
//! another way is made one of those, its node set to that turn and the rest
//! baked into its geometry, and what can't be is an error.
//!
//! Roblox makes something else of an FBX with skins, whose rewrite is
//! `skinned`'s.

use crate::fbx::{Document, Node, Property};
use anyhow::{Context, bail, ensure};
use std::collections::{BTreeMap, HashMap, HashSet};

mod check;
mod skinned;

pub use check::{check_mesh, check_uploaded_mesh};
pub use skinned::{Bone, skeleton};

type Vec3 = [f64; 3];
/// By rows, for column vectors.
type Mat3 = [[f64; 3]; 3];

const IDENTITY: Mat3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
/// How Blender's default export turns a mesh in the file's world.
const MEASURED_NODE: Mat3 = [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, -1.0, 0.0]];
/// What Roblox does to a geometry under such a node, its own inverse.
const ROBLOX_TURN: Mat3 = [[-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, -1.0]];
/// What rbx-fbx does to a geometry, its node's rotation aside.
const RBX_FBX_TURN: Mat3 = [[-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]];
/// `ROBLOX_TURN * RBX_FBX_TURN`: `(x, y, z)` becomes `(x, z, -y)`.
const TURN: Mat3 = [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, -1.0, 0.0]];
/// How far apart the entries of two matrices may be and still be one, for
/// matrices of about unit scale. Blender's are from float32s.
const TOLERANCE: f64 = 1e-5;

/// The global axes of Blender's default export.
const MEASURED_AXES: [(&str, f64); 6] = [
    ("UpAxis", 1.0),
    ("UpAxisSign", 1.0),
    ("FrontAxis", 2.0),
    ("FrontAxisSign", 1.0),
    ("CoordAxis", 0.0),
    ("CoordAxisSign", 1.0),
];
/// Properties that change where a node is and that Blender doesn't write, with
/// the value that changes nothing.
const UNMEASURED: [(&str, f64); 9] = [
    ("RotationActive", 0.0),
    ("RotationOffset", 0.0),
    ("RotationPivot", 0.0),
    ("ScalingOffset", 0.0),
    ("ScalingPivot", 0.0),
    ("GeometricTranslation", 0.0),
    ("GeometricRotation", 0.0),
    ("GeometricScaling", 1.0),
    ("InheritType", 1.0),
];

/// Kept in the lockfile for each model uploaded. Raise it when a change to the
/// rewrite means that models already uploaded have to be again.
/// 1 turned the meshes half a turn about X from their parts.
const VERSION: u32 = 2;
/// The same for a model with skins, on its own so that neither uploads the
/// other's again. 2 rewrote them as those without.
const SKINNED_VERSION: u32 = 3;

/// The version of the rewrite of the FBX `data`.
pub fn version(data: &[u8]) -> u32 {
    if has_skins(data) {
        SKINNED_VERSION
    } else {
        VERSION
    }
}

/// Whether a mesh of the FBX `data` has a skin.
pub fn has_skins(data: &[u8]) -> bool {
    Document::read(data).is_ok_and(|document| skinned::is_skinned(&document))
}

/// The FBX to upload for `data`, whose meshes named in `parts` are those Roblox
/// has to make as rbx-fbx does. The same input always gives the same bytes.
pub fn rewrite(data: &[u8], parts: &HashSet<&str>) -> anyhow::Result<Vec<u8>> {
    let mut document = Document::read(data)?;
    check_axes(&document)?;
    if skinned::is_skinned(&document) {
        skinned::rewrite(&mut document, parts)?;
        return document.write();
    }
    let plan = plan(&document, parts)?;

    let objects = document
        .node_mut("Objects")
        .context("The FBX has no Objects")?;
    for node in &mut objects.children {
        let Some(id) = object_id(node) else { continue };
        if *node.name == *b"Geometry" {
            // One that's no part's, such as a shape key, is turned as the rest.
            let bake = plan.bakes.get(&id).map_or(&TURN, |(bake, _)| bake);
            turn_geometry(node, bake)?;
        } else if let Some(local) = plan.locals.get(&id) {
            set_vector(node, "Lcl Rotation", local.rotation)?;
            set_vector(node, "Lcl Scaling", local.scaling)?;
        }
    }
    document.write()
}

struct Local {
    rotation: Vec3,
    scaling: Vec3,
}

/// What each part's geometry is multiplied by, by the geometry's id, and the
/// part's name
type Bakes = BTreeMap<i64, (Mat3, String)>;

#[derive(Default)]
struct Plan {
    bakes: Bakes,
    /// The new transform of each node that isn't as Blender's default export
    /// has it, by id
    locals: BTreeMap<i64, Local>,
}

struct Model {
    id: i64,
    name: String,
    is_mesh: bool,
    is_bone: bool,
    parent: Option<usize>,
    geometry: Option<i64>,
    /// Whether an animation turns or scales it. Blender keys both on whatever it
    /// animates, even one that only moves.
    is_animated: bool,
    /// Whether an animation moves, turns or scales it
    is_moved: bool,
    /// Its rotation and scale in its parent's space
    local: Mat3,
    /// Where it is in its parent's space
    translation: Vec3,
}

/// A rotation and scale, and then a move.
#[derive(Clone, Copy)]
pub struct Affine {
    pub linear: Mat3,
    pub translation: Vec3,
}

fn plan(document: &Document, parts: &HashSet<&str>) -> anyhow::Result<Plan> {
    let models = read_models(document)?;
    let binds = read_binds(document)?;
    let mut plan = Plan::default();
    // Each model's rotation and scale in the file's world, as the file has it
    // and as the rewritten one will.
    let mut world = vec![IDENTITY; models.len()];
    let mut placed = vec![IDENTITY; models.len()];
    // Whether an animation turns or scales each, or what it hangs from.
    let mut animated = vec![false; models.len()];

    for index in parents_first(&models)? {
        let model = &models[index];
        let name = &model.name;
        let (above, placed_above) = model.parent.map_or((IDENTITY, IDENTITY), |parent| {
            (world[parent], placed[parent])
        });
        world[index] = mul(&above, &model.local);
        placed[index] = mul(&placed_above, &model.local);
        animated[index] = model.is_animated || model.parent.is_some_and(|parent| animated[parent]);

        if let Some(bind) = binds.get(&model.id) {
            let bind = &bind.linear;
            let size = bind.iter().flatten().fold(1e-9, |a: f64, b| a.max(b.abs()));
            ensure!(
                is_near(&scale(bind, 1.0 / size), &scale(&world[index], 1.0 / size)),
                "{name} is posed away from its BindPose, so its mesh can't be uploaded the right way up; export the FBX at rest"
            );
        }
        if !model.is_mesh || !parts.contains(name.as_str()) {
            continue;
        }
        let Some(geometry) = model.geometry else {
            continue;
        };

        let size = mesh_scale(name, &world[index], animated[index])?;

        if !is_near(&scale(&placed[index], 1.0 / size), &MEASURED_NODE) {
            ensure!(
                binds.is_empty(),
                "The mesh {name} is turned or scaled in an FBX with a BindPose, so it can't be uploaded the right way up; apply its rotation and scale in Blender"
            );
            placed[index] = scale(&MEASURED_NODE, size);
            let local = decompose(&mul(&inverse(&placed_above), &placed[index])).with_context(
                || {
                    format!(
                        "What the mesh {name} hangs from is scaled unevenly, so it can't be uploaded the right way up; apply its scale in Blender"
                    )
                },
            )?;
            plan.locals.insert(model.id, local);
        }

        add_bake(&mut plan.bakes, geometry, name, &world[index], size)?;
    }
    Ok(plan)
}

/// The scale of a part's mesh whose rotation and scale in the file's world are
/// `world`, if it's one that can be put in its geometry.
fn mesh_scale(name: &str, world: &Mat3, is_animated: bool) -> anyhow::Result<f64> {
    // What Roblox makes of an animated mesh wasn't measured.
    ensure!(
        !is_animated,
        "The mesh {name}, or what it hangs from, has animation, so it can't be uploaded the right way up; export the FBX without animation, or add it to fbx_animations if it's a clip"
    );
    let determinant = determinant(world);
    ensure!(
        determinant > 0.0,
        "The mesh {name} is mirrored by its scale, so it can't be uploaded the right way up; apply its scale in Blender"
    );
    Ok(determinant.cbrt())
}

/// Adds what the geometry of the part `name` is multiplied by, whose rotation
/// and scale in the file's world are `world`.
fn add_bake(
    bakes: &mut Bakes,
    geometry: i64,
    name: &str,
    world: &Mat3,
    size: f64,
) -> anyhow::Result<()> {
    let rotation = rotation_of(world);
    let bake = scale(
        &mul(
            &mul(&ROBLOX_TURN, &RBX_FBX_TURN),
            &mul(&transpose(&rotation), world),
        ),
        1.0 / size,
    );
    // The usual case, kept free of rounding.
    let bake = if is_near(&bake, &TURN) { TURN } else { bake };
    if let Some((other, other_name)) = bakes.get(&geometry) {
        ensure!(
            is_near(other, &bake),
            "The meshes {other_name} and {name} share their geometry but not their proportions, so they can't be uploaded the right way up; apply their scale in Blender"
        );
    } else {
        bakes.insert(geometry, (bake, name.to_string()));
    }
    Ok(())
}

fn check_axes(document: &Document) -> anyhow::Result<()> {
    let Some(settings) = document.node("GlobalSettings") else {
        return Ok(());
    };
    for (name, measured) in MEASURED_AXES {
        let value = property(settings, name).and_then(|values| values.first()?.as_f64());
        ensure!(
            value.is_none_or(|value| value == measured),
            "The FBX's axes aren't those of Blender's default export, so its meshes can't be uploaded the right way up; export it with -Z forward and Y up"
        );
    }
    Ok(())
}

fn object_id(node: &Node) -> Option<i64> {
    node.props.first()?.as_i64()
}

/// The values of a node's `Properties70` entry.
fn property<'n, 'a>(node: &'n Node<'a>, name: &str) -> Option<&'n [Property<'a>]> {
    // The last of two, as rbx-fbx has it.
    node.child("Properties70")?
        .children_named("P")
        .filter(|entry| is_named(entry, name))
        .last()?
        .props
        .get(4..)
}

fn is_named(entry: &Node, name: &str) -> bool {
    entry.props.first().and_then(Property::as_bytes) == Some(name.as_bytes())
}

fn vector(node: &Node, name: &str, default: f64) -> anyhow::Result<Vec3> {
    let Some(values) = property(node, name) else {
        return Ok([default; 3]);
    };
    let mut out = [0.0; 3];
    for (axis, value) in out.iter_mut().enumerate() {
        *value = values
            .get(axis)
            .and_then(Property::as_f64)
            .with_context(|| format!("The FBX has a {name} that's no vector"))?;
    }
    Ok(out)
}

fn set_vector(node: &mut Node, name: &'static str, value: Vec3) -> anyhow::Result<()> {
    let list = node
        .child_mut("Properties70")
        .context("An FBX Model has no Properties70")?;
    list.children.retain(|entry| !is_named(entry, name));
    let mut props = vec![
        Property::string(name),
        Property::string(name),
        Property::string(""),
        Property::string("A"),
    ];
    props.extend(value.map(Property::f64));
    list.children.push(Node::new("P", props));
    Ok(())
}

fn read_models(document: &Document) -> anyhow::Result<Vec<Model>> {
    let objects = document.node("Objects").context("The FBX has no Objects")?;
    let mut models = Vec::new();
    let mut index_of = HashMap::new();
    let mut geometries = HashSet::new();
    for node in &objects.children {
        let Some(id) = object_id(node) else { continue };
        if *node.name == *b"Geometry" {
            geometries.insert(id);
        }
        if *node.name != *b"Model" {
            continue;
        }
        let text = |index: usize| node.props.get(index).and_then(Property::as_bytes);
        let name = text(1).context("An FBX Model has no name")?;
        let name = name.split(|&byte| byte == 0).next().unwrap_or_default();
        let name = String::from_utf8_lossy(name).into_owned();
        for (property_name, unset) in UNMEASURED {
            let values = property(node, property_name).unwrap_or_default();
            if values.iter().any(|value| value.as_f64() != Some(unset)) {
                bail!(
                    "{name} has a {property_name}, which Blender's default export doesn't, so its mesh can't be uploaded the right way up"
                );
            }
        }
        let rotation = euler(&vector(node, "Lcl Rotation", 0.0)?);
        let scaling = vector(node, "Lcl Scaling", 1.0)?;
        index_of.insert(id, models.len());
        models.push(Model {
            id,
            name,
            is_mesh: text(2) == Some(b"Mesh"),
            is_bone: matches!(text(2), Some(b"LimbNode" | b"Limb" | b"Root")),
            parent: None,
            geometry: None,
            is_animated: false,
            is_moved: false,
            translation: vector(node, "Lcl Translation", 0.0)?,
            local: rotation.map(|row| [0, 1, 2].map(|col| row[col] * scaling[col])),
        });
    }

    let connections = document.node("Connections");
    for connection in connections.iter().flat_map(|node| node.children_named("C")) {
        let id = |index: usize| connection.props.get(index).and_then(Property::as_i64);
        let text = |index: usize| connection.props.get(index).and_then(Property::as_bytes);
        let (Some(kind), Some(child), Some(parent)) = (text(0), id(1), id(2)) else {
            continue;
        };
        let Some(&parent) = index_of.get(&parent) else {
            continue;
        };
        if kind == b"OP" {
            // Only an animation's curves are connected to these.
            let model = &mut models[parent];
            model.is_animated |= matches!(text(3), Some(b"Lcl Rotation" | b"Lcl Scaling"));
            model.is_moved |= model.is_animated || text(3) == Some(b"Lcl Translation");
        }
        if kind != b"OO" {
            continue;
        }
        if let Some(&child) = index_of.get(&child) {
            models[child].parent = Some(parent);
        } else if geometries.contains(&child) {
            models[parent].geometry.get_or_insert(child);
        }
    }
    Ok(models)
}

/// The transform of each model in a BindPose, by id.
fn read_binds(document: &Document) -> anyhow::Result<HashMap<i64, Affine>> {
    let objects = document.node("Objects").context("The FBX has no Objects")?;
    let mut binds = HashMap::new();
    for pose in objects.children_named("Pose") {
        if pose.props.get(2).and_then(Property::as_bytes) != Some(b"BindPose") {
            continue;
        }
        for node in pose.children_named("PoseNode") {
            let (Some(id), Some(matrix)) = (pose_node_id(node), matrix(node, "Matrix")?) else {
                bail!("The FBX has a BindPose that can't be read");
            };
            // The first of two, as rbx-fbx has it.
            binds.entry(id).or_insert(matrix);
        }
    }
    Ok(binds)
}

/// The id of the model a `PoseNode` is of.
fn pose_node_id(node: &Node) -> Option<i64> {
    node.child("Node")?.props.first()?.as_i64()
}

/// The matrix in a node's child, which holds it by columns.
fn matrix(node: &Node, name: &str) -> anyhow::Result<Option<Affine>> {
    let array = node.child(name).and_then(|child| child.props.first());
    let Some(values) = array.map(Property::numbers).transpose()?.flatten() else {
        return Ok(None);
    };
    ensure!(values.len() == 16, "The FBX has a {name} that isn't 4 by 4");
    Ok(Some(Affine {
        linear: [0, 1, 2].map(|row| [0, 1, 2].map(|col| values[col * 4 + row])),
        translation: [0, 1, 2].map(|row| values[12 + row]),
    }))
}

/// The models' indices, each after its parent's.
fn parents_first(models: &[Model]) -> anyhow::Result<Vec<usize>> {
    let mut depths = Vec::with_capacity(models.len());
    for model in models {
        let mut depth = 0;
        let mut above = model.parent;
        while let Some(parent) = above {
            depth += 1;
            ensure!(
                depth <= models.len(),
                "The FBX's objects hang from each other"
            );
            above = models[parent].parent;
        }
        depths.push(depth);
    }
    let mut order: Vec<usize> = (0..models.len()).collect();
    order.sort_by_key(|&index| depths[index]);
    Ok(order)
}

fn turn_geometry(geometry: &mut Node, bake: &Mat3) -> anyhow::Result<()> {
    if let Some(vertices) = geometry.child_mut("Vertices") {
        turn_vectors(vertices, |vector| mul_vec(bake, vector))?;
    }
    // A blend shape's are beside its Vertices, a mesh's in a layer.
    if let Some(normals) = geometry.child_mut("Normals") {
        turn_vectors(normals, |vector| mul_vec(bake, vector))?;
    }
    let normal_bake = transpose(&inverse(bake));
    for layer in &mut geometry.children {
        let (values, bake) = match &*layer.name {
            b"LayerElementNormal" => ("Normals", &normal_bake),
            b"LayerElementTangent" => ("Tangents", bake),
            b"LayerElementBinormal" => ("Binormals", bake),
            _ => continue,
        };
        if let Some(values) = layer.child_mut(values) {
            turn_vectors(values, |vector| {
                let turned = mul_vec(bake, vector);
                if *bake == TURN {
                    return turned;
                }
                let length = dot(&turned, &turned).sqrt();
                if length > 0.0 {
                    turned.map(|value| value / length)
                } else {
                    turned
                }
            })?;
        }
    }
    Ok(())
}

fn turn_vectors(node: &mut Node, turn: impl Fn(&Vec3) -> Vec3) -> anyhow::Result<()> {
    let name = String::from_utf8_lossy(&node.name).into_owned();
    let array = node.props.first_mut();
    let array = array.with_context(|| format!("The FBX has {name} without values"))?;
    let values = array
        .numbers()?
        .with_context(|| format!("The FBX has {name} that aren't numbers"))?;
    let (vectors, rest) = values.as_chunks::<3>();
    ensure!(rest.is_empty(), "The FBX has {name} that aren't vectors");
    let turned: Vec<f64> = vectors.iter().flat_map(turn).collect();
    array.set_numbers(&turned)
}

fn dot(a: &Vec3, b: &Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: &Vec3, b: &Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn mul_vec(m: &Mat3, v: &Vec3) -> Vec3 {
    m.map(|row| dot(&row, v))
}

fn transpose(m: &Mat3) -> Mat3 {
    [0, 1, 2].map(|row| [0, 1, 2].map(|col| m[col][row]))
}

fn mul(a: &Mat3, b: &Mat3) -> Mat3 {
    let columns = transpose(b);
    a.map(|row| columns.map(|column| dot(&row, &column)))
}

fn scale(m: &Mat3, by: f64) -> Mat3 {
    m.map(|row| row.map(|value| value * by))
}

fn determinant(m: &Mat3) -> f64 {
    dot(&m[0], &cross(&m[1], &m[2]))
}

fn inverse(m: &Mat3) -> Mat3 {
    let cofactors = [
        cross(&m[1], &m[2]),
        cross(&m[2], &m[0]),
        cross(&m[0], &m[1]),
    ];
    // Divided, not scaled by the reciprocal, so a turn's inverse is exact.
    transpose(&cofactors).map(|row| row.map(|value| value / determinant(m)))
}

fn is_near(a: &Mat3, b: &Mat3) -> bool {
    a.iter()
        .flatten()
        .zip(b.iter().flatten())
        .all(|(a, b)| (a - b).abs() <= TOLERANCE)
}

/// The rotation of a matrix that also scales, as rbx-fbx finds it: its first
/// two columns made unit and square to each other.
fn rotation_of(m: &Mat3) -> Mat3 {
    let unit = |v: Vec3| v.map(|value| value / dot(&v, &v).sqrt());
    let [x, y, _] = transpose(m);
    let x = unit(x);
    let along = dot(&x, &y);
    let y = unit([0, 1, 2].map(|axis| y[axis] - x[axis] * along));
    transpose(&[x, y, cross(&x, &y)])
}

/// The rotation of FBX's XYZ angles in degrees, `Rz * Ry * Rx`.
fn euler(degrees: &Vec3) -> Mat3 {
    let [(sx, cx), (sy, cy), (sz, cz)] = degrees.map(|angle| angle.to_radians().sin_cos());
    [
        [cy * cz, sx * sy * cz - cx * sz, cx * sy * cz + sx * sz],
        [cy * sz, sx * sy * sz + cx * cz, cx * sy * sz - sx * cz],
        [-sy, sx * cy, cx * cy],
    ]
}

/// A node's angles and scale that give `m`, if there are any.
fn decompose(m: &Mat3) -> anyhow::Result<Local> {
    let r = rotation_of(m);
    let cos_y = r[0][0].hypot(r[1][0]);
    let rotation = if cos_y > 1e-6 {
        [
            r[2][1].atan2(r[2][2]),
            (-r[2][0]).atan2(cos_y),
            r[1][0].atan2(r[0][0]),
        ]
    } else {
        [(-r[1][2]).atan2(r[1][1]), (-r[2][0]).atan2(cos_y), 0.0]
    }
    .map(f64::to_degrees);
    let scaling = transpose(m).map(|column| dot(&column, &column).sqrt());

    let size = scaling[0];
    let made = euler(&rotation).map(|row| [0, 1, 2].map(|col| row[col] * scaling[col] / size));
    ensure!(
        is_near(&made, &scale(m, 1.0 / size)),
        "No rotation and scale give its transform"
    );
    Ok(Local { rotation, scaling })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model;
    use rbx_dom_weak::types::{CFrame, Matrix3, Variant};

    const WATCH: &[u8] = include_bytes!("../tests/assets/fbx/rigged_watch.fbx");

    /// A vertex of a mesh rbx-fbx wrote: its position, normal and UV.
    type Vertex = [f32; 8];

    fn mesh(data: &[u8]) -> (Vec<Vertex>, &[u8]) {
        let data = data.strip_prefix(b"version 2.00\n").unwrap();
        let count = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        let (vertices, faces) = data[12..].split_at(count * 40);
        let (vertices, _) = vertices.as_chunks::<40>();
        let vertices = vertices
            .iter()
            .map(|vertex| {
                [0, 1, 2, 3, 4, 5, 6, 7].map(|index| {
                    f32::from_le_bytes(vertex[index * 4..index * 4 + 4].try_into().unwrap())
                })
            })
            .collect();
        (vertices, faces)
    }

    fn rewritten(data: &[u8]) -> anyhow::Result<Vec<u8>> {
        let tree = model::build(data, &BTreeMap::new(), "model")?;
        let meshes = model::new_meshes(&tree, &model::new_files(&tree), data)?;
        model::upload_data(data, &tree, &meshes)
    }

    /// Checks that Roblox makes rbx-fbx's meshes of the rewritten file, by the
    /// measured rule, and returns how many parts it checked and how far off
    /// the furthest position, in studs, and normal were.
    ///
    /// Roblox's mesh is the geometry turned half a turn about its Y. rbx-fbx's
    /// mesh of the rewritten file is that geometry by `RBX_FBX_TURN`, which
    /// says what the geometry is, triangles, normals and UVs with it.
    fn check_upright(data: &[u8]) -> (usize, f32, f32) {
        let own = rbx_fbx::fbx_to_model(data, "model").unwrap();
        let uploaded = rewritten(data).unwrap();
        assert!(uploaded == rewritten(data).unwrap(), "not deterministic");
        let uploaded = rbx_fbx::fbx_to_model(&uploaded, "model").unwrap();
        assert_eq!(own.parts().len(), uploaded.parts().len());

        let (mut position_off, mut normal_off) = (0.0f32, 0.0f32);
        for (own, uploaded_part) in own.parts().iter().zip(uploaded.parts()) {
            assert_eq!(own.name, uploaded_part.name);
            // The node is as Blender's default export has it, which rbx-fbx
            // gives an unturned part.
            let part = uploaded.dom().get_by_ref(uploaded_part.referent).unwrap();
            let Some(Variant::CFrame(CFrame { orientation, .. })) =
                part.properties.get(&"CFrame".into())
            else {
                panic!("{} has no CFrame", own.name);
            };
            let Matrix3 { x, y, z } = orientation;
            for (value, expected) in [x.x, x.y, x.z, y.x, y.y, y.z, z.x, z.y, z.z]
                .into_iter()
                .zip([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0])
            {
                assert!((value - expected).abs() < 1e-4, "{} is turned", own.name);
            }

            let (own_vertices, own_faces) = mesh(&own.mesh);
            let (vertices, faces) = mesh(&uploaded_part.mesh);
            assert_eq!(own_vertices.len(), vertices.len(), "{}", own.name);
            assert!(own_faces == faces, "{} has other triangles", own.name);
            for (own_vertex, [x, y, z, nx, ny, nz, u, v]) in own_vertices.iter().zip(vertices) {
                let roblox = [x, z, -y, nx, nz, -ny, u, v];
                for (index, (a, b)) in own_vertex.iter().zip(roblox).enumerate() {
                    let off = (a - b).abs();
                    match index {
                        0..3 => position_off = position_off.max(off),
                        3..6 => normal_off = normal_off.max(off),
                        _ => assert_eq!(*a, b, "{} has another UV", own.name),
                    }
                }
            }
        }
        assert!(position_off < 1e-5, "a vertex is {position_off} off");
        assert!(normal_off < 1e-4, "a normal is {normal_off} off");
        (own.parts().len(), position_off, normal_off)
    }

    /// The watch, with `edit` made to the node of its mesh `name`.
    fn edited(name: &str, edit: impl Fn(&mut Node)) -> Vec<u8> {
        let mut document = Document::read(WATCH).unwrap();
        let objects = document.node_mut("Objects").unwrap();
        for node in &mut objects.children {
            let is_it = *node.name == *b"Model"
                && node.props[2].as_bytes() == Some(b"Mesh")
                && node.props[1]
                    .as_bytes()
                    .unwrap()
                    .starts_with(format!("{name}\0").as_bytes());
            if is_it {
                edit(node);
            }
        }
        document.write().unwrap()
    }

    /// The watch has parts as Blender's default export makes them, others
    /// turned, on their own or by their parents, and one scaled unevenly.
    #[test]
    fn roblox_makes_rbx_fbx_meshes_of_the_rewritten_file() {
        check_upright(WATCH);
    }

    #[test]
    fn the_turn_is_both_turns() {
        assert_eq!(mul(&ROBLOX_TURN, &RBX_FBX_TURN), TURN);
        assert_eq!(
            euler(&[-90.0, 0.0, 0.0]).map(|row| row.map(f64::round)),
            MEASURED_NODE
        );
    }

    /// The rule in plain numbers, which none of the code's own turns are in: no
    /// other half turn, or none, makes the same mesh of this shape.
    #[test]
    fn a_vertex_goes_where_it_was_measured_to() {
        let shape = [
            [1.0, 2.0, 3.0],
            [-1.0, -2.0, -3.0],
            [0.5, 0.25, 2.0],
            [0.75, -1.0, 1.5],
            [0.25, 1.75, -0.5],
            [-0.25, 0.5, 2.5],
            [0.5, 1.5, 0.75],
            [-0.5, 1.25, 1.0],
        ];
        let name = "WristDeviceGlow";
        let vertices = |document: &mut Document, new: Option<&[f64]>| {
            let id = mesh_id(document, name);
            let models = read_models(document).unwrap();
            let geometry = models.iter().find(|model| model.id == id).unwrap().geometry;
            let objects = document.node_mut("Objects").unwrap();
            let node = objects
                .children
                .iter_mut()
                .find(|node| object_id(node) == geometry)
                .unwrap();
            let array = &mut node.child_mut("Vertices").unwrap().props[0];
            let old = array.numbers().unwrap().unwrap();
            if let Some(new) = new {
                assert_eq!(old.len(), new.len(), "{name} isn't a box");
                array.set_numbers(new).unwrap();
            }
            old
        };
        let mut document = Document::read(WATCH).unwrap();
        vertices(&mut document, Some(shape.as_flattened()));
        let data = document.write().unwrap();

        let uploaded = rewritten(&data).unwrap();
        let uploaded = vertices(&mut Document::read(&uploaded).unwrap(), None);
        assert_eq!(uploaded[..3], [1.0, 3.0, -2.0]);
        let roblox: Vec<[f64; 3]> = uploaded
            .chunks(3)
            .map(|vertex| [-vertex[0], vertex[1], -vertex[2]])
            .collect();
        assert_eq!(roblox[0], [-1.0, 3.0, 2.0]);

        // The shape's bounds are centred, so rbx-fbx doesn't move it.
        let own = rbx_fbx::fbx_to_model(&data, "model").unwrap();
        let part = own.parts().iter().find(|part| part.name == name).unwrap();
        let (own, _) = mesh(&part.mesh);
        let is_in = |roblox: &[f64; 3]| {
            own.iter().any(|vertex| {
                (0..3).all(|axis| (f64::from(vertex[axis]) - roblox[axis]).abs() < 1e-5)
            })
        };
        assert!(is_in(&[-1.0, 3.0, 2.0]));
        assert!(roblox.iter().all(is_in));
        for [x, y, z] in [[1.0, -1.0, -1.0], [-1.0, 1.0, -1.0], [-1.0, -1.0, 1.0]] {
            assert!(
                !roblox
                    .iter()
                    .all(|r| is_in(&[r[0] * x, r[1] * y, r[2] * z]))
            );
        }
    }

    #[test]
    fn a_mesh_turned_and_scaled_under_others_is_upright() {
        let data = edited("WristDevice", |node| {
            set_vector(node, "Lcl Rotation", [20.0, -35.0, 80.0]).unwrap();
            set_vector(node, "Lcl Scaling", [2.0, 0.5, 1.5]).unwrap();
        });
        check_upright(&data);
        let data = edited("WristDial", |node| {
            set_vector(node, "Lcl Rotation", [0.0, 90.0, 10.0]).unwrap();
            set_vector(node, "Lcl Scaling", [3.0, 3.0, 3.0]).unwrap();
        });
        check_upright(&data);
    }

    #[test]
    fn keeps_a_node_blender_exports_by_default() {
        let uploaded = rewritten(WATCH).unwrap();
        let (before, after) = (
            Document::read(WATCH).unwrap(),
            Document::read(&uploaded).unwrap(),
        );
        let rotation = |document: &Document, name: &str| {
            let objects = document.node("Objects").unwrap();
            let node = objects
                .children_named("Model")
                .find(|node| {
                    node.props[2].as_bytes() == Some(b"Mesh")
                        && node.props[1]
                            .as_bytes()
                            .unwrap()
                            .starts_with(format!("{name}\0").as_bytes())
                })
                .unwrap();
            vector(node, "Lcl Rotation", 0.0).unwrap()
        };
        assert_eq!(
            rotation(&before, "WristDevice"),
            rotation(&after, "WristDevice")
        );
        assert_ne!(
            rotation(&before, "WristDevicePlate"),
            rotation(&after, "WristDevicePlate")
        );
    }

    #[test]
    fn refuses_what_it_cannot_make_upright() {
        let mirrored = edited("WristDevicePlate", |node| {
            set_vector(node, "Lcl Scaling", [-1.0, 1.0, 1.0]).unwrap();
        });
        let err = rewritten(&mirrored).unwrap_err().to_string();
        assert!(err.contains("WristDevicePlate is mirrored"), "{err}");

        let pivoted = edited("WristDevicePlate", |node| {
            set_vector(node, "GeometricRotation", [0.0, 90.0, 0.0]).unwrap();
        });
        let err = rewritten(&pivoted).unwrap_err().to_string();
        assert!(
            err.contains("WristDevicePlate has a GeometricRotation"),
            "{err}"
        );

        let mut document = Document::read(WATCH).unwrap();
        let settings = document.node_mut("GlobalSettings").unwrap();
        for entry in &mut settings.child_mut("Properties70").unwrap().children {
            if is_named(entry, "UpAxis") {
                entry.props[4] = Property::f64(2.0);
            }
        }
        let err = rewritten(&document.write().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("axes"), "{err}");
    }

    fn mesh_id(document: &Document, name: &str) -> i64 {
        let objects = document.node("Objects").unwrap();
        let node = objects.children_named("Model").find(|node| {
            let text = |index: usize| node.props.get(index).and_then(Property::as_bytes);
            text(2) == Some(b"Mesh")
                && text(1).is_some_and(|text| text.starts_with(format!("{name}\0").as_bytes()))
        });
        object_id(node.unwrap()).unwrap()
    }

    #[test]
    fn meshes_share_geometry_only_in_the_same_proportions() {
        // Two of the watch's meshes, the second made to use the first's geometry.
        let share = |first: &str, second: &str| {
            let mut document = Document::read(WATCH).unwrap();
            let [first, second] = [first, second].map(|name| mesh_id(&document, name));
            let models = read_models(&document).unwrap();
            let geometry = |id| models.iter().find(|model| model.id == id).unwrap().geometry;
            let (first, unused) = (geometry(first).unwrap(), geometry(second).unwrap());
            let connections = document.node_mut("Connections").unwrap();
            let id = |node: &Node| node.props[1].as_i64().unwrap();
            let property = connections
                .children
                .iter()
                .find(|node| id(node) == first)
                .map(|node| node.props[1].clone())
                .unwrap();
            for node in &mut connections.children {
                if id(node) == unused {
                    node.props[1] = property.clone();
                }
            }
            document.write().unwrap()
        };
        // One is turned, the other isn't.
        check_upright(&share("WristDeviceGlow", "WristDevicePlate"));
        // One is scaled unevenly.
        let err = rewritten(&share("WristDeviceGlow", "WristDeviceStrap")).unwrap_err();
        assert!(err.to_string().contains("share their geometry"), "{err}");
    }

    #[test]
    fn refuses_an_animation_that_turns_a_mesh() {
        // The watch, with curves on `property` of the node `name`.
        let animated = |kind: &[u8], name: &str, property: &str| {
            let mut document = Document::read(WATCH).unwrap();
            let node = document.node("Objects").unwrap().children_named("Model");
            let id = node
                .filter(|node| node.props[2].as_bytes() == Some(kind))
                .find(|node| {
                    let text = node.props[1].as_bytes().unwrap();
                    text.starts_with(format!("{name}\0").as_bytes())
                })
                .map(|node| node.props[0].clone())
                .unwrap();
            let mut props = vec![Property::string("OP"), id.clone(), id];
            props.push(Property::string(property));
            let connections = document.node_mut("Connections").unwrap();
            connections.children.push(Node::new("C", props));
            document.write().unwrap()
        };
        for data in [
            animated(b"Mesh", "WristDevicePlate", "Lcl Rotation"),
            animated(b"Mesh", "WristDevicePlate", "Lcl Scaling"),
            animated(b"LimbNode", "WristDial", "Lcl Rotation"),
        ] {
            let err = rewritten(&data).unwrap_err().to_string();
            assert!(err.contains("has animation, so"), "{err}");
        }
        check_upright(&animated(b"Mesh", "WristDevicePlate", "Lcl Translation"));
    }

    #[test]
    fn a_bind_pose_has_to_be_where_the_nodes_are() {
        // The watch, with its device's mesh in a BindPose turned by `turn`.
        let bound_in = |data: &[u8], turn: Mat3| {
            let mut document = Document::read(data).unwrap();
            let id = mesh_id(&document, "WristDevice");
            let objects = document.node_mut("Objects").unwrap();
            let id = objects
                .children
                .iter()
                .find(|node| object_id(node) == Some(id))
                .map(|node| node.props[0].clone())
                .unwrap();
            let linear = scale(&mul(&turn, &MEASURED_NODE), 100.0);
            let mut matrix = [0.0; 16];
            matrix[15] = 1.0;
            for (row, values) in linear.iter().enumerate() {
                for (col, value) in values.iter().enumerate() {
                    matrix[col * 4 + row] = *value;
                }
            }
            // An array to replace the numbers of.
            let mut array = objects
                .children_named("Geometry")
                .next()
                .and_then(|node| node.child("Vertices"))
                .unwrap()
                .props[0]
                .clone();
            array.set_numbers(&matrix).unwrap();
            let mut pose_node = Node::new("PoseNode", Vec::new());
            pose_node.children = vec![
                Node::new("Node", vec![id.clone()]),
                Node::new("Matrix", vec![array]),
            ];
            let name = Property::string("Pose");
            let mut pose = Node::new("Pose", vec![id, name, Property::string("BindPose")]);
            pose.children.push(pose_node);
            objects.children.push(pose);
            document.write().unwrap()
        };
        let bound = |turn: Mat3| bound_in(WATCH, turn);
        let err = rewritten(&bound(ROBLOX_TURN)).unwrap_err().to_string();
        assert!(err.contains("WristDevice is posed away"), "{err}");
        // It's where its node is, but other meshes need their nodes set.
        let err = rewritten(&bound(IDENTITY)).unwrap_err().to_string();
        assert!(err.contains("in an FBX with a BindPose"), "{err}");
        // Of two BindPoses the first counts, as in rbx-fbx.
        let twice = bound_in(&bound(IDENTITY), ROBLOX_TURN);
        let err = rewritten(&twice).unwrap_err().to_string();
        assert!(err.contains("in an FBX with a BindPose"), "{err}");
        let twice = bound_in(&bound(ROBLOX_TURN), IDENTITY);
        let err = rewritten(&twice).unwrap_err().to_string();
        assert!(err.contains("WristDevice is posed away"), "{err}");
    }

    /// Checks the FBX models in `ASPHALT_UPRIGHT_FILES`, split as in `PATH`:
    /// `cargo test real_files -- --ignored --nocapture`. It writes what would
    /// be uploaded to the folder `ASPHALT_UPRIGHT_OUTPUT`, if that's set.
    #[test]
    #[ignore = "needs files from outside the repository"]
    fn real_files_are_upright() {
        for path in std::env::split_paths(&std::env::var_os("ASPHALT_UPRIGHT_FILES").unwrap()) {
            let data = std::fs::read(&path).unwrap();
            assert!(Document::read(&data).unwrap().write().unwrap() == data);
            if let Some(output) = std::env::var_os("ASPHALT_UPRIGHT_OUTPUT") {
                let output = std::path::Path::new(&output).join(path.file_name().unwrap());
                std::fs::write(output, rewritten(&data).unwrap()).unwrap();
            }
            let (parts, position, normal) = check_upright(&data);
            println!(
                "{}: {parts} parts, positions within {position}, normals within {normal}",
                path.display()
            );
        }
    }
}
