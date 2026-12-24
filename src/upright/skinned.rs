//! The rewrite of an FBX with skins, of which Roblox makes something else than
//! of one without.
//!
//! With `D` for `ROBLOX_TURN`, it takes the whole scene to its own axes by `D`,
//! as an upload of one showed: a mesh's vertices are the file's, by the
//! rotation its node has in the file's world and then `D`, and a bone bound
//! with the rotation `R` in the file's world is bound with `D * R * D`. Each
//! mesh of the file is made so, with a skin or without.
//!
//! That gives rbx-fbx's vertices for a mesh whose node is as Blender's default
//! export has it, `D * MEASURED_NODE` being `RBX_FBX_TURN`, so the scene stays
//! as it is. rbx-fbx's bones are bound with `D * R`, so only each bone's own
//! axes are given half a turn about its Y: in its node, its links and its
//! poses. That moves no vertex, as each `Transform` is given it too.
//!
//! The upload only had meshes turned as `MEASURED_NODE`, which leaves open
//! whether Roblox goes by a node's rotation or always by that one. So a part
//! turned another way is made one of those, the rest baked into its geometry,
//! and is right either way. A skinned one can't be: its bones, which others
//! can share, would have to turn with it.

use super::*;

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
pub fn is_skinned(document: &Document) -> bool {
    !read_skins(document).is_empty()
}

