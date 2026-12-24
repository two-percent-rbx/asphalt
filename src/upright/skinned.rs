//! The rewrite of an FBX with skins, whose bones have to stay where they were
//! on the vertices they move.
//!
//! A skin is bound in the file's world: a cluster's `TransformLink` is its
//! bone's place there, its `Transform` the mesh's place on that bone, and a
//! `BindPose` has both in the file's world. Turning a geometry by `TURN` under
//! a node that stays as it is turns its vertices, in the file's world, by
//! `SCENE_TURN` about the node's origin. So the whole scene is turned by
//! `SCENE_TURN` about the world's origin: each bone, in its node, its links
//! and its poses, and where each mesh is. The turn of a mesh's node stays, as
//! its geometry has it. That's one turn for every mesh, so meshes that share
//! bones, as a character's do, still agree on them, and each vertex is bent to
//! where it was, in the turned scene.
//!
//! The file is then as consistent as it was, and by the rule measured for
//! plain meshes Roblox's mesh has its bones where rbx-fbx's has. What Roblox
//! makes of a skin wasn't measured, so what it made is checked (`check`).

use super::*;

/// `MEASURED_NODE * TURN * MEASURED_NODE⁻¹`: what turning the geometry of a
/// node by `TURN` is in the file's world.
const SCENE_TURN: Mat3 = [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, -1.0, 0.0]];

/// How far apart two places of a bone or a mesh may be and still be one,
/// against their scale, and for their moves how far out they are. Blender's
/// are from float32s, through each bone above.
const PLACE_TOLERANCE: f64 = 1e-4;

/// A `Cluster` of a skin on a geometry.
pub struct Cluster {
    pub id: i64,
    pub geometry: i64,
    /// Its bone, by its index in the models
    pub bone: Option<usize>,
}

/// Whether a geometry of the FBX has a skin.
pub fn has_skins(document: &Document) -> bool {
    !read_skins(document).is_empty()
}

/// Rewrites the FBX, whose meshes named in `parts` are those Roblox has to
/// make as rbx-fbx does.
pub fn rewrite(document: &mut Document, parts: &HashSet<&str>) -> anyhow::Result<()> {
    let plan = plan(document, parts)?;
    let bake_of = |geometry: &i64| plan.bakes.get(geometry).map_or(&TURN, |(bake, _)| bake);

    let objects = document
        .node_mut("Objects")
        .context("The FBX has no Objects")?;
    for node in &mut objects.children {
        let is_bind_pose = node.props.get(2).and_then(Property::as_bytes) == Some(b"BindPose");
        if *node.name == *b"Pose" && is_bind_pose {
            for pose_node in &mut node.children {
                let Some(bound) = matrix(pose_node, "Matrix")? else {
                    continue;
                };
                let placed = pose_node_id(pose_node).and_then(|id| plan.placed.get(&id));
                let place = placed.copied().unwrap_or_else(|| turned(&bound));
                set_matrix(pose_node, "Matrix", &place)?;
            }
            continue;
        }
        let Some(id) = object_id(node) else { continue };
        if *node.name == *b"Geometry" {
            // One that's no part's, such as a shape key, is turned as the rest.
            turn_geometry(node, bake_of(&id))?;
        } else if let Some((local, translation)) = plan.locals.get(&id) {
            set_vector(node, "Lcl Translation", *translation)?;
            set_vector(node, "Lcl Rotation", local.rotation)?;
            set_vector(node, "Lcl Scaling", local.scaling)?;
        } else if let Some(geometry) = plan.clusters.get(&id) {
            for name in ["TransformLink", "TransformAssociateModel"] {
                if let Some(place) = matrix(node, name)? {
                    set_matrix(node, name, &turned(&place))?;
                }
            }
            // The mesh's place on the bone, less what's now in its geometry.
            if let Some(mut place) = matrix(node, "Transform")? {
                place.linear = mul(&place.linear, &inverse(bake_of(geometry)));
                set_matrix(node, "Transform", &place)?;
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct SkinnedPlan {
    bakes: Bakes,
    /// The new transform of each node that has another, by id
    locals: BTreeMap<i64, (Local, Vec3)>,
    /// The new place in the file's world of each node that isn't just turned
    /// with the scene, by id
    placed: HashMap<i64, Affine>,
    /// The geometry of each cluster, by the cluster's id
    clusters: HashMap<i64, i64>,
}

fn plan(document: &Document, parts: &HashSet<&str>) -> anyhow::Result<SkinnedPlan> {
    let models = read_models(document)?;
    let binds = read_binds(document)?;
    let clusters = read_clusters(document, &models);
    let skinned: HashSet<i64> = read_skins(document).into_values().collect();
    let part_of = |model: &Model| {
        let is_part = model.is_mesh && parts.contains(model.name.as_str());
        model.geometry.filter(|_| is_part)
    };
    let part_geometries: HashSet<i64> = models.iter().filter_map(part_of).collect();
    // The bones of the parts' skins.
    let bones: HashSet<usize> = clusters
        .iter()
        .filter(|cluster| part_geometries.contains(&cluster.geometry))
        .filter_map(|cluster| cluster.bone)
        .collect();

    let mut plan = SkinnedPlan::default();
    // Each model's place in the file's world, as the file has it and as the
    // rewritten one will.
    let mut world = vec![IDENTITY_PLACE; models.len()];
    let mut placed = vec![IDENTITY_PLACE; models.len()];
    // Whether an animation turns or scales each, or what it hangs from, and
    // whether one does that or moves it.
    let mut animated = vec![false; models.len()];
    let mut moved = vec![false; models.len()];

    for index in parents_first(&models)? {
        let model = &models[index];
        let name = &model.name;
        let above = |places: &[Affine]| model.parent.map_or(IDENTITY_PLACE, |at| places[at]);
        let placed_above = above(&placed);
        let local = Affine {
            linear: model.local,
            translation: model.translation,
        };
        world[index] = place_in(&above(&world), &local);
        animated[index] = model.is_animated || model.parent.is_some_and(|parent| animated[parent]);
        moved[index] = model.is_moved || model.parent.is_some_and(|parent| moved[parent]);

        if let Some(bind) = binds.get(&model.id) {
            ensure!(
                is_same_place(bind, &world[index]),
                "{name} is posed away from its BindPose, so its mesh can't be uploaded the right way up; export the FBX at rest"
            );
        }
        let is_bone = bones.contains(&index);
        ensure!(
            !(is_bone && moved[index]),
            "The bone {name}, which a mesh is skinned to, has animation, so the mesh can't be uploaded; export the FBX without animation, or add it to fbx_animations if it's a clip"
        );

        let mut target = turned(&world[index]);
        let part = part_of(model);
        if let Some(geometry) = part {
            let linear = &world[index].linear;
            let size = mesh_scale(name, linear, animated[index])?;
            if skinned.contains(&geometry) {
                ensure!(
                    !moved[index],
                    "The skinned mesh {name}, or what it hangs from, has animation, so it can't be uploaded; export the FBX without animation"
                );
                ensure!(
                    is_near(&rotation_of(linear), &MEASURED_NODE),
                    "The skinned mesh {name} is turned, so it can't be uploaded the right way up with its bones; apply its rotation in Blender"
                );
            }
            add_bake(&mut plan.bakes, geometry, name, linear, size)?;
            target.linear = scale(&MEASURED_NODE, size);
        } else if model.geometry.is_some() {
            target.linear = mul(&target.linear, &inverse(&TURN));
        }

        let new_local = place_in(&invert(&placed_above), &target);
        placed[index] = target;
        if !is_within(&new_local, &local, ROUNDING) {
            match decompose(&new_local.linear) {
                Ok(turned) => {
                    let translation = new_local.translation;
                    plan.locals.insert(model.id, (turned, translation));
                }
                Err(err) if part.is_some() || is_bone => {
                    return Err(err.context(format!(
                        "What {name} hangs from is scaled unevenly, so it can't be uploaded the right way up; apply its scale in Blender"
                    )));
                }
                // Where it is matters to no mesh that's taken from Roblox.
                Err(_) => {
                    placed[index] = place_in(&placed_above, &local);
                    plan.placed.insert(model.id, placed[index]);
                }
            }
        }
        if model.geometry.is_some() {
            plan.placed.insert(model.id, placed[index]);
        }
    }

    for (mesh, world_of_mesh) in models.iter().zip(&world) {
        if let Some(geometry) = part_of(mesh) {
            let clusters = clusters
                .iter()
                .filter(|cluster| cluster.geometry == geometry);
            check_bound(
                document,
                &mesh.name,
                world_of_mesh,
                clusters,
                &models,
                &world,
            )?;
        }
    }
    let clusters = clusters.iter();
    plan.clusters = clusters
        .map(|cluster| (cluster.id, cluster.geometry))
        .collect();
    Ok(plan)
}

/// Checks that the skin of the mesh `name` is bound where the mesh and its
/// bones are, so that Roblox makes the same of it whether it goes by the skin
/// or by the nodes.
fn check_bound<'c>(
    document: &Document,
    name: &str,
    world_of_mesh: &Affine,
    clusters: impl Iterator<Item = &'c Cluster>,
    models: &[Model],
    world: &[Affine],
) -> anyhow::Result<()> {
    let objects = document.node("Objects").context("The FBX has no Objects")?;
    let nodes: HashMap<i64, &Node> = objects
        .children_named("Deformer")
        .filter_map(|node| Some((object_id(node)?, node)))
        .collect();
    for cluster in clusters {
        let node = nodes[&cluster.id];
        let places = (matrix(node, "TransformLink")?, matrix(node, "Transform")?);
        let (Some(bone), (Some(link), Some(place))) = (cluster.bone, places) else {
            bail!(
                "The skin of the mesh {name} has a cluster without its bone or its place at bind"
            );
        };
        ensure!(
            is_same_place(&link, &world[bone]),
            "The bone {} is posed away from where the skin of the mesh {name} is bound to it, so it can't be uploaded; export the FBX at rest",
            models[bone].name
        );
        ensure!(
            is_same_place(&place_in(&link, &place), world_of_mesh),
            "The mesh {name} isn't where its skin is bound, so it can't be uploaded; export the FBX at rest"
        );
    }
    Ok(())
}

/// The geometry of each `Skin`, by the skin's id.
fn read_skins(document: &Document) -> HashMap<i64, i64> {
    let geometries = ids(document, "Geometry", b"Mesh");
    let skins = ids(document, "Deformer", b"Skin");
    connections(document)
        .filter(|(child, parent)| skins.contains(child) && geometries.contains(parent))
        .collect()
}

/// The clusters of the geometries' skins, in the file's order.
pub fn read_clusters(document: &Document, models: &[Model]) -> Vec<Cluster> {
    let skins = read_skins(document);
    let ids = ids(document, "Deformer", b"Cluster");
    let index_of: HashMap<i64, usize> = models
        .iter()
        .enumerate()
        .map(|(index, model)| (model.id, index))
        .collect();
    let mut bones = HashMap::new();
    let mut clusters = Vec::new();
    for (child, parent) in connections(document) {
        if let Some(&geometry) = skins.get(&parent)
            && ids.contains(&child)
        {
            clusters.push(Cluster {
                id: child,
                geometry,
                bone: None,
            });
        } else if let Some(&bone) = index_of.get(&child)
            && ids.contains(&parent)
        {
            bones.entry(parent).or_insert(bone);
        }
    }
    for cluster in &mut clusters {
        cluster.bone = bones.get(&cluster.id).copied();
    }
    clusters
}

/// The ids of the objects of a name and kind.
fn ids(document: &Document, name: &str, kind: &[u8]) -> HashSet<i64> {
    let objects = document.node("Objects").into_iter();
    objects
        .flat_map(|objects| objects.children_named(name))
        .filter(|node| node.props.get(2).and_then(Property::as_bytes) == Some(kind))
        .filter_map(object_id)
        .collect()
}

/// The child and parent of each connection between objects.
fn connections(document: &Document) -> impl Iterator<Item = (i64, i64)> {
    let connections = document.node("Connections").into_iter();
    connections
        .flat_map(|node| node.children_named("C"))
        .filter(|node| node.props.first().and_then(Property::as_bytes) == Some(b"OO"))
        .filter_map(|node| Some((node.props.get(1)?.as_i64()?, node.props.get(2)?.as_i64()?)))
}

const IDENTITY_PLACE: Affine = Affine {
    linear: IDENTITY,
    translation: [0.0; 3],
};

/// The place `local`, which is in the space of `above`, in the space `above`
/// is in.
pub fn place_in(above: &Affine, local: &Affine) -> Affine {
    let moved = mul_vec(&above.linear, &local.translation);
    Affine {
        linear: mul(&above.linear, &local.linear),
        translation: [0, 1, 2].map(|axis| moved[axis] + above.translation[axis]),
    }
}

pub fn invert(place: &Affine) -> Affine {
    let linear = inverse(&place.linear);
    Affine {
        linear,
        translation: mul_vec(&linear, &place.translation).map(|value| -value),
    }
}

/// A place in the file's world, turned with the scene.
fn turned(place: &Affine) -> Affine {
    Affine {
        linear: mul(&SCENE_TURN, &place.linear),
        translation: mul_vec(&SCENE_TURN, &place.translation),
    }
}

/// How far apart the rounding of f64s puts two places that are one.
const ROUNDING: f64 = 1e-10;

/// Whether two places are no further apart than `tolerance` of their scale,
/// and their moves than that of how far out they are.
fn is_within(a: &Affine, b: &Affine, tolerance: f64) -> bool {
    let largest = |values: &[f64]| values.iter().fold(1e-9, |a: f64, b| a.max(b.abs()));
    let size = largest(b.linear.as_flattened());
    let far = largest(&b.translation).max(size);
    let is_near = |a: &[f64], b: &[f64], scale: f64| {
        let mut pairs = a.iter().zip(b);
        pairs.all(|(a, b)| (a - b).abs() <= tolerance * scale)
    };
    is_near(a.linear.as_flattened(), b.linear.as_flattened(), size)
        && is_near(&a.translation, &b.translation, far)
}

fn is_same_place(a: &Affine, b: &Affine) -> bool {
    is_within(a, b, PLACE_TOLERANCE)
}

fn set_matrix(node: &mut Node, name: &str, place: &Affine) -> anyhow::Result<()> {
    let array = node
        .child_mut(name)
        .and_then(|child| child.props.first_mut())
        .with_context(|| format!("The FBX has a {name} without values"))?;
    let columns = transpose(&place.linear);
    let [x, y, z] = columns.map(|[x, y, z]| [x, y, z, 0.0]);
    let [mx, my, mz] = place.translation;
    array.set_numbers([x, y, z, [mx, my, mz, 1.0]].as_flattened())
}

#[cfg(test)]
#[path = "../../tests/common/skinned.rs"]
mod fixture;

#[cfg(test)]
mod tests {
    use super::{fixture::SKINNED, *};
    use crate::{model, upright::check_uploaded_skin};
    use rbx_fbx::Tree;

    fn built(fbx: &[u8]) -> (Tree, Vec<model::NewMesh>) {
        let tree = model::build(fbx, &BTreeMap::new(), "beast").unwrap();
        let meshes = model::new_meshes(&tree, &model::new_files(&tree), fbx).unwrap();
        (tree, meshes)
    }

    fn upload(fbx: &[u8]) -> anyhow::Result<Vec<u8>> {
        let (tree, meshes) = built(fbx);
        model::upload_data(fbx, &tree, &meshes)
    }

    /// Each model's place in the file's world, by its nodes.
    fn worlds(models: &[Model]) -> Vec<Affine> {
        let mut worlds = vec![IDENTITY_PLACE; models.len()];
        for index in parents_first(models).unwrap() {
            let model = &models[index];
            let above = model.parent.map_or(IDENTITY_PLACE, |parent| worlds[parent]);
            let local = Affine {
                linear: model.local,
                translation: model.translation,
            };
            worlds[index] = place_in(&above, &local);
        }
        worlds
    }

    fn object<'n, 'a>(document: &'n Document<'a>, id: i64) -> &'n Node<'a> {
        let objects = &document.node("Objects").unwrap().children;
        let mut objects = objects.iter();
        objects.find(|node| object_id(node) == Some(id)).unwrap()
    }

    /// Where the bones put each vertex of each skinned mesh, when each bone is
    /// moved from its link by `pose`, by its name.
    fn bent(fbx: &[u8], pose: impl Fn(&str) -> Affine) -> Vec<Vec3> {
        let document = Document::read(fbx).unwrap();
        let models = read_models(&document).unwrap();
        let clusters = read_clusters(&document, &models);
        let mut bent = Vec::new();
        for model in models.iter().filter(|model| model.is_mesh) {
            let geometry = model.geometry.unwrap();
            if !clusters.iter().any(|cluster| cluster.geometry == geometry) {
                continue;
            }
            let vertices = object(&document, geometry).child("Vertices").unwrap();
            let vertices = vertices.props[0].numbers().unwrap().unwrap();
            let (vertices, _) = vertices.as_chunks::<3>();
            let mut sums = vec![[0.0; 3]; vertices.len()];
            let mut weighed = vec![0.0; vertices.len()];
            for cluster in clusters
                .iter()
                .filter(|cluster| cluster.geometry == geometry)
            {
                let node = object(&document, cluster.id);
                let link = matrix(node, "TransformLink").unwrap().unwrap();
                let transform = matrix(node, "Transform").unwrap().unwrap();
                let posed = place_in(&pose(&models[cluster.bone.unwrap()].name), &link);
                let place = place_in(&posed, &transform);
                // A bone that moves nothing has neither.
                let array = |name: &str| node.child(name)?.props.first();
                let (Some(points), Some(weights)) = (array("Indexes"), array("Weights")) else {
                    continue;
                };
                let points = points.indices().unwrap().unwrap();
                let weights = weights.numbers().unwrap().unwrap();
                for (point, weight) in points.into_iter().zip(weights) {
                    let point = point as usize;
                    let moved = mul_vec(&place.linear, &vertices[point]);
                    weighed[point] += weight;
                    for axis in 0..3 {
                        sums[point][axis] += weight * (moved[axis] + place.translation[axis]);
                    }
                }
            }
            // A file's weights needn't add up to one.
            let sums = sums.into_iter().zip(weighed);
            bent.extend(sums.map(|(sum, weight)| sum.map(|value| value / weight)));
        }
        bent
    }

    /// Checks that every vertex, bent by the same pose, is where it was in the
    /// turned scene.
    fn check_bent(fbx: &[u8], uploaded: &[u8], pose: impl Fn(&str) -> Affine) {
        let scene = Affine {
            linear: SCENE_TURN,
            translation: [0.0; 3],
        };
        let own = bent(fbx, &pose);
        let turned_pose = |bone: &str| place_in(&place_in(&scene, &pose(bone)), &invert(&scene));
        let uploaded = bent(uploaded, turned_pose);
        assert!(!own.is_empty());
        assert_eq!(own.len(), uploaded.len());
        for (own, uploaded) in own.iter().zip(&uploaded) {
            let expected = mul_vec(&SCENE_TURN, own);
            for axis in 0..3 {
                let off = (expected[axis] - uploaded[axis]).abs();
                assert!(off < 1e-3, "{expected:?} is at {uploaded:?}");
            }
        }
    }

    #[test]
    fn the_scene_is_turned_as_a_geometry_under_its_node() {
        let turn = mul(&mul(&MEASURED_NODE, &TURN), &transpose(&MEASURED_NODE));
        assert_eq!(turn, SCENE_TURN);
    }

    #[test]
    fn bones_move_vertices_as_they_did() {
        let fbx = fixture::fbx();
        let uploaded = upload(&fbx).unwrap();
        assert!(uploaded == upload(&fbx).unwrap(), "not deterministic");

        check_bent(&fbx, &uploaded, |_| IDENTITY_PLACE);
        check_bent(&fbx, &uploaded, posed);
    }

    /// A place a bone is moved and turned by, its own.
    fn posed(bone: &str) -> Affine {
        let amount = bone.bytes().map(f64::from).sum::<f64>() % 17.0;
        Affine {
            linear: euler(&[amount * 10.0, amount * -7.0, amount * 3.0]),
            translation: [amount, -2.0 * amount, 0.5 * amount],
        }
    }

    /// Checks that each part's node is turned as was measured, and that the
    /// nodes, the poses and the skins have each bone and mesh in one place.
    fn check_agrees(uploaded: &[u8]) {
        let document = Document::read(uploaded).unwrap();
        let models = read_models(&document).unwrap();
        let worlds = worlds(&models);
        let binds = read_binds(&document).unwrap();
        assert!(!binds.is_empty());
        let clusters = read_clusters(&document, &models);
        assert!(!clusters.is_empty());
        for (model, world) in models.iter().zip(&worlds) {
            let name = &model.name;
            if let Some(bind) = binds.get(&model.id) {
                assert!(is_same_place(bind, world), "{name} is posed");
            }
            if model.is_mesh {
                assert!(
                    is_near(&rotation_of(&world.linear), &MEASURED_NODE),
                    "{name} is turned"
                );
                let clusters = clusters.iter();
                let own = clusters.filter(|cluster| Some(cluster.geometry) == model.geometry);
                check_bound(&document, name, world, own, &models, &worlds).unwrap();
            }
        }
    }

    #[test]
    fn nodes_links_and_poses_agree_in_the_upload() {
        check_agrees(&upload(&fixture::fbx()).unwrap());
    }

    /// The upload is checked by a reading of it that has nothing of how it was
    /// made, so an FBX that wasn't rewritten, or only in part, has to fail it.
    #[test]
    fn only_the_whole_rewrite_passes_the_check() {
        let fbx = fixture::fbx();
        let (tree, meshes) = built(&fbx);
        let wing = meshes.iter().find(|mesh| mesh.name == SKINNED[0]).unwrap();
        let own = &tree.files()[wing.file].bytes;
        let check = |fbx: &[u8]| check_uploaded_skin(fbx, &wing.name, own, wing.size);

        let uploaded = upload(&fbx).unwrap();
        check(&uploaded).unwrap();
        check(&fbx).unwrap_err();

        // Its geometry turned, but not its bones.
        let mut document = Document::read(&fbx).unwrap();
        for node in &mut document.node_mut("Objects").unwrap().children {
            if *node.name == *b"Geometry" {
                turn_geometry(node, &TURN).unwrap();
            }
        }
        check(&document.write().unwrap()).unwrap_err();
    }

    /// The fixture, with `edit` made to each object it's true for.
    fn edited(edit: impl Fn(&mut Node) -> bool) -> Vec<u8> {
        let fbx = fixture::fbx();
        let mut document = Document::read(&fbx).unwrap();
        let objects = &mut document.node_mut("Objects").unwrap().children;
        let count = objects
            .iter_mut()
            .map(edit)
            .filter(|edited| *edited)
            .count();
        assert!(count > 0, "nothing was edited");
        document.write().unwrap()
    }

    fn is_bone(node: &Node, name: &str) -> bool {
        let text = |at: usize| node.props.get(at).and_then(Property::as_bytes);
        *node.name == *b"Model"
            && text(2) == Some(b"LimbNode")
            && text(1).is_some_and(|text| text.starts_with(format!("{name}\0").as_bytes()))
    }

    fn assert_refused(fbx: &[u8], message: &str) {
        let Err(err) = upload(fbx) else {
            panic!("It wasn't refused");
        };
        let err = format!("{err:#}");
        assert!(err.contains(message), "{err}");
    }

    #[test]
    fn a_bone_away_from_its_link_is_refused() {
        let fbx = edited(|node| {
            let is_it = *node.name == *b"Deformer" && node.child("TransformLink").is_some();
            if is_it {
                let mut link = matrix(node, "TransformLink").unwrap().unwrap();
                link.translation[1] += 30.0;
                set_matrix(node, "TransformLink", &link).unwrap();
            }
            is_it
        });
        assert_refused(&fbx, "is posed away from where the skin of the mesh");
    }

    #[test]
    fn a_mesh_away_from_its_skin_is_refused() {
        let fbx = edited(|node| {
            let is_it = *node.name == *b"Deformer" && node.child("Transform").is_some();
            if is_it {
                let mut place = matrix(node, "Transform").unwrap().unwrap();
                place.translation[0] += 0.5;
                set_matrix(node, "Transform", &place).unwrap();
            }
            is_it
        });
        assert_refused(&fbx, "isn't where its skin is bound");
    }

    #[test]
    fn a_posed_bone_is_refused() {
        let fbx = edited(|node| {
            let is_it = is_bone(node, "LeftTip");
            if is_it {
                set_vector(node, "Lcl Rotation", [40.0, 0.0, 0.0]).unwrap();
            }
            is_it
        });
        assert_refused(&fbx, "LeftTip is posed away from its BindPose");
    }

    #[test]
    fn a_turned_skinned_mesh_is_refused() {
        let fbx = fixture::fbx_turned();
        assert_refused(&fbx, "The skinned mesh LeftWing is turned");
    }

    /// Checks that Roblox makes rbx-fbx's mesh of each new mesh without a skin,
    /// by the measured rule, and returns how many there are.
    fn check_plain(fbx: &[u8], uploaded: &[u8]) -> usize {
        let (tree, meshes) = built(fbx);
        let document = Document::read(uploaded).unwrap();
        let models = read_models(&document).unwrap();
        let plain = meshes.iter().filter(|mesh| !mesh.is_skinned);
        plain
            .map(|mesh| {
                let own = &tree.files()[mesh.file].bytes;
                let own = own.strip_prefix(b"version 2.00\n").unwrap();
                let count = u32::from_le_bytes(own[4..8].try_into().unwrap()) as usize;
                let (own, _) = own[12..12 + count * 40].as_chunks::<40>();
                let value = |bytes: &[u8]| f32::from_le_bytes(bytes.try_into().unwrap()).into();
                let own: Vec<Vec3> = own
                    .iter()
                    .map(|vertex| [0, 4, 8].map(|at| value(&vertex[at..at + 4])))
                    .collect();

                let mut models = models.iter();
                let model = models.find(|model| model.is_mesh && model.name == mesh.name);
                let geometry = object(&document, model.unwrap().geometry.unwrap());
                let vertices = &geometry.child("Vertices").unwrap().props[0];
                let vertices = vertices.numbers().unwrap().unwrap();
                let (vertices, _) = vertices.as_chunks::<3>();
                let roblox: Vec<Vec3> = vertices.iter().map(|v| mul_vec(&ROBLOX_TURN, v)).collect();

                // The same but for a scale and where its middle is.
                let bounds = |points: &[Vec3], axis: usize| {
                    let values = || points.iter().map(|point| point[axis]);
                    let low = values().fold(f64::INFINITY, f64::min);
                    (low, values().fold(f64::NEG_INFINITY, f64::max) - low)
                };
                let all = |points: &[Vec3]| [0, 1, 2].map(|axis| bounds(points, axis));
                let (own_bounds, roblox_bounds) = (all(&own), all(&roblox));
                let longest = own_bounds
                    .iter()
                    .fold(0.0, |a: f64, (_, side)| a.max(*side));
                let scale = longest
                    / roblox_bounds
                        .iter()
                        .fold(0.0, |a: f64, (_, side)| a.max(*side));
                for point in &own {
                    let is_there = roblox.iter().any(|other| {
                        (0..3).all(|axis| {
                            let own = point[axis] - own_bounds[axis].0;
                            let other = (other[axis] - roblox_bounds[axis].0) * scale;
                            (own - other).abs() < longest * 1e-4
                        })
                    });
                    assert!(is_there, "{}: {point:?} is missing", mesh.name);
                }
            })
            .count()
    }

    #[test]
    fn a_plain_mesh_beside_skinned_ones_is_upright() {
        let fbx = fixture::fbx();
        assert_eq!(check_plain(&fbx, &upload(&fbx).unwrap()), 1);
    }

    /// Checks the FBXs with skins in `ASPHALT_SKINNED_FILES`, a list like
    /// `PATH`.
    #[test]
    #[ignore = "needs files from outside the repository"]
    fn real_skinned_files_are_upright() {
        for path in std::env::split_paths(&std::env::var_os("ASPHALT_SKINNED_FILES").unwrap()) {
            let fbx = std::fs::read(&path).unwrap();
            let skinned = built(&fbx).1.iter().filter(|mesh| mesh.is_skinned).count();
            // This checks the skinned ones.
            let uploaded = upload(&fbx).unwrap();
            assert!(uploaded == upload(&fbx).unwrap(), "not deterministic");
            check_agrees(&uploaded);
            check_bent(&fbx, &uploaded, posed);
            let plain = check_plain(&fbx, &uploaded);
            println!(
                "{}: {skinned} skinned meshes, {plain} plain",
                path.display()
            );
        }
    }

    #[test]
    fn an_animated_bone_is_refused() {
        let fbx = fixture::fbx();
        let mut document = Document::read(&fbx).unwrap();
        let objects = &document.node("Objects").unwrap().children;
        let bone = objects.iter().find(|node| is_bone(node, "Spine"));
        let id = bone.unwrap().props[0].clone();
        let mut props = vec![Property::string("OP"), id.clone(), id];
        props.push(Property::string("Lcl Translation"));
        let connections = document.node_mut("Connections").unwrap();
        connections.children.push(Node::new("C", props));
        let fbx = document.write().unwrap();
        assert_refused(
            &fbx,
            "The bone Spine, which a mesh is skinned to, has animation",
        );
    }
}