/// Rewrites the FBX, whose meshes named in `parts` are those Roblox has to
/// make as rbx-fbx does.
pub fn rewrite(document: &mut Document, parts: &HashSet<&str>) -> anyhow::Result<()> {
    let plan = plan(document, parts)?;

    let objects = document
        .node_mut("Objects")
        .context("The FBX has no Objects")?;
    for node in &mut objects.children {
        let is_bind_pose = node.props.get(2).and_then(Property::as_bytes) == Some(b"BindPose");
        if *node.name == *b"Pose" && is_bind_pose {
            for pose_node in &mut node.children {
                let place = pose_node_id(pose_node).and_then(|id| plan.placed.get(&id));
                if let Some(place) = place {
                    set_matrix(pose_node, "Matrix", place)?;
                }
            }
            continue;
        }
        let Some(id) = object_id(node) else { continue };
        if *node.name == *b"Geometry" {
            if let Some((bake, _)) = plan.bakes.get(&id) {
                turn_geometry(node, bake)?;
            }
        } else if let Some((local, translation)) = plan.locals.get(&id) {
            set_vector(node, "Lcl Translation", *translation)?;
            set_vector(node, "Lcl Rotation", local.rotation)?;
            set_vector(node, "Lcl Scaling", local.scaling)?;
        } else if let Some(geometry) = plan.clusters.get(&id) {
            if let Some(mut link) = matrix(node, "TransformLink")? {
                link.linear = mul(&link.linear, &ROBLOX_TURN);
                set_matrix(node, "TransformLink", &link)?;
            }
            // The mesh's place on the bone, less what's now in its geometry.
            if let Some(place) = matrix(node, "Transform")? {
                let bake = plan.bakes.get(geometry);
                let bake = bake.map_or(IDENTITY, |(bake, _)| inverse(bake));
                let on_bone = Affine {
                    linear: mul(&mul(&ROBLOX_TURN, &place.linear), &bake),
                    translation: mul_vec(&ROBLOX_TURN, &place.translation),
                };
                set_matrix(node, "Transform", &on_bone)?;
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct SkinnedPlan {
    /// Those that aren't the identity
    bakes: Bakes,
    /// The new transform of each node that has another, by id
    locals: BTreeMap<i64, (Local, Vec3)>,
    /// The new place in the file's world of each node that has another, by id
    placed: HashMap<i64, Affine>,
    /// The geometry of each cluster of a bone, by the cluster's id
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
    // The bones that bend parts, and those that bend any mesh.
    let bones: HashSet<usize> = clusters
        .iter()
        .filter(|cluster| part_geometries.contains(&cluster.geometry))
        .filter_map(|cluster| cluster.bone)
        .collect();
    let bending: HashSet<usize> = clusters.iter().filter_map(|cluster| cluster.bone).collect();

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

        let mut target = world[index];
        let part = part_of(model);
        if let Some(geometry) = part {
            let linear = &world[index].linear;
            let size = mesh_scale(name, linear, animated[index])?;
            let is_unturned = is_near(&rotation_of(linear), &MEASURED_NODE);
            if skinned.contains(&geometry) {
                ensure!(
                    !moved[index],
                    "The skinned mesh {name}, or what it hangs from, has animation, so it can't be uploaded; export the FBX without animation"
                );
                ensure!(
                    is_unturned,
                    "The skinned mesh {name} is turned, so it can't be uploaded the right way up with its bones; apply its rotation in Blender"
                );
            }
            add_bake(&mut plan.bakes, geometry, name, linear, size)?;
            if !(is_unturned && plan.bakes[&geometry].0 == TURN) {
                target.linear = scale(&MEASURED_NODE, size);
            }
        } else if model.is_bone || bending.contains(&index) {
            target.linear = mul(&target.linear, &ROBLOX_TURN);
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
                }
            }
        }
        if !is_within(&placed[index], &world[index], ROUNDING) {
            plan.placed.insert(model.id, placed[index]);
        }
    }
    // The turn a plain file's geometry is given is what Roblox gives this one's
    // by its node.
    for (bake, _) in plan.bakes.values_mut() {
        *bake = mul(&transpose(&TURN), bake);
    }
    plan.bakes.retain(|_, (bake, _)| *bake != IDENTITY);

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
        .filter(|cluster| cluster.bone.is_some())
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

/// A bone over a skinned mesh.
pub struct Bone {
    pub name: String,
    /// The bone it hangs from, by its index
    pub parent: Option<usize>,
    /// Where it is in the file's world
    pub place: Affine,
}

/// The bones that move a vertex of the mesh `name`, and those above them, each
/// after its parent.
pub fn skeleton(data: &[u8], name: &str) -> anyhow::Result<Vec<Bone>> {
    let document = Document::read(data)?;
    let models = read_models(&document)?;
    let mesh = models
        .iter()
        .find(|model| model.is_mesh && model.name == name);
    let geometry = mesh.and_then(|model| model.geometry);
    let objects = document.node("Objects").context("The FBX has no Objects")?;
    let moving: HashSet<i64> = objects
        .children_named("Deformer")
        .filter(|node| node.child("Weights").is_some())
        .filter_map(object_id)
        .collect();
    let clusters = read_clusters(&document, &models).into_iter();
    let bones = clusters
        .filter(|cluster| Some(cluster.geometry) == geometry && moving.contains(&cluster.id));
    let mut needed: HashSet<usize> = bones.filter_map(|cluster| cluster.bone).collect();
    let order = parents_first(&models)?;
    for &index in order.iter().rev() {
        let parent = models[index]
            .parent
            .filter(|&parent| models[parent].is_bone);
        if let Some(parent) = parent
            && needed.contains(&index)
        {
            needed.insert(parent);
        }
    }
    let worlds = worlds(&models)?;
    let mut at = HashMap::new();
    let mut skeleton = Vec::new();
    for index in order.into_iter().filter(|index| needed.contains(index)) {
        at.insert(index, skeleton.len());
        skeleton.push(Bone {
            name: models[index].name.clone(),
            parent: models[index]
                .parent
                .and_then(|parent| at.get(&parent).copied()),
            place: worlds[index],
        });
    }
    Ok(skeleton)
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

/// Each model's place in the file's world, by its nodes.
pub fn worlds(models: &[Model]) -> anyhow::Result<Vec<Affine>> {
    let mut worlds = vec![IDENTITY_PLACE; models.len()];
    for index in parents_first(models)? {
        let model = &models[index];
        let above = model.parent.map_or(IDENTITY_PLACE, |at| worlds[at]);
        let local = Affine {
            linear: model.local,
            translation: model.translation,
        };
        worlds[index] = place_in(&above, &local);
    }
    Ok(worlds)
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
mod tests {
    use super::*;
    use crate::{
        model,
        skinned_fixture::{self as fixture, SKINNED},
        upright::check_uploaded_mesh,
    };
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

    /// Checks that every vertex, bent by the same pose, is where it was.
    fn check_bent(fbx: &[u8], uploaded: &[u8], pose: impl Fn(&str) -> Affine) {
        let (own, uploaded) = (bent(fbx, &pose), bent(uploaded, &pose));
        assert!(!own.is_empty());
        assert_eq!(own.len(), uploaded.len());
        for (own, uploaded) in own.iter().zip(&uploaded) {
            for axis in 0..3 {
                let off = (own[axis] - uploaded[axis]).abs();
                assert!(off < 1e-3, "{own:?} is at {uploaded:?}");
            }
        }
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
        let worlds = worlds(&models).unwrap();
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
        let check = |fbx: &[u8]| check_uploaded_mesh(fbx, &wing.name, own, wing.size);

        let uploaded = upload(&fbx).unwrap();
        check(&uploaded).unwrap();
        check(&fbx).unwrap_err();

        // Its geometry turned as in a plain file.
        let mut document = Document::read(&uploaded).unwrap();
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

    /// The vertices of each mesh, by its name.
    fn vertices(fbx: &[u8]) -> BTreeMap<String, Vec<f64>> {
        let document = Document::read(fbx).unwrap();
        let models = read_models(&document).unwrap();
        let meshes = models.into_iter().filter(|model| model.is_mesh);
        meshes
            .map(|model| {
                let geometry = object(&document, model.geometry.unwrap());
                let vertices = &geometry.child("Vertices").unwrap().props[0];
                (model.name, vertices.numbers().unwrap().unwrap())
            })
            .collect()
    }

    /// Of a turned part only the node changes, and of the skinned ones nothing.
    #[test]
    fn geometry_stays_as_it_is() {
        let fbx = fixture::fbx();
        assert_eq!(vertices(&upload(&fbx).unwrap()), vertices(&fbx));
    }

    /// The upload is checked against rbx-fbx's mesh.
    #[test]
    fn an_unevenly_scaled_part_beside_skinned_ones_is_baked() {
        let fbx = edited(|node| {
            let text = |at: usize| node.props.get(at).and_then(Property::as_bytes);
            let is_it = *node.name == *b"Model"
                && text(2) == Some(b"Mesh")
                && text(1).is_some_and(|text| text.starts_with(b"Body\0"));
            if is_it {
                set_vector(node, "Lcl Scaling", [1.0, 2.0, 1.5]).unwrap();
            }
            is_it
        });
        let uploaded = upload(&fbx).unwrap();
        check_agrees(&uploaded);
        let (own, uploaded) = (vertices(&fbx), vertices(&uploaded));
        assert_ne!(own[fixture::PLAIN], uploaded[fixture::PLAIN]);
        assert_eq!(own[SKINNED[0]], uploaded[SKINNED[0]]);
    }

    /// Checks the FBXs with skins in `ASPHALT_SKINNED_FILES`, a list like
    /// `PATH`.
    #[test]
    #[ignore = "needs files from outside the repository"]
    fn real_skinned_files_are_upright() {
        for path in std::env::split_paths(&std::env::var_os("ASPHALT_SKINNED_FILES").unwrap()) {
            let fbx = std::fs::read(&path).unwrap();
            // This checks each mesh.
            let uploaded = upload(&fbx).unwrap();
            assert!(uploaded == upload(&fbx).unwrap(), "not deterministic");
            check_agrees(&uploaded);
            check_bent(&fbx, &uploaded, posed);
            println!("{}: {} meshes", path.display(), built(&fbx).1.len());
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
